//! What Autopilot needs from each machine (et-ios docs/PLAN-autopilot.md
//! §3.1, Board #118): the usage of its Claude login (the 5-hour and weekly
//! windows that Claude's `/usage` shows), its git repositories, and its
//! abilities (OS, CPU, cores, memory, Xcode, iOS simulator, GPU, Docker/Podman,
//! Nix). Every 5 minutes etd sends them to the Board's machine as
//! `Op::Capacity` (abilities are probed once an hour). The token never leaves
//! the machine, and never goes on a command line: curl reads it from stdin.
//!
//! A machine with no Claude login still sends its abilities and repositories
//! (with `NO_LOGIN`), so `etd machines` lists it while Autopilot never starts
//! an agent there. A login that is there but does not work (Claude Code blanks
//! the token when it cannot refresh it, the keychain refuses, the usage API
//! says no) is sent as the report's `error`, which the Board shows.
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::abilities::Abilities;
use et_proto::autopilot::{parse_time, Window, NO_LOGIN};
use et_proto::board::{Ask, Caller, Op, Reply};
use et_proto::Response;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::server::State;
use crate::tmux::Env;

const EVERY: Duration = Duration::from_secs(5 * 60);
/// Abilities (OS, hardware, Xcode, GPU, Docker/Podman, Nix) change seldom:
/// probe again once an hour (Board #118).
const ABILITIES_EVERY: Duration = Duration::from_secs(60 * 60);
/// After the usage API said "rate limited".
const BACK_OFF: Duration = Duration::from_secs(15 * 60);
/// `security` may wait for an answer to a keychain dialog nobody sees.
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// `security`'s exit status for "no such item" (errSecItemNotFound).
const NO_ITEM: i32 = 44;
const LOGGED_OUT: &str = "Claude Code's login expired or was logged out: run claude there, then /login";
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// One reading of the usage API.
#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub five_hour: Option<Window>,
    pub weekly: Option<Window>,
    pub error: String,
    pub rate_limited: bool,
}

impl Usage {
    fn failed(error: String) -> Usage {
        Usage { five_hour: None, weekly: None, error, rate_limited: false }
    }
}

/// The usage API's answer, read: `five_hour` and `seven_day`, each
/// `{utilization, resets_at}`; or `{error: {type, message}}`.
pub fn parse(json: &str) -> Usage {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Usage::failed("the usage API gave no JSON".into());
    };
    let window = |key: &str| {
        let w = v.get(key)?;
        Some(Window { used: w.get("utilization")?.as_f64()?, resets: w.get("resets_at").and_then(|r| r.as_str()).and_then(parse_time) })
    };
    let (five_hour, weekly) = (window("five_hour"), window("seven_day"));
    if five_hour.is_some() || weekly.is_some() {
        return Usage { five_hour, weekly, error: String::new(), rate_limited: false };
    }
    let error = v["error"]["message"].as_str().unwrap_or("no usage in the answer").to_string();
    Usage { five_hour: None, weekly: None, error, rate_limited: v["error"]["type"] == "rate_limit_error" }
}

/// The Claude login on this machine.
#[derive(Debug, PartialEq)]
enum Login {
    /// Claude Code has never logged in here, or `/logout` removed the login.
    None,
    Token(String),
    /// There is a login, and why it gives no token.
    Broken(String),
}

/// The Claude login's access token: `.credentials.json` in Claude Code's
/// folder (`claude_dir`), and on
/// macOS also the keychain item Claude Code keeps.
/// On macOS Claude Code refreshes the keychain item, so a credentials file
/// left there goes stale: the login with the later `expiresAt` wins.
async fn login(env: &Env) -> Login {
    let file = crate::logbook::claude::dir(env).and_then(|dir| std::fs::read_to_string(dir.join(".credentials.json")).ok());
    let keychain = if cfg!(target_os = "macos") { keychain(env, KEYCHAIN_TIMEOUT).await } else { Ok(None) };
    best(keychain, file.as_deref())
}

/// The macOS keychain item Claude Code keeps its login in; None: no such item.
async fn keychain(env: &Env, limit: Duration) -> Result<Option<String>, String> {
    let run = Command::new("security")
        .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(limit, run).await {
        Err(_) => return Err(format!("the keychain did not give Claude Code's login in {} s", limit.as_secs())),
        Ok(Err(e)) => return Err(format!("the keychain could not be read: {e}")),
        Ok(Ok(out)) => out,
    };
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned())),
        Some(NO_ITEM) => Ok(None),
        _ => Err(format!("the keychain did not give Claude Code's login (security: {})", out.status)),
    }
}

/// A login's access token and its `expiresAt` (ms; 0 when not given).
fn token(text: &str) -> Option<(String, i64)> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let oauth = &v["claudeAiOauth"];
    let token = oauth["accessToken"].as_str().filter(|t| !t.is_empty())?;
    Some((token.to_string(), oauth["expiresAt"].as_i64().unwrap_or(0)))
}

