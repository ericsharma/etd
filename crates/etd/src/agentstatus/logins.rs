//! Each agent's login on this machine, from its own files (and, for Claude
//! Code and Antigravity CLI on macOS, the Keychain), and its limits: from
//! its usage API where it has one (Claude Code, Grok Build, Antigravity CLI:
//! the calls that their own usage panels make), from what it writes itself
//! (Codex: the limits in its transcripts), or none (Gemini CLI).
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use et_proto::agents::{AgentLimit, AgentLogin};
use et_proto::time::parse_time;
use serde_json::Value;
use tokio::process::Command;

use super::{Answer, Asker};
use crate::group::{run_with_group_timeout, GRACE};
use crate::logbook::jsonl;
use crate::tmux::Env;

/// For one ask of a usage API.
const ASK_TIMEOUT: Duration = Duration::from_secs(8);
/// How many of Codex's newest transcripts are looked through for its limits.
const CODEX_FILES: usize = 30;
/// The version for Antigravity's quota call where agy is not installed.
const AGY_VERSION: &str = "1.4.10";
const NOT_LOGGED_IN: &str = "Not logged in here";

/// One login per agent that is logged in here or installed, in the
/// built-in order.
pub(super) async fn all(env: &Env, asker: &Asker) -> Vec<AgentLogin> {
    let installed = |program: &str| crate::agents::find(program, env).is_some();
    let (claude, grok, agy) =
        tokio::join!(claude(env, asker), grok(env, installed("grok"), asker), antigravity(env, installed("agy"), asker));
    let codex = codex(env, installed("codex"));
    let gemini = gemini(env, installed("gemini"));
    let pi = pi(env, installed("pi"));
    [claude, codex, gemini, grok, agy, pi].into_iter().flatten().collect()
}

fn login(agent: &str) -> AgentLogin {
    AgentLogin { agent: agent.into(), ..Default::default() }
}

/// No usage: `error` says why.
fn without_usage(mut login: AgentLogin, error: &str) -> AgentLogin {
    login.usage = "none".into();
    login.error = Some(error.into());
    login
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn text(value: &Value, pointer: &str) -> Option<String> {
    value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

/// `$variable` of the login environment, else `~/<folder>`.
fn agent_dir(env: &Env, variable: &str, folder: &str) -> Option<PathBuf> {
    match env.get(variable).filter(|d| !d.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(crate::ops::home(env).ok()?.join(folder)),
    }
}

/// A time as the APIs give it: RFC 3339 text, or Unix seconds.
fn time(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(text) => parse_time(text),
        number => number.as_u64(),
    }
}

/// One client for every ask: TLS with the web's root certificates, and
/// the crypto that iroh uses too.
fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    let made = CLIENT.get_or_init(|| {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let user_agent = concat!("etd/", env!("CARGO_PKG_VERSION"));
        let builder = reqwest::Client::builder().tls_backend_preconfigured(tls).timeout(ASK_TIMEOUT).user_agent(user_agent);
        builder.build().map_err(|e| e.to_string())
    });
    made.as_ref().map_err(Clone::clone)
}

