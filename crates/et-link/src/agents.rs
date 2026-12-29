//! The AI agents for the apps (et-ios docs/PLAN-multi-agent.md §4.1): the
//! built-in profiles, and what each machine has.
use et_proto::{Request, Response};

use crate::{unexpected, LinkError, RemoteHost};

/// What E.T. knows about one agent CLI: how to start it, find it, type to
/// it, and show it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct AgentProfile {
    /// "claude", "codex", "gemini", "grok", "antigravity": also the Logbook's agent.
    pub id: String,
    pub name: String,
    /// One letter, shown on the accent color.
    pub mark: String,
    /// A Catppuccin Mocha color name: "peach", "green", "blue", "mauve", "teal".
    pub accent: String,
    pub launch: Vec<String>,
    /// Program names that mean "this agent runs".
    pub processes: Vec<String>,
    pub version_args: Vec<String>,
    /// The key wheel set.
    pub keys: Vec<String>,
    /// "bracketed-paste" | "line-by-line"
    pub multiline: String,
    /// Dictated "at <file>" becomes this prefix + path ("@").
    pub mention: Option<String>,
    /// What starts the agent's reply on screen ("⏺").
    pub reply_marker: Option<String>,
    pub headless: Vec<String>,
}

/// One agent on one machine.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct AgentOnMachine {
    pub id: String,
    /// None: not installed. Empty: installed, version unknown.
    pub version: Option<String>,
    pub path: Option<String>,
    /// The Logbook reads its transcripts.
    pub transcript: bool,
    /// Where its live state comes from: "own", "hooks", "transcript", "none".
    pub state: String,
    /// "Needs you" reaches etd.
    pub alerts: bool,
    /// What to do for a missing part.
    pub setup_hint: Option<String>,
}

impl From<et_proto::agents::AgentProfile> for AgentProfile {
    fn from(p: et_proto::agents::AgentProfile) -> Self {
        AgentProfile {
            id: p.id,
            name: p.name,
            mark: p.mark,
            accent: p.accent,
            launch: p.launch,
            processes: p.processes,
            version_args: p.version_args,
            keys: p.keys,
            multiline: p.multiline,
            mention: p.mention,
            reply_marker: p.reply_marker,
            headless: p.headless,
        }
    }
}

impl From<et_proto::agents::AgentOnMachine> for AgentOnMachine {
    fn from(a: et_proto::agents::AgentOnMachine) -> Self {
        AgentOnMachine {
            id: a.id,
            version: a.version,
            path: a.path,
            transcript: a.transcript,
            state: a.state,
            alerts: a.alerts,
            setup_hint: a.setup_hint,
        }
    }
}

/// One usage limit of a login: "five_hour", "seven_day", "codex-5h",
/// "codex-weekly", "grok-weekly", "gemini-5h", "3p-weekly", …
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AgentLimit {
    pub name: String,
    /// Used, 0 to 100.
    pub percent: f64,
    /// Unix seconds: when it starts again.
    pub resets: Option<u64>,
}

/// An agent's login on one machine, and its limits.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AgentLogin {
    /// The profile id: "claude", "codex", "gemini", "grok", "antigravity".
    pub agent: String,
    /// The account's own id, where the agent has one (Claude's account UUID).
    pub account: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub org: Option<String>,
    /// "Max 20x", "Plus", "SuperGrok", "API key".
    pub plan: Option<String>,
    pub limits: Vec<AgentLimit>,
    /// Where `limits` come from: "api" (asked now, or within a minute),
    /// "transcript" (the last the agent wrote: Codex), "skipped" (not asked:
    /// keep the last), "none" (no usage report: `error` says why).
    pub usage: String,
    /// Unix seconds: when `limits` were true.
    pub as_of: Option<u64>,
    /// Not logged in, the login expired, the ask failed, no usage report.
    pub error: Option<String>,
    /// The usage API said "rate limited"; the machine asks again in 5 minutes.
    pub rate_limited: bool,
}