/// `text` holds a Claude login, with a token or (expired) without. A file
/// with only the logins of MCP servers holds none.
fn holds_login(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text.trim()).is_ok_and(|v| v["claudeAiOauth"].is_object())
}

/// Of the logins found, the token that expires last; on a tie the
/// keychain's. No token: why, if there is a login all the same.
fn best(keychain: Result<Option<String>, String>, file: Option<&str>) -> Login {
    let (keychain, refused) = match keychain {
        Ok(text) => (text, None),
        Err(e) => (None, Some(e)),
    };
    let texts = [keychain.as_deref(), file];
    match texts.map(|t| t.and_then(token)) {
        [Some(a), Some(b)] => Login::Token(if b.1 > a.1 { b.0 } else { a.0 }),
        [Some(a), None] | [None, Some(a)] => Login::Token(a.0),
        [None, None] => match refused {
            Some(why) => Login::Broken(why),
            None if texts.iter().flatten().any(|t| holds_login(t)) => Login::Broken(LOGGED_OUT.into()),
            None => Login::None,
        },
    }
}

/// Asks the usage API with `token`; curl reads the header from stdin.
async fn ask(env: &Env, token: &str) -> anyhow::Result<String> {
    if token.contains(['"', '\n', '\\']) {
        bail!("the token has characters a curl config cannot hold");
    }
    let mut child = Command::new("curl")
        .args(["--silent", "--max-time", "10", "--config", "-", USAGE_URL])
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("curl")?;
    let config = format!("header = \"Authorization: Bearer {token}\"\nheader = \"anthropic-beta: oauth-2025-04-20\"\n");
    let mut stdin = child.stdin.take().context("curl's stdin")?;
    stdin.write_all(config.as_bytes()).await?;
    drop(stdin);
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output()).await.context("curl took too long")??;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// This machine's usage now (or why there is none), or None when there is no
/// Claude login.
pub async fn read(env: &Env) -> Option<Usage> {
    Some(match login(env).await {
        Login::None => return None,
        Login::Broken(why) => Usage::failed(why),
        Login::Token(token) => match ask(env, &token).await {
            Ok(json) => parse(&json),
            Err(e) => Usage::failed(format!("{e:#}")),
        },
    })
}

/// The git repositories in the home folder: `~/<name>/.git` folders (a
/// worktree's `.git` is a file: not listed), so Autopilot starts a task
/// only where its repository is.
pub fn projects() -> Vec<String> {
    let Some(home) = dirs::home_dir() else { return vec![] };
    let Ok(entries) = std::fs::read_dir(home) else { return vec![] };
    let mut names: Vec<String> =
        entries.flatten().filter(|e| e.path().join(".git").is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// Every 5 minutes: this machine's usage (when it has a Claude login) and
/// abilities (probed once an hour) to the Board's machine. The log says each
/// change once: that reports go out, why there is no usage, why the Board did
/// not take one.
pub async fn run(state: Arc<State>) {
    let mut said = None;
    let mut reported_login = false;
    let mut last_abilities: Option<(Instant, Abilities)> = None;
    loop {
        let abilities = match &last_abilities {
            Some((at, a)) if at.elapsed() < ABILITIES_EVERY => a.clone(),
            _ => {
                let fresh = crate::abilities::probe(state.env()).await;
                last_abilities = Some((Instant::now(), fresh.clone()));
                fresh
            }
        };
        let (usage, has_login) = match read(state.env()).await {
            Some(usage) => {
                reported_login = true;
                (usage, true)
            }
            // It had a login since etd started: the Board shows that it logged out.
            None if reported_login => (Usage::failed(LOGGED_OUT.into()), true),
            // No Claude login: still send abilities and repositories (Board #118).
            None => (Usage::failed(NO_LOGIN.into()), false),
        };
        let mut wait = EVERY;
        if usage.rate_limited {
            wait = BACK_OFF;
        }
        let error = usage.error.clone();
        let refused = send(&state, usage, abilities).await;
        let now = match (refused, has_login, error.is_empty()) {
            (Some(e), true, _) => format!("autopilot: the Board did not take this machine's Claude usage: {e}"),
            (Some(e), false, _) => format!("autopilot: the Board did not take this machine's abilities: {e}"),
            (None, false, _) => "autopilot: no Claude login here; abilities go to the Board every 5 min".to_string(),
            (None, true, false) => format!("autopilot: no Claude usage: {error}"),
            (None, true, true) => "autopilot: this machine's Claude usage goes to the Board every 5 min".to_string(),
        };
        if said.as_ref() != Some(&now) {
            if now.contains("goes to the Board every") || now.contains("go to the Board every") {
                info!("{now}");
            } else {
                warn!("{now}");
            }
            said = Some(now);
        }
        sleep_or_wake(wait).await;
    }
}

/// Waits for `wait`, or less when this computer slept meanwhile: the Board
/// hears soon that it is back, and starts what waits for it (Board #122).
async fn sleep_or_wake(wait: Duration) {
    let mut look = crate::wake::Look::default();
    let until = Instant::now() + wait;
    while !look.slept(crate::wake::asleep()) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left.min(Duration::from_secs(10))).await;
    }
}