/// The status and body of a request; Err: no answer.
async fn send(request: reqwest::RequestBuilder) -> Result<(u16, Value), String> {
    let response = request.send().await.map_err(|e| format!("usage request failed: {}", without_url(&e)))?;
    let status = response.status().as_u16();
    let body = response.bytes().await.map_err(|e| format!("usage answer failed: {}", without_url(&e)))?;
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

/// reqwest's message names the URL, which never holds a token here, but is
/// long.
fn without_url(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    if let Some(url) = error.url() {
        text = text.replace(&format!(" for url ({url})"), "");
    }
    text
}

fn failed(error: impl Into<String>, rate_limited: bool) -> Answer {
    Answer::Failed { error: error.into(), rate_limited }
}

// MARK: Claude Code

/// Its account in `.claude.json`, its plan and token in its credentials:
/// the Keychain on macOS, `.credentials.json` elsewhere.
async fn claude(env: &Env, asker: &Asker) -> Option<AgentLogin> {
    let dir = crate::logbook::claude::dir(env).filter(|dir| dir.is_dir())?;
    let config = match env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join(".claude.json"),
        None => crate::ops::home(env).ok()?.join(".claude.json"),
    };
    let mut login = login("claude");
    if let Some(account) = read_json(&config).and_then(|config| config.get("oauthAccount").cloned()) {
        login.account = text(&account, "/accountUuid");
        login.email = text(&account, "/emailAddress");
        login.name = text(&account, "/displayName");
        login.org = text(&account, "/organizationName");
    }
    let oauth = claude_credentials(env, &dir).await.and_then(|c| c.get("claudeAiOauth").cloned()).unwrap_or_default();
    login.plan = plan_name(text(&oauth, "/subscriptionType"), text(&oauth, "/rateLimitTier").as_deref());
    match text(&oauth, "/accessToken") {
        Some(token) => asker.usage(&mut login, claude_usage(token)).await,
        None => return Some(without_usage(login, "Not logged in with a Claude account here")),
    }
    Some(login)
}

async fn claude_credentials(env: &Env, dir: &Path) -> Option<Value> {
    if cfg!(target_os = "macos") {
        let secret = keychain("Claude Code-credentials", None, env).await?;
        return serde_json::from_slice(&secret).ok();
    }
    read_json(&dir.join(".credentials.json"))
}

/// A generic password of the login Keychain (of one account, when given):
/// on standard output, never in an argument.
async fn keychain(service: &str, account: Option<&str>, env: &Env) -> Option<Vec<u8>> {
    let mut cmd = Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", service]);
    if let Some(account) = account {
        cmd.args(["-a", account]);
    }
    cmd.arg("-w");
    cmd.env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let output = run_with_group_timeout(&mut cmd, Duration::from_secs(5), GRACE).await.ok()?;
    output.status.success().then_some(output.stdout)
}

/// "Pro", or "Max 20x" from plan `max` and tier `default_claude_max_20x`.
fn plan_name(plan: Option<String>, tier: Option<&str>) -> Option<String> {
    let plan = plan?;
    let size = tier
        .and_then(|t| t.rsplit('_').next())
        .filter(|s| s.len() > 1 && s.ends_with('x') && s[..s.len() - 1].bytes().all(|b| b.is_ascii_digit()));
    let mut chars = plan.chars();
    let word: String = chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default();
    Some(size.map_or(word.clone(), |size| format!("{word} {size}")))
}

/// The call of Claude Code's `/usage`.
async fn claude_usage(token: String) -> Answer {
    let request = match client() {
        Ok(client) => {
            client.get("https://api.anthropic.com/api/oauth/usage").bearer_auth(token).header("anthropic-beta", "oauth-2025-04-20")
        }
        Err(e) => return failed(e, false),
    };
    match send(request).await {
        Ok((status, body)) => claude_limits(status, &body),
        Err(e) => failed(e, false),
    }
}

fn claude_limits(status: u16, body: &Value) -> Answer {
    if let Some(windows) = body.as_object().filter(|b| b.contains_key("five_hour")) {
        let limits = windows.iter().filter(|(name, _)| name.starts_with("five_hour") || name.starts_with("seven_day"));
        let limits = limits.filter_map(|(name, window)| {
            let percent = window.get("utilization")?.as_f64()?;
            Some(AgentLimit { name: name.clone(), percent, resets: time(window.get("resets_at")) })
        });
        return Answer::Limits { limits: limits.collect(), plan: None };
    }
    if status == 401 {
        return failed("Claude login expired: open claude here to renew it", false);
    }
    let rate_limited = status == 429 || text(body, "/error/type").as_deref() == Some("rate_limit_error");
    failed(text(body, "/error/message").unwrap_or_else(|| format!("no usage answer (HTTP {status})")), rate_limited)
}

// MARK: Codex

