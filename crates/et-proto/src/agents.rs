//! The terminal AI agents E.T. knows (et-ios docs/PLAN-multi-agent.md §4.1):
//! the built-in profiles, and what a machine answers to `Agents`.
//!
//! The answer goes as JSON (`Response::Agents { json }`), as the Logbook
//! report does: a field added later does not break an older app or etd.
use serde::{Deserialize, Serialize};

/// What E.T. and etd know about one agent CLI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentProfile {
    /// `claude`, `codex`, `gemini`, `grok`, `antigravity`, `pi`: also
    /// `LogMeta::agent`.
    pub id: String,
    pub name: String,
    /// One letter, shown on the accent color (D8: no vendor logos).
    pub mark: String,
    /// A Catppuccin Mocha color name.
    pub accent: String,
    /// The command that starts it in a new session.
    pub launch: Vec<String>,
    /// Program names that mean "this agent runs" (the executable's file
    /// name, or for a script the file name of its first argument).
    pub processes: Vec<String>,
    pub version_args: Vec<String>,
    /// The key wheel set.
    pub keys: Vec<String>,
    /// How multi-line text goes in: `bracketed-paste` or `line-by-line`.
    pub multiline: String,
    /// The file mention prefix: dictated "at <file>" becomes `@path`.
    pub mention: Option<String>,
    /// What starts the agent's reply on screen (Speaker, when there is no
    /// transcript).
    pub reply_marker: Option<String>,
    /// The command for one prompt with no UI and no tools: the prompt on
    /// standard input, the answer on standard output, as JSON or (Pi) as
    /// text (the Logbook's reports; etd's logbook/model.rs). Empty: it writes
    /// none.
    pub headless: Vec<String>,
}

/// One agent on one machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentOnMachine {
    pub id: String,
    /// None: not installed.
    pub version: Option<String>,
    /// Where the launch command is.
    pub path: Option<String>,
    /// etd reads its transcripts (a Logbook reader exists).
    pub transcript: bool,
    /// Where its live state comes from: `own` (its state file), `hooks`,
    /// `transcript`, or `none`.
    pub state: String,
    /// "Needs you" reaches etd.
    pub alerts: bool,
    /// What to do for a missing part, if anything.
    pub setup_hint: Option<String>,
}

/// The answer to `Agents`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentsInfo {
    /// One per built-in profile, installed or not.
    pub agents: Vec<AgentOnMachine>,
    /// What this etd shows live, and which sessions it can now (`live`).
    /// None: an etd before 0.0.52.
    pub live: Option<crate::live::LiveInfo>,
}

/// One usage limit of a login: Claude's `five_hour`, `seven_day`,
/// `seven_day_opus`; Codex's `codex-5h`, `codex-weekly`; Grok's
/// `grok-weekly`; Antigravity's quota groups (`gemini-5h`, `3p-weekly`, …).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentLimit {
    pub name: String,
    /// Used, 0 to 100.
    pub percent: f64,
    /// Unix seconds: when it starts again.
    pub resets: Option<u64>,
}

/// An agent's login on one machine, and its limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentLogin {
    /// The profile id.
    pub agent: String,
    /// The account's own id, where the agent has one (Claude's account UUID,
    /// Codex's ChatGPT account).
    pub account: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub org: Option<String>,
    /// "Max 20x", "Plus", "SuperGrok", "API key".
    pub plan: Option<String>,
    pub limits: Vec<AgentLimit>,
    /// Where `limits` come from: `api` (the agent's usage API, asked by
    /// etd), `transcript` (the last that the agent wrote itself), `skipped`
    /// (not asked: `skip_usage`), `none` (no usage report: the agent has no
    /// usage API, `error` says so).
    pub usage: String,
    /// Unix seconds: when `limits` were true.
    pub as_of: Option<u64>,
    /// Why `limits` are empty: not logged in, the login expired, the ask
    /// failed, no usage report.
    pub error: Option<String>,
    /// The usage API said "rate limited": etd asks again in 5 minutes.
    pub rate_limited: bool,
}

/// A running agent process.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentProcess {
    /// The profile id.
    pub agent: String,
    pub pid: u32,
    pub ppid: u32,
    /// Empty: not known (no prompt yet, or no transcript of its own).
    pub session_id: String,
    pub cwd: String,
    /// The manymux session it runs in; empty: none (its session ended, or
    /// it runs outside manymux).
    pub mm_session: String,
    /// The model of its last reply.
    pub model: Option<String>,
    /// Tokens in its context at its last reply; 0: not known.
    pub context: u64,
    /// `busy`, `waiting` (for the owner: a permission prompt, or a question
    /// that its last reply ends with) or `idle`; empty: not known.
    pub state: String,
    pub version: Option<String>,
    /// Unix seconds: its last change (its transcript, or Claude's state).
    pub updated: Option<u64>,
    /// The entry that it is at in its session file, where the agent's file
    /// is a tree (Pi: its extension says it). A reader shows that branch.
    /// None while it writes a turn: it is at its file's last entry then.
    pub leaf: Option<String>,
    /// What etd cannot do for it, and why not: `transcript` (no session file
    /// that is surely its own), `branch` (which branch it is on). Empty: all.
    pub missing: Vec<String>,
}

