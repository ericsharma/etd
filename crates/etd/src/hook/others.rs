//! `etd hook codex|gemini|grok`: the hooks of the other agents report their
//! state to the Board, so that a permission prompt is needs-you there too
//! (et-ios docs/PLAN-multi-agent.md D5). They get no Board context.
//!
//! `etd agents setup <agent>` shows the hooks, `--write` adds them to the
//! agent's own file (never by itself: D6), `--undo` takes them out.
//!
//! As with Claude Code, no hook says that the owner answered: needs-you stays
//! until the turn ends or the next prompt. Antigravity CLI has no hook for a
//! permission prompt (checked: 1.4.10), so it has no alerts.
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::Deserialize;
use serde_json::Value;

use super::{about, asks, edit_hooks, install_hooks, patient, read_input, seen_with, Hook, LIMIT};
use crate::board;
use crate::config::{env_word, Paths};
use crate::ops::home;
use crate::tmux::Env;

/// An agent whose hooks etd knows.
struct Agent {
    id: &'static str,
    name: &'static str,
    /// The event of a permission prompt.
    asks: &'static str,
    hooks: &'static [Hook],
}

const CODEX: &str = "command -v etd >/dev/null 2>&1 && etd hook codex || true";
const GEMINI: &str = "command -v etd >/dev/null 2>&1 && etd hook gemini || true";
const GROK: &str = "command -v etd >/dev/null 2>&1 && etd hook grok || true";

const fn hook(event: &'static str, command: &'static str, timeout: u32) -> Hook {
    Hook { event, matcher: "", command, timeout }
}

const AGENTS: [Agent; 3] = [
    Agent {
        id: "codex",
        name: "Codex",
        asks: "PermissionRequest",
        // Seconds; Codex allows the last two 3 at most.
        hooks: &[
            hook("SessionStart", CODEX, 5),
            hook("UserPromptSubmit", CODEX, 5),
            hook("PermissionRequest", CODEX, 5),
            hook("Stop", CODEX, 5),
            hook("Interrupt", CODEX, 3),
            hook("SessionEnd", CODEX, 3),
        ],
    },
    Agent {
        id: "gemini",
        name: "Gemini CLI",
        asks: "Notification",
        // Milliseconds.
        hooks: &[
            hook("SessionStart", GEMINI, 5000),
            hook("BeforeAgent", GEMINI, 5000),
            hook("Notification", GEMINI, 5000),
            hook("AfterAgent", GEMINI, 5000),
            hook("SessionEnd", GEMINI, 5000),
        ],
    },
    Agent {
        id: "grok",
        name: "Grok Build",
        asks: "Notification",
        hooks: &[
            hook("SessionStart", GROK, 5),
            hook("UserPromptSubmit", GROK, 5),
            hook("Notification", GROK, 5),
            hook("Stop", GROK, 5),
            hook("StopFailure", GROK, 5),
            hook("StopCancelled", GROK, 5),
            hook("SessionEnd", GROK, 5),
        ],
    },
];

fn agent(id: &str) -> Option<&'static Agent> {
    AGENTS.iter().find(|a| a.id == id)
}

/// The fields of their hook input that matter here. Any can be null.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Event {
    session_id: Option<String>,
    cwd: Option<String>,
    hook_event_name: Option<String>,
    notification_type: Option<String>,
    message: Option<String>,
    /// `SessionStart`.
    source: Option<String>,
    /// `SessionEnd`, and Grok's `Stop`.
    reason: Option<String>,
    /// Grok: the event is a subagent's.
    #[serde(rename = "subagentType")]
    subagent: Option<String>,
    /// Codex's `PermissionRequest`.
    tool_name: Option<String>,
    tool_input: Value,
    /// Grok's `StopFailure`.
    last_assistant_message: Option<String>,
    error: Value,
}

/// What it asks, or why it failed.
fn words(event: &Event) -> String {
    match event.hook_event_name.as_deref() {
        Some("PermissionRequest") => about::call(event.tool_name.as_deref().unwrap_or_default(), &event.tool_input),
        Some("StopFailure") => {
            about::failure(event.last_assistant_message.as_deref().unwrap_or_default(), event.error.as_str().unwrap_or_default())
        }
        _ => String::new(),
    }
}

/// The state that `event` reports; None: it changes nothing.
fn state(event: &Event) -> Option<&'static str> {
    let text = |field: &Option<String>| field.clone().unwrap_or_default();
    let (name, reason) = (text(&event.hook_event_name), text(&event.reason));
    // A subagent's turn is not the session's, but its prompt is on the screen.
    if event.subagent.is_some() && name != "Notification" {
        return None;
    }
    match name.as_str() {
        // In the middle of a turn: its state stays.
        "SessionStart" if event.source.as_deref() == Some("compact") => None,
        "SessionStart" => Some("idle"),
        "UserPromptSubmit" | "BeforeAgent" => Some("working"),
        "PermissionRequest" => Some("needs-you"),
        "Notification" => asks(&text(&event.notification_type), &text(&event.message)).then_some("needs-you"),
        // Grok's second `Stop`, at the same time as its `SessionEnd`.
        "Stop" if matches!(reason.as_str(), "shutdown" | "channel_closed") => None,
        "StopFailure" => Some("failed"),
        "Stop" | "AfterAgent" | "Interrupt" | "StopCancelled" => Some("done"),
        // `/clear`: a new conversation begins in the same session.
        "SessionEnd" if reason == "clear" => None,
        "SessionEnd" => Some(et_proto::board::GONE),
        _ => None,
    }
}