/// Its login in `auth.json` (the ChatGPT one's email and plan are in its id
/// token), its limits in its transcripts: each answer of OpenAI's has them,
/// and Codex writes them down (`token_count`), as its `/status` shows them.
fn codex(env: &Env, installed: bool) -> Option<AgentLogin> {
    let dir = agent_dir(env, "CODEX_HOME", ".codex")?;
    let auth = read_json(&dir.join("auth.json"));
    if auth.is_none() && !installed {
        return None;
    }
    let auth = auth.unwrap_or_default();
    let mut login = login("codex");
    if let Some(claims) = text(&auth, "/tokens/id_token").and_then(|jwt| jwt_claims(&jwt)) {
        login.email = text(&claims, "/email");
        login.plan = text(&claims, "/https:~1~1api.openai.com~1auth/chatgpt_plan_type").and_then(|p| plan_name(Some(p), None));
        login.account = text(&auth, "/tokens/account_id").or_else(|| text(&claims, "/https:~1~1api.openai.com~1auth/chatgpt_account_id"));
    } else if text(&auth, "/OPENAI_API_KEY").is_some() {
        login.plan = Some("API key".into());
    } else {
        return Some(without_usage(login, NOT_LOGGED_IN));
    }
    match codex_limits(&dir.join("sessions")) {
        Some((limits, at)) => {
            login.usage = "transcript".into();
            login.limits = limits;
            login.as_of = Some(at);
        }
        None => login = without_usage(login, "No usage report yet: no Codex session here has written its limits"),
    }
    Some(login)
}

/// The claims of a JSON Web Token, unchecked: only to show them.
fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = data_encoding::BASE64URL_NOPAD.decode(payload.trim_end_matches('=').as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The newest limits in Codex's newest transcripts, and when they were.
fn codex_limits(sessions: &Path) -> Option<(Vec<AgentLimit>, u64)> {
    newest_files(sessions, 3, CODEX_FILES).iter().find_map(|file| {
        let lines = jsonl::tail(file, 512 * 1024).ok()?;
        lines.split(|&b| b == b'\n').rev().filter(|line| line.windows(11).any(|w| w == b"rate_limits")).find_map(|line| {
            let line: Value = serde_json::from_slice(line).ok()?;
            (line.pointer("/payload/type")?.as_str()? == "token_count").then(|| codex_line(&line)).flatten()
        })
    })
}

/// The limits of one `token_count` line: the primary window (5 hours) and
/// the secondary one (a week).
fn codex_line(line: &Value) -> Option<(Vec<AgentLimit>, u64)> {
    let at = time(line.get("timestamp"))?;
    let windows = line.pointer("/payload/rate_limits")?.as_object()?;
    let limits: Vec<AgentLimit> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| {
            let window = windows.get(key)?;
            let percent = window.get("used_percent")?.as_f64()?;
            let name = match window.get("window_minutes").and_then(Value::as_u64) {
                Some(300) => "codex-5h".to_string(),
                Some(10080) => "codex-weekly".to_string(),
                Some(minutes) => format!("codex-{minutes}m"),
                None => format!("codex-{key}"),
            };
            // Older versions wrote the seconds left.
            let resets = time(window.get("resets_at")).or_else(|| Some(at + window.get("resets_in_seconds")?.as_u64()?));
            Some(AgentLimit { name, percent, resets })
        })
        .collect();
    (!limits.is_empty()).then_some((limits, at))
}

/// The `count` newest files `depth` folders down (`YYYY/MM/DD/rollout-…`):
/// their names sort by time.
fn newest_files(dir: &Path, depth: usize, count: usize) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    let mut found = Vec::new();
    for path in names {
        if found.len() >= count {
            break;
        }
        if depth == 0 {
            if path.extension().is_some_and(|e| e == "jsonl") {
                found.push(path);
            }
        } else if path.is_dir() {
            found.extend(newest_files(&path, depth - 1, count - found.len()));
        }
    }
    found
}

// MARK: Gemini CLI

