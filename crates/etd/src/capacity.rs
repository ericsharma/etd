//! What Autopilot needs from each machine (et-ios docs/PLAN-autopilot.md
//! §3.1): the usage of its Claude login, the 5-hour and weekly windows that
//! Claude's `/usage` shows. Every 5 minutes etd reads them (the usage API,
//! with the login's token; PLAN-agents §2) and sends them to the Board's
//! machine as `Op::Capacity`. The token never leaves the machine, and never
//! goes on a command line: curl reads it from its standard input.
//!
//! A machine with no Claude login sends nothing, so Autopilot never starts
//! an agent there.
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::autopilot::{parse_time, Window};
use et_proto::board::{Ask, Caller, Op};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, info};

use crate::server::State;
use crate::tmux::Env;

const EVERY: Duration = Duration::from_secs(5 * 60);
/// After the usage API said "rate limited".
const BACK_OFF: Duration = Duration::from_secs(15 * 60);
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// One reading of the usage API.
#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub five_hour: Option<Window>,
    pub weekly: Option<Window>,
    pub error: String,
    pub rate_limited: bool,
}

/// The usage API's answer, read: `five_hour` and `seven_day`, each
/// `{utilization, resets_at}`; or `{error: {type, message}}`.
pub fn parse(json: &str) -> Usage {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Usage { five_hour: None, weekly: None, error: "the usage API gave no JSON".into(), rate_limited: false };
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

/// The Claude login's access token: `~/.claude/.credentials.json`, and on
/// macOS also the keychain item Claude Code keeps. None: no Claude login here.
/// On macOS Claude Code refreshes the keychain item, so a credentials file
/// left there goes stale: the login with the later `expiresAt` wins.
async fn token(env: &Env) -> Option<String> {
    let home = dirs::home_dir()?;
    let file = std::fs::read_to_string(home.join(".claude/.credentials.json")).ok();
    let keychain = if cfg!(target_os = "macos") { keychain(env).await } else { None };
    best(keychain.as_deref(), file.as_deref())
}

/// The macOS keychain item Claude Code keeps its login in.
async fn keychain(env: &Env) -> Option<String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// A login's access token and its `expiresAt` (ms; 0 when not given).
fn login(text: &str) -> Option<(String, i64)> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let oauth = &v["claudeAiOauth"];
    let token = oauth["accessToken"].as_str().filter(|t| !t.is_empty())?;
    Some((token.to_string(), oauth["expiresAt"].as_i64().unwrap_or(0)))
}

/// Of the logins found, the token that expires last; on a tie the first
/// (the keychain's).
fn best(first: Option<&str>, second: Option<&str>) -> Option<String> {
    match (first.and_then(login), second.and_then(login)) {
        (Some(a), Some(b)) => Some(if b.1 > a.1 { b.0 } else { a.0 }),
        (a, b) => a.or(b).map(|l| l.0),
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

/// This machine's usage now, or None when there is no Claude login.
pub async fn read(env: &Env) -> Option<Usage> {
    let token = token(env).await?;
    Some(match ask(env, &token).await {
        Ok(json) => parse(&json),
        Err(e) => Usage { five_hour: None, weekly: None, error: format!("{e:#}"), rate_limited: false },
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

/// Every 5 minutes: this machine's usage to the Board's machine.
pub async fn run(state: Arc<State>) {
    let mut said = false;
    loop {
        let wait = match read(state.env()).await {
            None => EVERY,
            Some(usage) => {
                let op = Op::Capacity {
                    five_hour: usage.five_hour,
                    weekly: usage.weekly,
                    error: usage.error.clone(),
                    limited_until: 0,
                    projects: projects(),
                };
                let ask = Ask { by: Caller::You { project: String::new() }, op };
                let json = serde_json::to_string(&ask).unwrap_or_default();
                let reply =
                    crate::board::handle(state.endpoint(), state.paths(), state.connections(), crate::board::Source::Socket, &json).await;
                if !said {
                    info!("autopilot: this machine's Claude usage goes to the Board every 5 min");
                    said = true;
                }
                debug!("capacity: {reply:?}");
                if usage.rate_limited {
                    BACK_OFF
                } else {
                    EVERY
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(best(Some(&fresh), Some(&stale)).as_deref(), Some("fresh"));
        assert_eq!(best(Some(&stale), Some(&fresh)).as_deref(), Some("fresh"));
        assert_eq!(best(Some(&at("keychain", 5)), Some(&at("file", 5))).as_deref(), Some("keychain"));
        assert_eq!(best(None, Some(&stale)).as_deref(), Some("stale"));
        assert_eq!(best(Some("not json"), Some(&stale)).as_deref(), Some("stale"));
        assert_eq!(best(None, None), None);
    }
}