/// `etd hook codex|gemini|grok`: never an error, and it prints nothing.
pub async fn report(paths: &Paths) {
    // Started by Claude Code's Bash tool, in Claude's own session: that
    // session's state is Claude's to say.
    if env_word("CLAUDECODE").is_some() {
        return;
    }
    let Some(event) = read_input::<Event>().await else { return };
    let Some(state) = state(&event) else { return };
    let about = words(&event);
    let session_id = event.session_id.unwrap_or_default();
    let by = board::caller_from(&session_id, Path::new(&event.cwd.unwrap_or_default()));
    let _ = tokio::time::timeout(patient(LIMIT), seen_with(paths, &by, state, &session_id, about)).await;
}

/// The file with the agent's hooks. Codex and Grok have one for hooks only.
fn file(agent: &Agent, env: &Env) -> anyhow::Result<PathBuf> {
    let dir = |variable: &str, folder: &str| match env.get(variable).filter(|d| !d.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => home(env).map(|home| home.join(folder)),
    };
    Ok(match agent.id {
        "codex" => dir("CODEX_HOME", ".codex")?.join("hooks.json"),
        "grok" => dir("GROK_HOME", ".grok")?.join("hooks/etd.json"),
        _ => home(env)?.join(".gemini/settings.json"),
    })
}

/// All the files that `setup` can change (for their backups).
pub(super) fn files(env: &Env) -> Vec<PathBuf> {
    AGENTS.iter().filter_map(|a| file(a, env).ok()).collect()
}

/// `file` has a hook on `event` that runs `command`.
fn has(file: &Path, event: &str, command: &str) -> bool {
    let settings: Value = std::fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let groups = settings["hooks"][event].as_array();
    groups.into_iter().flatten().flat_map(|group| group["hooks"].as_array()).flatten().any(|h| h["command"] == command)
}

/// Codex runs a hook only once the owner trusted it: it then has a
/// `trusted_hash` in `config.toml`, under `<file>:<event>:<group>:<hook>`.
fn trusted(hooks: &Path) -> bool {
    let config = std::fs::read_to_string(hooks.with_file_name("config.toml")).unwrap_or_default();
    config.contains(&format!("{}:permission_request:", hooks.display()))
}

/// Whether a permission prompt of the agent `id` reaches etd; if not, what
/// to do about it.
pub fn alerts(id: &str, env: &Env) -> (bool, Option<String>) {
    let no = |hint: String| (false, Some(hint));
    if id == "claude" {
        return (true, None);
    }
    let Some(agent) = agent(id) else {
        return no("No alerts: this agent has no hook for its permission prompts".into());
    };
    let Ok(file) = file(agent, env) else { return (false, None) };
    let own = has(&file, agent.asks, agent.hooks[0].command);
    // Grok runs Claude Code's hooks too, with the same input.
    let claudes = || home(env).is_ok_and(|home| has(&home.join(".claude/settings.json"), "Notification", super::COMMAND));
    match id {
        "codex" if own && !trusted(&file) => no("Start Codex and trust etd's hooks (/hooks shows them)".into()),
        "grok" if own || claudes() => (true, None),
        _ if own => (true, None),
        _ => no(format!("etd agents setup {id} --write")),
    }
}