/// Its Google account (`google_accounts.json`) or the kind of login in its
/// settings. It has no documented usage API: no usage report.
fn gemini(env: &Env, installed: bool) -> Option<AgentLogin> {
    let dir = crate::ops::home(env).ok()?.join(".gemini");
    let email = read_json(&dir.join("google_accounts.json")).and_then(|accounts| text(&accounts, "/active"));
    if email.is_none() && !installed {
        return None;
    }
    let settings = read_json(&dir.join("settings.json")).unwrap_or_default();
    let kind = text(&settings, "/security/auth/selectedType").or_else(|| text(&settings, "/selectedAuthType"));
    let mut login = login("gemini");
    login.email = email;
    login.plan = match kind.as_deref() {
        Some("gemini-api-key") => Some("API key".into()),
        Some("vertex-ai") => Some("Vertex AI".into()),
        _ => None,
    };
    if login.email.is_none() && login.plan.is_none() {
        return Some(without_usage(login, NOT_LOGGED_IN));
    }
    Some(without_usage(login, "No usage report: Gemini CLI has no documented usage API"))
}

// MARK: Pi

/// Pi signs in to providers (`auth.json`: one entry for each), and pays them
/// by the token. What a reply cost says nothing about a subscription: no
/// plan, no limits. Only the names of the entries are read.
fn pi(env: &Env, installed: bool) -> Option<AgentLogin> {
    let auth = read_json(&crate::logbook::pi::agent_dir(env)?.join("auth.json"));
    let providers = auth.as_ref().and_then(Value::as_object).map_or(0, |entries| entries.len());
    if providers == 0 && !installed {
        return None;
    }
    let login = login("pi");
    if providers == 0 {
        return Some(without_usage(login, NOT_LOGGED_IN));
    }
    Some(without_usage(login, "No usage report: Pi pays its providers by the token, which is no subscription's limit"))
}

// MARK: Grok Build

/// Its login in `auth.json`; its weekly pool and plan from the calls of its
/// usage panel (with grok's own token, never refreshed here).
async fn grok(env: &Env, installed: bool, asker: &Asker) -> Option<AgentLogin> {
    let dir = agent_dir(env, "GROK_HOME", ".grok")?;
    let entry = read_json(&dir.join("auth.json")).and_then(|auth| auth.as_object()?.values().next().cloned());
    let mut login = login("grok");
    let Some(entry) = entry else {
        return installed.then(|| without_usage(login, NOT_LOGGED_IN));
    };
    login.email = text(&entry, "/email");
    match text(&entry, "/key") {
        Some(token) => asker.usage(&mut login, grok_usage(token)).await,
        None => return Some(without_usage(login, NOT_LOGGED_IN)),
    }
    Some(login)
}

async fn grok_usage(token: String) -> Answer {
    let client = match client() {
        Ok(client) => client,
        Err(e) => return failed(e, false),
    };
    let ask =
        |url: &str| client.get(url).bearer_auth(&token).header("x-xai-token-auth", "xai-grok-cli").header("accept", "application/json");
    let (billing, settings) = tokio::join!(
        send(ask("https://cli-chat-proxy.grok.com/v1/billing?format=credits")),
        send(ask("https://cli-chat-proxy.grok.com/v1/settings"))
    );
    let plan = settings.ok().and_then(|(_, body)| text(&body, "/subscription_tier_display"));
    match billing {
        Ok((status, body)) => match grok_limits(status, &body) {
            Answer::Limits { limits, .. } => Answer::Limits { limits, plan },
            failure => failure,
        },
        Err(e) => failed(e, false),
    }
}

fn grok_limits(status: u16, body: &Value) -> Answer {
    if text(body, "/config/currentPeriod/type").as_deref() == Some("USAGE_PERIOD_TYPE_WEEKLY") {
        let percent = body.pointer("/config/creditUsagePercent").and_then(Value::as_f64).unwrap_or(0.0);
        let limit = AgentLimit { name: "grok-weekly".into(), percent, resets: time(body.pointer("/config/billingPeriodEnd")) };
        return Answer::Limits { limits: vec![limit], plan: None };
    }
    if status == 401 {
        return failed("Grok login expired: open grok here to renew it", false);
    }
    let message = text(body, "/error/message").or_else(|| text(body, "/message"));
    failed(message.unwrap_or_else(|| format!("no usage answer (HTTP {status})")), status == 429)
}