/// A running agent process.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct AgentProcess {
    pub agent: String,
    pub pid: u32,
    pub ppid: u32,
    /// Empty: not known yet.
    pub session_id: String,
    pub cwd: String,
    /// The manymux session it runs in; empty: none.
    pub mm_session: String,
    /// The model of its last reply.
    pub model: Option<String>,
    /// Tokens in its context at its last reply; 0: not known.
    pub context: u64,
    /// "busy", "waiting" (for the owner) or "idle"; empty: not known.
    pub state: String,
    pub version: Option<String>,
    /// Unix seconds: its last change.
    pub updated: Option<u64>,
    /// The entry that it is at, where its session file is a tree (Pi): give
    /// it to `LogReader::select` to show that branch. None while it writes a
    /// turn, or not known: select nothing, the reader follows its new lines.
    pub leaf: Option<String>,
    /// What its machine cannot do for it: "transcript" (no session file that
    /// is surely its own), "branch" (which branch it is on). Empty: all.
    pub missing: Vec<String>,
}

/// Every agent's login, limits and processes on one machine.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AgentStatus {
    pub logins: Vec<AgentLogin>,
    pub processes: Vec<AgentProcess>,
}

impl From<et_proto::agents::AgentStatus> for AgentStatus {
    fn from(s: et_proto::agents::AgentStatus) -> Self {
        let limit = |l: et_proto::agents::AgentLimit| AgentLimit { name: l.name, percent: l.percent, resets: l.resets };
        let logins = s.logins.into_iter().map(|l| AgentLogin {
            agent: l.agent,
            account: l.account,
            email: l.email,
            name: l.name,
            org: l.org,
            plan: l.plan,
            limits: l.limits.into_iter().map(limit).collect(),
            usage: l.usage,
            as_of: l.as_of,
            error: l.error,
            rate_limited: l.rate_limited,
        });
        let processes = s.processes.into_iter().map(|p| AgentProcess {
            agent: p.agent,
            pid: p.pid,
            ppid: p.ppid,
            session_id: p.session_id,
            cwd: p.cwd,
            mm_session: p.mm_session,
            model: p.model,
            context: p.context,
            state: p.state,
            version: p.version,
            updated: p.updated,
            leaf: p.leaf,
            missing: p.missing,
        });
        AgentStatus { logins: logins.collect(), processes: processes.collect() }
    }
}

/// The built-in profiles: Claude Code, Codex, Gemini CLI, Grok Build,
/// Antigravity CLI.
#[uniffi::export]
pub fn agent_profiles() -> Vec<AgentProfile> {
    et_proto::agents::builtin().into_iter().map(Into::into).collect()
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteHost {
    /// The agents this machine has, one per built-in profile.
    pub async fn agents(&self) -> Result<Vec<AgentOnMachine>, LinkError> {
        match self.call(Request::Agents).await? {
            Response::Agents { json } => {
                let info: et_proto::agents::AgentsInfo =
                    serde_json::from_str(&json).map_err(|e| LinkError::Protocol { message: format!("agents: {e}") })?;
                Ok(info.agents.into_iter().map(Into::into).collect())
            }
            other => Err(unexpected(other)),
        }
    }

    /// Each agent's login, limits and running processes on this machine
    /// (etd 0.0.49 and later). `skip_usage`: the agents (profile ids) whose
    /// usage API this machine must not ask now: another machine asks for
    /// that login, or the app waits out a rate limit.
    pub async fn agent_status(&self, skip_usage: Vec<String>) -> Result<AgentStatus, LinkError> {
        match self.call(Request::AgentStatus { skip_usage }).await? {
            Response::AgentStatus { json } => {
                let status: et_proto::agents::AgentStatus =
                    serde_json::from_str(&json).map_err(|e| LinkError::Protocol { message: format!("agent status: {e}") })?;
                Ok(status.into())
            }
            other => Err(unexpected(other)),
        }
    }
}