/// The answer to `AgentStatus`: every agent's login, limits and processes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentStatus {
    /// One per agent that is logged in here or installed (then `error` says
    /// that it is not logged in).
    pub logins: Vec<AgentLogin>,
    pub processes: Vec<AgentProcess>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// Codex has no option for "no tools"; each kind is a feature of its own.
fn codex_headless() -> Vec<String> {
    let mut command = strings(&[
        "codex",
        "exec",
        "--json",
        "--sandbox",
        "read-only",
        "--skip-git-repo-check",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
    ]);
    let tools = [
        "shell_tool",
        "unified_exec",
        "apps",
        "plugins",
        "multi_agent",
        "view_image",
        "image_generation",
        "browser_use",
        "computer_use",
        "goals",
        "hooks",
    ];
    // `--disable` refuses a name that this version does not have.
    let off = tools.iter().map(|tool| format!("features.{tool}=false")).chain(["web_search=\"disabled\"".into()]);
    command.extend(off.flat_map(|setting| ["-c".into(), setting]));
    command.push("-".into());
    command
}

/// The built-in profiles (D1). Grok and Antigravity are checked (M0 part 2);
/// Codex and Gemini keys, mentions and headless commands are not yet.
pub fn builtin() -> Vec<AgentProfile> {
    let claude_keys = ["esc", "⇧tab", "1", "2", "3", "↑", "↓", "enter", "^C"];
    // Their permission menus have a fourth choice.
    let grok_keys = ["esc", "⇧tab", "1", "2", "3", "4", "↑", "↓", "enter", "^C"];
    let agy_keys = ["esc", "⇧tab", "1", "2", "3", "4", "↑", "↓", "tab", "enter", "^C"];
    vec![
        AgentProfile {
            id: "claude".into(),
            name: "Claude Code".into(),
            mark: "C".into(),
            accent: "peach".into(),
            launch: strings(&["claude"]),
            processes: strings(&["claude"]),
            version_args: strings(&["--version"]),
            keys: strings(&claude_keys),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: Some("⏺".into()),
            // Nor any of the user's settings: their hooks and CLAUDE.md are
            // for their sessions.
            headless: strings(&[
                "claude",
                "-p",
                "--tools",
                "",
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--output-format",
                "json",
            ]),
        },
        AgentProfile {
            id: "codex".into(),
            name: "Codex".into(),
            mark: "X".into(),
            accent: "green".into(),
            launch: strings(&["codex"]),
            processes: strings(&["codex"]),
            version_args: strings(&["--version"]),
            keys: strings(&claude_keys),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: None,
            headless: codex_headless(),
        },
        AgentProfile {
            id: "gemini".into(),
            name: "Gemini CLI".into(),
            mark: "G".into(),
            accent: "blue".into(),
            launch: strings(&["gemini"]),
            // A node script: its process is `node …/gemini`.
            processes: strings(&["gemini"]),
            version_args: strings(&["--version"]),
            keys: strings(&claude_keys),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: None,
            // Its tools go away by a setting (etd's logbook/model.rs).
            headless: strings(&[
                "gemini",
                "--output-format",
                "json",
                "--approval-mode",
                "default",
                "--extensions",
                "none",
                "--allowed-mcp-server-names",
                "none",
            ]),
        },
        AgentProfile {
            id: "grok".into(),
            name: "Grok Build".into(),
            mark: "K".into(),
            accent: "mauve".into(),
            launch: strings(&["grok"]),
            processes: strings(&["grok"]),
            version_args: strings(&["--version"]),
            keys: strings(&grok_keys),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: None,
            // A list of tools must name one, so the one it names is taken
            // away again, with the two for MCP servers. Without `--verbatim`
            // it cuts a long prompt at 100 kB.
            headless: strings(&[
                "grok",
                "--prompt-file",
                "/dev/stdin",
                "--verbatim",
                "--output-format",
                "json",
                "--tools",
                "read_file",
                "--disallowed-tools",
                "read_file,search_tool,use_tool",
                "--no-subagents",
                "--disable-web-search",
                "--max-turns",
                "1",
                "--no-auto-update",
            ]),
        },
        // The owner's addition to D1 (2026-10-29): Google's Antigravity CLI.
        AgentProfile {
            id: "antigravity".into(),
            name: "Antigravity CLI".into(),
            mark: "A".into(),
            accent: "teal".into(),
            launch: strings(&["agy"]),
            processes: strings(&["agy"]),
            version_args: strings(&["--version"]),
            // `tab` amends a command before it runs.
            keys: strings(&agy_keys),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: None,
            // Slow (about 1 min a prompt), and it always has its tools: not
            // for the watcher. `-p` takes the prompt.
            headless: strings(&["agy", "--output-format", "json", "-p"]),
        },
        // Optional (etd 005): Pi 1.12.0 (docs.earendil.com/pi/latest/cli).
        // `pi "<prompt>"` starts with a prompt; Enter sends, Shift+Enter
        // and pasted text add lines, Esc stops it, Shift+Tab changes the
        // thinking level.
        AgentProfile {
            id: "pi".into(),
            name: "Pi".into(),
            mark: "P".into(),
            accent: "lavender".into(),
            launch: strings(&["pi"]),
            // A node script: `node …/bin/pi`, or with its package's own
            // name for the script (`node …/@earendil-works/pi-coding-agent/
            // dist/cli.js`, etd's logbook/processes.rs).
            processes: strings(&["pi"]),
            version_args: strings(&["--version"]),
            keys: strings(&["esc", "⇧tab", "↑", "↓", "tab", "enter", "^C"]),
            multiline: "bracketed-paste".into(),
            mention: Some("@".into()),
            reply_marker: None,
            // Only where the owner chose it, with `--provider` and `--model`
            // (etd's logbook/pi_writer.rs). The two prompts stand in for the
            // user's SYSTEM.md and APPEND_SYSTEM.md, which no option leaves
            // out; `--offline` keeps it from installing packages at its
            // start. Text, not JSON: that repeats the prompt four times and
            // has a line for each word, and a failure ends with status 0.
            headless: strings(&[
                "pi",
                "--print",
                "--mode",
                "text",
                "--no-session",
                "--no-tools",
                "--no-extensions",
                "--no-mcp",
                "--no-skills",
                "--no-prompt-templates",
                "--no-themes",
                "--no-context-files",
                "--no-approve",
                "--offline",
                "--system-prompt",
                "Answer the prompt. You have no tools.",
                "--append-system-prompt",
                "",
            ]),
        },
    ]
}