// MARK: Antigravity CLI

/// Its login in the Keychain on macOS, else in its token file (where agy
/// goes when it has no keyring); its quota from the call of its `/usage`
/// (with agy's own token, never refreshed here).
async fn antigravity(env: &Env, installed: bool, asker: &Asker) -> Option<AgentLogin> {
    let dir = crate::ops::home(env).ok()?.join(".gemini/antigravity-cli");
    let token = match antigravity_keychain(env).await {
        Some(token) => Some(token),
        None => read_json(&dir.join("antigravity-oauth-token")),
    };
    let mut login = login("antigravity");
    let Some(token) = token else {
        if !installed {
            return None;
        }
        return Some(without_usage(login, "Antigravity CLI is not logged in here: run agy to log in"));
    };
    login.email = text(&token, "/id_token_email");
    // agy writes it for a Google Cloud login with a license, not for a
    // personal Google account: that one's plan comes from `loadCodeAssist`.
    login.plan = text(&token, "/tier_display_name");
    let Some(access) = text(&token, "/token/access_token") else {
        return Some(without_usage(login, "Antigravity CLI is not logged in here: run agy to log in"));
    };
    let project = std::fs::read_to_string(dir.join("cache/default_project_id.txt")).map(|p| p.trim().to_string()).unwrap_or_default();
    let project = if project.is_empty() { text(&token, "/project_id") } else { Some(project) };
    let project = project.unwrap_or_else(|| "default-cli-project".to_string());
    asker.usage(&mut login, antigravity_usage(access, project, env)).await;
    Some(login)
}

/// agy's login on macOS: go-keyring's item of the login Keychain (service
/// `gemini`, account `antigravity`, as agy 1.4.10 names it), the JSON of its
/// token file.
async fn antigravity_keychain(env: &Env) -> Option<Value> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    go_keyring(&keychain("gemini", Some("antigravity"), env).await?)
}

/// A value as go-keyring stores it on macOS: base64 behind its prefix.
fn go_keyring(secret: &[u8]) -> Option<Value> {
    let secret = secret.trim_ascii();
    match secret.strip_prefix(b"go-keyring-base64:") {
        Some(encoded) => serde_json::from_slice(&data_encoding::BASE64.decode(encoded).ok()?).ok(),
        None => serde_json::from_slice(secret).ok(),
    }
}

/// The client that both calls name, as agy names itself. The server
/// goes by it: for an old version its answer leaves out the Gemini models'
/// limits, with no error (Board #374). So it is the installed agy's version,
/// and the limits are the ones that its own `/usage` shows.
async fn agy_client(env: &Env) -> String {
    let version = crate::agents::installed_version("agy", env).await;
    format!("antigravity/cli/{}", version.as_deref().unwrap_or(AGY_VERSION))
}

/// Its quota, and its plan from `loadCodeAssist`: the token of a personal
/// Google account has no `tier_display_name`.
async fn antigravity_usage(token: String, project: String, env: &Env) -> Answer {
    let client = match client() {
        Ok(client) => client,
        Err(e) => return failed(e, false),
    };
    let agy = agy_client(env).await;
    let os = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let ask = |method: &str, body: Value| {
        client
            .post(format!("https://cloudcode-pa.googleapis.com/v1internal:{method}"))
            .bearer_auth(&token)
            .header("content-type", "application/json")
            .header("user-agent", format!("{agy} {os}/{arch}"))
            .body(body.to_string())
    };
    let platform = format!("{os}_{arch}").to_uppercase();
    let metadata = serde_json::json!({ "ideType": "ANTIGRAVITY", "platform": platform, "pluginType": "GEMINI" });
    let (quota, tier) = tokio::join!(
        send(ask("retrieveUserQuotaSummary", serde_json::json!({ "project": project }))),
        send(ask("loadCodeAssist", serde_json::json!({ "cloudaicompanionProject": project, "metadata": metadata })))
    );
    let plan = tier.ok().and_then(|(_, body)| antigravity_plan(&body));
    match quota {
        Ok((status, body)) => match antigravity_limits(status, &body) {
            Answer::Limits { limits, .. } => Answer::Limits { limits, plan },
            failure => failure,
        },
        Err(e) => failed(e, false),
    }
}

