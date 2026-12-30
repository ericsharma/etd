//! The Logbook (et-ios docs/PLAN-logbook.md): each machine's etd sends the
//! transcripts of the AI agents (Claude Code, Codex and others) that run in
//! its manymux sessions to the archive machines of the network.
//!
//! A transcript is append-only JSONL. The source sends it in order, in whole
//! lines, with the offset in its own file where the bytes start. The archive
//! keeps the source offset it has reached for each transcript and answers it
//! (`LogAck`), so a source that restarts or reconnects goes on from there.
use serde::{Deserialize, Serialize};

/// What a source knows about one transcript, sent with each `LogAppend`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogMeta {
    /// The agent that writes the transcript: the id of its profile
    /// (agents.rs), `claude`.
    pub agent: String,
    /// The manymux session it runs in, on the source machine.
    pub mm_session: String,
    pub cwd: String,
    /// The git remote URL of `cwd`, else its repository root.
    pub repo: Option<String>,
    pub branch: Option<String>,
    /// `busy`, `idle` (as the agent says), or `gone` (its process ended, or
    /// it went on in another transcript).
    pub status: String,
    /// The transcript before this one in the same manymux session (after
    /// `/clear` or a resume).
    pub previous: Option<String>,
}

/// The question an agent's last reply ends with, while it waits for an
/// answer (etd logbook/ask.rs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ask {
    /// The id of that message in the transcript (Claude's `uuid`).
    pub id: String,
    /// At most 300 characters.
    pub text: String,
    /// "Yes" answers it.
    pub yes: bool,
}

/// One transcript on an archive (`LogSessions`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogEntry {
    /// The network's name for the source machine.
    pub machine: String,
    pub session_id: String,
    pub meta: LogMeta,
    /// The size of the archive's copy: offsets for `LogRead` are in it.
    pub bytes: u64,
    /// Unix seconds: when the archive first and last heard of it.
    pub first: u64,
    pub last: u64,
    /// Its manymux session is not recorded ("do not record").
    pub paused: bool,
    /// The agent's own title for it (Claude's last `ai-title` line, Gemini
    /// CLI's summary).
    pub title: Option<String>,
}

/// Which list `LogPage` answers a page of.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum LogListKind {
    /// As `LogSessions`.
    Sessions,
    /// As `LogOverview`.
    Overview,
    /// As `LogSignals`.
    Signals,
}

/// One page of a list, in the order of the transcripts' `machine/session id`:
/// a transcript that changes meanwhile keeps its place, so none is left out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LogPage {
    Sessions(Vec<LogEntry>),
    /// `{"sessions":[…]}`, as `Overview`.
    Overview {
        json: String,
    },
    /// `{"signals":[…]}`, as `Signals`; each transcript's oldest first.
    Signals {
        json: String,
    },
}

/// What `LogSend` sends.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LogSelection {
    /// Exchanges of one transcript, by the id of each prompt.
    Turns { machine: String, session_id: String, turn_ids: Vec<String> },
    /// One project of a report (L3).
    ReportSection { report_id: String, project_id: String },
    /// One finding of a meta agent run, with its proposals
    /// (PLAN-logbook-v2 A4).
    Finding { run_id: String, finding_id: String },
    /// One proposal of a finding, without its others (after 0.0.52). Not a
    /// field of `Finding`: postcard is positional, so an older peer could
    /// then read no `Finding` at all.
    Proposal { run_id: String, finding_id: String, proposal_id: String },
}

/// The answer to `Report { refresh: false }` before the first report.
pub const NO_REPORT: &str = r#"{"id":null,"taken":0,"projects":[],"unassigned":[],"proposals":[]}"#;

/// A transcript id: an agent's session id. Also its file name on the
/// archive, so only letters, digits, `-` and `_`.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What replies cost in tokens (Board #451), as the agent's API counted them.
/// Tokens only: a subscription has no price for a token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    /// All that went in: new, written to the cache, and read from it.
    pub input: u64,
    /// The part of `input` read from the cache.
    pub cached: u64,
    pub output: u64,
}

impl Tokens {
    pub fn add(&mut self, other: Tokens) {
        self.input = self.input.saturating_add(other.input);
        self.cached = self.cached.saturating_add(other.cached);
        self.output = self.output.saturating_add(other.output);
    }

    /// The larger of each: two lines of one reply.
    pub fn max(self, other: Tokens) -> Tokens {
        Tokens { input: self.input.max(other.input), cached: self.cached.max(other.cached), output: self.output.max(other.output) }
    }

    pub fn is_zero(self) -> bool {
        self == Tokens::default()
    }
}

/// `LogUsage` (Board #451): the tokens of the archive's transcripts since a
/// time, by project, model, agent and machine. A transcript the archive does
/// not have is not in it: one on Do not record, one it pruned (`keep_days`),
/// and a subagent's file of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageReport {
    /// Unix seconds, the start of an hour; and when it was made.
    pub since: u64,
    pub now: u64,
    /// Only the transcripts of manymux sessions `task-<task>` (0: all).
    #[serde(skip_serializing_if = "is_zero")]
    pub task: u32,
    pub total: Tokens,
    /// Replies counted, each once.
    pub replies: u64,
    /// The largest first. A project is the repository's name, else the
    /// folder's; empty: none.
    pub projects: Vec<UsageRow>,
    pub models: Vec<UsageRow>,
    pub agents: Vec<UsageRow>,
    pub machines: Vec<UsageRow>,
    /// Transcripts of agents that write no tokens (Grok Build, Antigravity
    /// CLI): "not reported", never 0.
    pub unreported: Vec<UsageRow>,
    /// How many days the archive keeps (`etd logbook keep`); 0: all.
    #[serde(skip_serializing_if = "is_zero")]
    pub keep_days: u32,
}

/// One project, model, agent or machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageRow {
    pub name: String,
    pub tokens: Tokens,
    pub replies: u64,
    /// Transcripts with a reply in the time.
    pub transcripts: u64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A machine's name as the archive takes it: a folder there, and the part
/// before the `/` in `<machine>/<session>`. Wider than what `etd join` takes
/// (`network::unique_name`): the first machine of a network has its host name.
pub fn valid_machine_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.starts_with('.') && !name.contains(|c: char| c == '/' || c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_file_names() {
        assert!(valid_session_id("23eba963-d720-4ef2-be81-4c77fa6c9f7b"));
        for bad in ["", "../x", "a/b", "a b", ".", &"x".repeat(65)] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
    }
    #[test]
    fn machine_names_are_folder_names() {
        assert!(["trigkey", "Dads-M6.local", "a_b"].iter().all(|n| valid_machine_name(n)));
        for bad in ["", ".", "..", ".x", "a/b", "a\n", &"x".repeat(256)] {
            assert!(!valid_machine_name(bad), "{bad:?}");
        }
    }
}