/// The version in a `--version` line: the first word that starts with a
/// digit and has a dot ("2.1.4 (Claude Code)", "codex-cli 0.166.0",
/// "grok 0.2.11 (3247ce8f8)").
pub fn version_in(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .map(|w| w.trim_start_matches('v').trim_end_matches([',', ';', ')']))
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()) && w.contains('.'))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_ids_are_unique_and_complete() {
        let all = builtin();
        let ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["claude", "codex", "gemini", "grok", "antigravity", "pi"]);
        for p in &all {
            assert_eq!(p.mark.chars().count(), 1, "{}", p.id);
            assert!(!p.launch.is_empty() && !p.processes.is_empty() && !p.keys.is_empty(), "{}", p.id);
        }
    }

    #[test]
    fn versions_come_out_of_each_agents_line() {
        assert_eq!(version_in("2.1.4 (Claude Code)").as_deref(), Some("2.1.4"));
        assert_eq!(version_in("codex-cli 0.166.0").as_deref(), Some("0.166.0"));
        assert_eq!(version_in("0.66.0\n").as_deref(), Some("0.66.0"));
        assert_eq!(version_in("grok 0.2.11 (3247ce8f8)").as_deref(), Some("0.2.11"));
        assert_eq!(version_in("v1.2.3").as_deref(), Some("1.2.3"));
        // Pi 1.12.0 prints its version alone.
        assert_eq!(version_in("1.12.0\n").as_deref(), Some("1.12.0"));
        assert_eq!(version_in("no version here"), None);
    }

    #[test]
    fn a_status_decodes_with_fields_left_out_and_added() {
        let json = r#"{"logins":[{"agent":"codex","limits":[{"name":"codex-5h","percent":12.5}],"later":1}],"processes":[{"agent":"grok","pid":7}]}"#;
        let status: AgentStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.logins[0].limits[0], AgentLimit { name: "codex-5h".into(), percent: 12.5, resets: None });
        assert_eq!((status.logins[0].usage.as_str(), status.logins[0].rate_limited), ("", false));
        assert_eq!((status.processes[0].pid, status.processes[0].state.as_str()), (7, ""));
    }

    #[test]
    fn unknown_fields_and_missing_fields_decode() {
        let info: AgentsInfo = serde_json::from_str(r#"{"agents":[{"id":"codex","later":1}],"more":true}"#).unwrap();
        assert_eq!(info.agents[0].id, "codex");
        assert_eq!(info.agents[0].version, None);
    }
}