/// `etd agents setup <agent> [--write|--undo]`.
pub fn setup(id: &str, how: Option<&str>, env: &Env) -> anyhow::Result<()> {
    let Some(agent) = agent(id) else {
        match id {
            "claude" => bail!("Claude Code: `etd hook install`"),
            "antigravity" => bail!("Antigravity CLI has no hook for its permission prompts, so etd has nothing to set up"),
            "pi" => return crate::logbook::pi::setup(how, env),
            _ => bail!("not an agent with hooks: {id} (codex, gemini, grok or pi)"),
        }
    };
    let file = file(agent, env)?;
    match how {
        None => {
            let hooks = edit_hooks(serde_json::json!({}), agent.hooks, true)?;
            println!("{}: these hooks tell etd when it works, waits for you, or is done.\n", agent.name);
            println!("{}\n", serde_json::to_string_pretty(&hooks)?);
            println!("File: {}\nAdd them (other hooks stay): etd agents setup {id} --write", file.display());
        }
        Some("--write") => {
            install_hooks(&file, agent.hooks, true).with_context(|| format!("{}'s hooks", agent.name))?;
            println!("New {} sessions report to etd.", agent.name);
            if id == "codex" && !trusted(&file) {
                println!("Codex runs them only when you trust them: start codex, it asks (/hooks shows them).");
            }
        }
        Some("--undo") => install_hooks(&file, agent.hooks, false)?,
        Some(other) => bail!("etd agents setup {id} [--write|--undo], not {other}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state_of(input: Value) -> Option<&'static str> {
        state(&serde_json::from_value(input).unwrap())
    }

    #[test]
    fn each_agents_events_say_its_state() {
        let event = |name: &str| json!({"hook_event_name": name, "session_id": "s", "cwd": "/w"});
        let with = |name: &str, key: &str, value: &str| {
            let mut event = event(name);
            event[key] = value.into();
            event
        };
        // Codex 0.171.0, as it sent them (its transcript can be null).
        let asks = json!({"session_id":"01a2","turn_id":"01a3","transcript_path":null,"cwd":"/w","hook_event_name":"PermissionRequest",
            "model":"m","permission_mode":"default","tool_name":"Bash","tool_input":{"command":"touch x","description":"make the file"}});
        assert_eq!(words(&serde_json::from_value(asks.clone()).unwrap()), "Bash: touch x");
        assert_eq!(state_of(asks), Some("needs-you"));
        assert_eq!(state_of(with("SessionStart", "source", "startup")), Some("idle"));
        assert_eq!(state_of(with("SessionStart", "source", "compact")), None);
        assert_eq!(state_of(event("Interrupt")), Some("done"));
        assert_eq!(state_of(with("SessionEnd", "reason", "other")), Some("gone"));
        // Gemini CLI.
        assert_eq!(state_of(event("BeforeAgent")), Some("working"));
        assert_eq!(state_of(with("Notification", "notification_type", "ToolPermission")), Some("needs-you"));
        assert_eq!(state_of(event("AfterAgent")), Some("done"));
        assert_eq!(state_of(with("SessionEnd", "reason", "clear")), None);
        // Grok Build.
        assert_eq!(state_of(with("Notification", "notification_type", "permission_prompt")), Some("needs-you"));
        assert_eq!(state_of(with("Notification", "notification_type", "idle_prompt")), None);
        assert_eq!(state_of(with("Stop", "reason", "end_turn")), Some("done"));
        assert_eq!(state_of(with("Stop", "reason", "shutdown")), None);
        assert_eq!(state_of(with("StopCancelled", "reason", "permission_rejected")), Some("done"));
        assert_eq!(state_of(with("StopCancelled", "subagentType", "explore")), None);
        assert_eq!(state_of(event("StopFailure")), Some("failed"));
        assert_eq!(words(&serde_json::from_value(with("StopFailure", "error", "overloaded")).unwrap()), "overloaded");
        assert_eq!(state_of(event("Later")), None);
    }

    #[test]
    fn setup_writes_the_hooks_and_alerts_know_them() {
        let tmp = tempfile::tempdir().unwrap();
        let env: Env = [("HOME".to_string(), tmp.path().display().to_string())].into();
        let write = |id: &str, how: &str| setup(id, Some(how), &env).unwrap();
        for id in ["codex", "gemini", "grok"] {
            assert_eq!(alerts(id, &env), (false, Some(format!("etd agents setup {id} --write"))));
            setup(id, None, &env).unwrap();
            assert!(!file(agent(id).unwrap(), &env).unwrap().exists(), "only shown");
        }
        let gemini = tmp.path().join(".gemini/settings.json");
        std::fs::create_dir_all(gemini.parent().unwrap()).unwrap();
        let mine = json!({"ui": {"theme": "x"}, "hooks": {"AfterAgent": [{"hooks": [{"type": "command", "command": "mine"}]}]}});
        std::fs::write(&gemini, mine.to_string()).unwrap();
        for id in ["codex", "gemini", "grok"] {
            write(id, "--write");
        }
        assert_eq!(alerts("gemini", &env), (true, None));
        assert_eq!(alerts("grok", &env), (true, None));

        // Codex skips a hook that the owner has not trusted.
        let (on, hint) = alerts("codex", &env);
        assert!(!on && hint.unwrap().contains("/hooks"));
        let hooks = tmp.path().join(".codex/hooks.json");
        let state = format!("[hooks.state.\"{}:permission_request:0:0\"]\ntrusted_hash = \"sha256:1\"\n", hooks.display());
        std::fs::write(hooks.with_file_name("config.toml"), state).unwrap();
        assert_eq!(alerts("codex", &env), (true, None));

        for id in ["codex", "gemini", "grok"] {
            write(id, "--undo");
        }
        let left: Value = serde_json::from_slice(&std::fs::read(&gemini).unwrap()).unwrap();
        assert_eq!(left, mine);
        assert!(!hooks.exists() && !tmp.path().join(".grok/hooks/etd.json").exists(), "nothing else was in them");

        // Grok runs the hooks of Claude Code.
        let claude = tmp.path().join(".claude/settings.json");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(&claude, super::super::edit(json!({}), true).unwrap().to_string()).unwrap();
        assert_eq!(alerts("grok", &env), (true, None));
        assert!(!alerts("antigravity", &env).0 && setup("antigravity", None, &env).is_err());
    }
}