/// Sends one report; the Board's error, if it gave one.
async fn send(state: &State, usage: Usage, abilities: Abilities) -> Option<String> {
    let op = Op::Capacity {
        five_hour: usage.five_hour,
        weekly: usage.weekly,
        error: usage.error,
        limited_until: 0,
        projects: projects(),
        abilities: Some(abilities),
    };
    let ask = Ask { by: Caller::You { project: String::new() }, op };
    let json = serde_json::to_string(&ask).unwrap_or_default();
    let reply = crate::board::handle(state.endpoint(), state.paths(), state.connections(), crate::board::Source::Socket, &json).await;
    debug!("capacity: {reply:?}");
    let Response::Board { json } = reply else { return Some("an unexpected answer".into()) };
    match serde_json::from_str(&json) {
        Ok(Reply::Error { error }) => Some(error),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Board #162. (macOS asks the keychain too.)
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn the_login_is_in_claudes_own_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (home, other) = (dir.path().join("home"), dir.path().join("other"));
        for (d, token) in [(home.join(".claude"), "home"), (other.clone(), "other")] {
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(".credentials.json"), format!(r#"{{"claudeAiOauth":{{"accessToken":"{token}"}}}}"#)).unwrap();
        }
        let mut env: Env = [("HOME".to_string(), home.display().to_string())].into_iter().collect();
        assert_eq!(login(&env).await, Login::Token("home".into()));
        env.insert("CLAUDE_CONFIG_DIR".into(), other.display().to_string());
        assert_eq!(login(&env).await, Login::Token("other".into()));
    }

    #[test]
    fn the_usage_answer_reads() {
        let usage = parse(
            r#"{"five_hour":{"utilization":34.0,"resets_at":"2026-12-18T22:00:00.512+00:00"},"seven_day":{"utilization":12.5,"resets_at":null},"seven_day_opus":null}"#,
        );
        assert_eq!(usage.five_hour, Some(Window { used: 34.0, resets: Some(1_797_631_200) }));
        assert_eq!(usage.weekly, Some(Window { used: 12.5, resets: None }));
        assert_eq!(usage.error, "");
        let limited = parse(r#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#);
        assert!(limited.rate_limited);
        assert_eq!(limited.error, "Rate limited");
        assert_eq!(parse("<html>").error, "the usage API gave no JSON");
    }

    #[test]
    fn the_later_login_wins() {
        let at = |token: &str, expires: i64| format!(r#"{{"claudeAiOauth":{{"accessToken":"{token}","expiresAt":{expires}}}}}"#);
        let (fresh, stale) = (at("fresh", 2_000), at("stale", 1_000));
        let token = |t: &str| Login::Token(t.into());
        let item = |text: &str| Ok(Some(text.to_string()));
        assert_eq!(best(item(&fresh), Some(&stale)), token("fresh"));
        assert_eq!(best(item(&stale), Some(&fresh)), token("fresh"));
        assert_eq!(best(item(&at("keychain", 5)), Some(&at("file", 5))), token("keychain"));
        assert_eq!(best(Ok(None), Some(&stale)), token("stale"));
        assert_eq!(best(item("not json"), Some(&stale)), token("stale"));
        assert_eq!(best(Err("locked".into()), Some(&stale)), token("stale"));
        assert_eq!(best(Ok(None), None), Login::None);
    }

    #[test]
    fn a_login_without_a_token_says_why() {
        // What Claude Code leaves when it cannot refresh the login (mac-mini, 2026-12-20).
        let blank = r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#;
        let expired = || Login::Broken(LOGGED_OUT.into());
        assert_eq!(best(Ok(Some(blank.into())), None), expired());
        assert_eq!(best(Ok(None), Some(blank)), expired());
        assert_eq!(best(Err("locked".into()), None), Login::Broken("locked".into()));
        assert_eq!(best(Ok(None), Some(r#"{"mcpOAuth":{}}"#)), Login::None, "only MCP logins");
    }

    #[tokio::test]
    async fn the_keychain_answers_or_says_why() {
        let dir = tempfile::tempdir().unwrap();
        crate::testing::script(dir.path(), "security", "eval \"$ANSWER\"");
        let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default());
        // A busy machine (an Xcode build beside it) can take over a second
        // to start the script: only the dialog nobody answers gets 1 s.
        let ask = |answer: &str, limit: u64| {
            let env: Env = [("PATH".to_string(), path.clone()), ("ANSWER".to_string(), answer.to_string())].into_iter().collect();
            async move { keychain(&env, Duration::from_secs(limit)).await }
        };
        assert_eq!(ask("echo item", 10).await, Ok(Some("item\n".into())));
        assert_eq!(ask("exit 44", 10).await, Ok(None));
        assert!(ask("exit 36", 10).await.unwrap_err().contains("36"));
        assert!(ask("exec sleep 20", 1).await.unwrap_err().contains("in 1 s"), "a dialog nobody answers");
    }
}
