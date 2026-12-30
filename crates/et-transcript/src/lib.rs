//! What the transcripts of the AI agents say (docs/TRANSCRIPTS.md): the lines
//! of Claude Code, Codex, Gemini CLI, Grok Build, Antigravity CLI and Pi, as the
//! same `Event`s (event.rs), and the turns that those make (turns.rs). etd
//! reads its archive with it, and the app what it follows (et-link), so a
//! turn is the same to both.
//!
//! Only lines come in here: no files, no processes, no logins.
mod antigravity;
mod claude;
mod codex;
mod event;
#[cfg(test)]
mod formats;
mod gemini;
mod grok;
mod pi;
mod turns;
mod usage;

#[cfg(any(test, feature = "testing"))]
pub use event::testing;
pub use event::{events, from_the_end, str_at, telling, title, Event, Kind, Outcome, Part, Reading, Said};
pub use pi::{branch_events, Added, Tree};
pub use turns::{summary, Content, Turn, TurnPart, Turns, LEADING};
pub use usage::{Spending, Spent, Tokens, Usage};

/// An agent whose transcripts are read here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agent {
    Claude,
    Codex,
    Gemini,
    Grok,
    Antigravity,
    /// An optional sixth (etd 005): its file is a tree (pi.rs).
    Pi,
}

impl Agent {
    pub const ALL: [Self; 6] = [Self::Claude, Self::Codex, Self::Gemini, Self::Grok, Self::Antigravity, Self::Pi];

    /// By the id of its profile (`LogMeta::agent`). Empty is Claude Code: an
    /// archive from before there was another one can have none. None: an agent
    /// that is not read here; its lines are not taken for Claude Code's.
    pub fn of(id: &str) -> Option<Self> {
        match id {
            "" => Some(Self::Claude),
            _ => Self::ALL.into_iter().find(|agent| agent.id() == id),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Antigravity => "antigravity",
            Self::Pi => "pi",
        }
    }
}

/// RFC 3339 to milliseconds since 1970.
pub fn time_ms(time: &str) -> Option<u64> {
    let fraction = time.split_once('.').map_or("", |(_, rest)| rest);
    let digits = fraction.chars().take_while(char::is_ascii_digit).chain("000".chars()).take(3);
    let ms = digits.fold(0, |ms, digit| ms * 10 + u64::from(digit as u32 - '0' as u32));
    et_proto::time::parse_time(time)?.checked_mul(1000)?.checked_add(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_agent_is_read() {
        let profiles = et_proto::agents::builtin();
        assert_eq!(profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), Agent::ALL.map(Agent::id));
        assert_eq!(Agent::of("codex"), Some(Agent::Codex));
        assert_eq!(Agent::of(""), Some(Agent::Claude));
        let line = br#"{"type":"user","uuid":"u1","message":{"content":"hi"}}"#;
        let title = br#"{"type":"ai-title","aiTitle":"Fix the build"}"#;
        assert_eq!((events("", line).len(), title_of("", title)), (1, Some("Fix the build".into())));
        for unknown in ["Pi", "pipeline", "copilot", "Claude", "claude "] {
            assert_eq!(Agent::of(unknown), None);
            assert!(events(unknown, line).is_empty(), "{unknown:?} is not Claude Code");
            assert_eq!(title_of(unknown, title), None);
        }
    }

    fn title_of(agent: &str, line: &[u8]) -> Option<String> {
        title(agent, line)
    }

    #[test]
    fn times_to_the_millisecond() {
        assert_eq!(time_ms("2026-12-25T10:00:01.5Z"), Some(1_798_192_801_500));
        assert_eq!(time_ms("2026-12-25T10:00:01.123456+00:00"), Some(1_798_192_801_123));
        assert_eq!(time_ms("2026-12-25T10:00:01Z"), Some(1_798_192_801_000));
        assert_eq!(time_ms("soon"), None);
    }
}