/// The plan in `loadCodeAssist`'s answer: the paid tier's name ("Google AI
/// Pro", as agy's header shows it). The current tier's is "Antigravity"
/// for every login, so no plan.
fn antigravity_plan(body: &Value) -> Option<String> {
    text(body.get("response").unwrap_or(body), "/paidTier/name")
}

fn antigravity_limits(status: u16, body: &Value) -> Answer {
    let answer = body.get("response").unwrap_or(body);
    if let Some(groups) = answer.get("groups").and_then(Value::as_array) {
        let buckets = groups.iter().filter_map(|g| g.get("buckets")?.as_array()).flatten();
        let limits = buckets.filter_map(|bucket| {
            let left = bucket.get("remainingFraction")?.as_f64()?;
            Some(AgentLimit { name: text(bucket, "/bucketId")?, percent: (1.0 - left) * 100.0, resets: time(bucket.get("resetTime")) })
        });
        return Answer::Limits { limits: limits.collect(), plan: None };
    }
    let code = body.pointer("/error/code").and_then(Value::as_u64).map_or(status, |c| c as u16);
    if code == 401 {
        return failed("Antigravity CLI login expired: open agy here to renew it", false);
    }
    failed(text(body, "/error/message").unwrap_or_else(|| format!("no quota answer (HTTP {status})")), code == 429)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn limit(name: &str, percent: f64, resets: Option<u64>) -> AgentLimit {
        AgentLimit { name: name.into(), percent, resets }
    }

    #[test]
    fn plans_by_their_names() {
        assert_eq!(plan_name(Some("max".into()), Some("default_claude_max_20x")).as_deref(), Some("Max 20x"));
        assert_eq!(plan_name(Some("pro".into()), Some("default_claude_pro")).as_deref(), Some("Pro"));
        assert_eq!(plan_name(Some("plus".into()), None).as_deref(), Some("Plus"));
        assert_eq!(plan_name(None, Some("x_5x")), None);
    }

    #[test]
    fn claudes_windows_and_its_errors() {
        let body = json!({
            "five_hour": {"utilization": 12.0, "resets_at": "2026-12-26T15:00:00.138070+00:00"},
            "seven_day": {"utilization": 40.5, "resets_at": null},
            "seven_day_opus": null,
            "extra_usage": {"utilization": 1.0}
        });
        let Answer::Limits { limits, .. } = claude_limits(200, &body) else { panic!("limits") };
        assert_eq!(limits, [limit("five_hour", 12.0, parse_time("2026-12-26T15:00:00Z")), limit("seven_day", 40.5, None)]);
        let limited = json!({"error": {"type": "rate_limit_error", "message": "Rate limited"}});
        assert_eq!(claude_limits(429, &limited), failed("Rate limited", true));
        assert_eq!(claude_limits(401, &json!({})), failed("Claude login expired: open claude here to renew it", false));
        assert_eq!(claude_limits(500, &Value::Null), failed("no usage answer (HTTP 500)", false));
    }

    #[test]
    fn grok_and_antigravity_answers() {
        let weekly = json!({"config": {"currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY"}, "creditUsagePercent": 33.0, "billingPeriodEnd": "2026-12-28T00:00:00Z"}});
        assert_eq!(
            grok_limits(200, &weekly),
            Answer::Limits { limits: vec![limit("grok-weekly", 33.0, parse_time("2026-12-28T00:00:00Z"))], plan: None }
        );
        assert_eq!(grok_limits(401, &json!({})), failed("Grok login expired: open grok here to renew it", false));
        assert_eq!(grok_limits(429, &json!({"message": "slow down"})), failed("slow down", true));

        let quota = json!({"response": {"groups": [{"buckets": [
            {"bucketId": "gemini-5h", "remainingFraction": 0.75, "resetTime": "2026-12-26T18:00:00Z"},
            {"bucketId": "3p-weekly", "remainingFraction": null}
        ]}]}});
        assert_eq!(
            antigravity_limits(200, &quota),
            Answer::Limits { limits: vec![limit("gemini-5h", 25.0, parse_time("2026-12-26T18:00:00Z"))], plan: None }
        );
        assert_eq!(
            antigravity_limits(200, &json!({"error": {"code": 401}})),
            failed("Antigravity CLI login expired: open agy here to renew it", false)
        );
        assert_eq!(antigravity_limits(429, &json!({"error": {"code": 429, "message": "quota"}})), failed("quota", true));

        let free = json!({"currentTier": {"id": "free-tier", "name": "Antigravity"}, "cloudaicompanionProject": "aicode-consumers"});
        assert_eq!(antigravity_plan(&free), None);
        let mut paid = free.clone();
        paid["paidTier"] = json!({"id": "g1-pro-tier", "name": "Google AI Pro", "description": "Google AI Pro"});
        assert_eq!(antigravity_plan(&paid).as_deref(), Some("Google AI Pro"));
        assert_eq!(antigravity_plan(&json!({"error": {"code": 401}})), None);
    }

    fn jwt(claims: &Value) -> String {
        format!("e30.{}.sig", data_encoding::BASE64URL_NOPAD.encode(claims.to_string().as_bytes()))
    }

    #[test]
    fn codex_login_and_limits_from_its_newest_transcript() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".codex");
        let env: Env = [("HOME".to_string(), home.path().display().to_string())].into();
        assert_eq!(codex(&env, false), None);
        assert_eq!(codex(&env, true).unwrap().error.as_deref(), Some(NOT_LOGGED_IN));

        let claims = json!({"email": "o@x", "https://api.openai.com/auth": {"chatgpt_plan_type": "pro", "chatgpt_account_id": "acc"}});
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("auth.json"),
            json!({"OPENAI_API_KEY": null, "tokens": {"id_token": jwt(&claims), "access_token": "secret"}}).to_string(),
        )
        .unwrap();
        let login = codex(&env, false).unwrap();
        assert_eq!((login.email.as_deref(), login.plan.as_deref(), login.account.as_deref()), (Some("o@x"), Some("Pro"), Some("acc")));
        assert_eq!((login.usage.as_str(), login.limits.len()), ("none", 0));
        assert!(login.error.unwrap().starts_with("No usage report"));

        let older = dir.join("sessions/2026/12/24");
        let newer = dir.join("sessions/2026/12/25");
        fs::create_dir_all(&older).unwrap();
        fs::create_dir_all(&newer).unwrap();
        let line = |time: &str, primary: f64| {
            json!({"timestamp": time, "type": "event_msg", "payload": {"type": "token_count", "info": null, "rate_limits": {
                "primary": {"used_percent": primary, "window_minutes": 300, "resets_at": 1_798_200_000u64},
                "secondary": {"used_percent": 61.0, "window_minutes": 10080, "resets_in_seconds": 100}
            }}})
            .to_string()
        };
        fs::write(older.join("rollout-2026-12-24T10-00-00-a.jsonl"), line("2026-12-24T10:00:00Z", 90.0) + "\n").unwrap();
        // The newest transcript says nothing of its limits yet: the one before it.
        fs::write(
            newer.join("rollout-2026-12-25T09-00-00-b.jsonl"),
            line("2026-12-25T09:00:00Z", 5.0) + "\n" + &line("2026-12-25T09:05:00Z", 7.0) + "\n",
        )
        .unwrap();
        fs::write(newer.join("rollout-2026-12-25T11-00-00-c.jsonl"), "{\"type\":\"session_meta\"}\n").unwrap();
        let login = codex(&env, false).unwrap();
        let at = parse_time("2026-12-25T09:05:00Z").unwrap();
        assert_eq!((login.usage.as_str(), login.as_of, login.error), ("transcript", Some(at), None));
        assert_eq!(login.limits, [limit("codex-5h", 7.0, Some(1_798_200_000)), limit("codex-weekly", 61.0, Some(at + 100))]);
    }

    #[test]
    fn gemini_has_no_usage_report() {
        let home = tempfile::tempdir().unwrap();
        let env: Env = [("HOME".to_string(), home.path().display().to_string())].into();
        assert_eq!(gemini(&env, false), None);
        assert_eq!(gemini(&env, true).unwrap().error.as_deref(), Some(NOT_LOGGED_IN));
        fs::create_dir_all(home.path().join(".gemini")).unwrap();
        fs::write(home.path().join(".gemini/google_accounts.json"), r#"{"active":"o@x","old":[]}"#).unwrap();
        let login = gemini(&env, false).unwrap();
        assert_eq!((login.email.as_deref(), login.usage.as_str(), login.limits.len()), (Some("o@x"), "none", 0));
        assert_eq!(login.error.as_deref(), Some("No usage report: Gemini CLI has no documented usage API"));
    }

    #[test]
    fn antigravity_login_as_go_keyring_stores_it() {
        let json = r#"{"id_token_email":"a@x","token":{"access_token":"secret"}}"#;
        let stored = format!("go-keyring-base64:{}\n", data_encoding::BASE64.encode(json.as_bytes()));
        let token = go_keyring(stored.as_bytes()).unwrap();
        assert_eq!((text(&token, "/id_token_email"), text(&token, "/token/access_token")), (Some("a@x".into()), Some("secret".into())));
        assert_eq!(go_keyring(json.as_bytes()), Some(token));
        assert_eq!(go_keyring(b"go-keyring-base64:not base64"), None);
    }

    #[tokio::test]
    async fn antigravitys_quota_call_names_the_installed_agy() {
        let bin = tempfile::tempdir().unwrap();
        let env: Env = [("PATH".to_string(), bin.path().display().to_string())].into();
        assert_eq!(agy_client(&env).await, format!("antigravity/cli/{AGY_VERSION}"));
        crate::testing::script(bin.path(), "agy", "echo 1.5.2");
        assert_eq!(agy_client(&env).await, "antigravity/cli/1.5.2");
    }

    #[tokio::test]
    async fn grok_and_antigravity_logins_without_asking() {
        let home = tempfile::tempdir().unwrap();
        let env: Env = [("HOME".to_string(), home.path().display().to_string())].into();
        let asker = Asker { skip: vec!["grok".into(), "antigravity".into()] };
        assert_eq!(grok(&env, false, &asker).await, None);
        assert_eq!(antigravity(&env, false, &asker).await, None);
        fs::create_dir_all(home.path().join(".grok")).unwrap();
        fs::write(home.path().join(".grok/auth.json"), r#"{"https://accounts.x.ai":{"email":"g@x","key":"secret"}}"#).unwrap();
        let grok = grok(&env, false, &asker).await.unwrap();
        assert_eq!((grok.email.as_deref(), grok.usage.as_str()), (Some("g@x"), "skipped"));
        let agy = home.path().join(".gemini/antigravity-cli");
        fs::create_dir_all(&agy).unwrap();
        fs::write(agy.join("antigravity-oauth-token"), r#"{"id_token_email":"a@x","token":{"access_token":"secret"}}"#).unwrap();
        let login = antigravity(&env, false, &asker).await.unwrap();
        assert_eq!((login.email.as_deref(), login.plan, login.usage.as_str()), (Some("a@x"), None, "skipped"));
        let licensed = r#"{"id_token_email":"a@x","tier_display_name":"Some Plan","token":{"access_token":"secret"}}"#;
        fs::write(agy.join("antigravity-oauth-token"), licensed).unwrap();
        let login = antigravity(&env, false, &asker).await.unwrap();
        assert_eq!((login.plan.as_deref(), login.usage.as_str()), (Some("Some Plan"), "skipped"));
    }
}
