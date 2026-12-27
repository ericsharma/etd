//! What the agent writes with its replies about the model and its context:
//! for a turn, and for a running process (etd's `AgentProcess`), so that both
//! say the same.
use serde::Deserialize;

use crate::event::type_of;
use crate::Agent;

/// Grok Build and Antigravity CLI write none of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub model: Option<String>,
    /// Tokens that went into the reply: the cached part too.
    pub context: Option<u64>,
}

#[derive(Deserialize)]
struct Claude {
    #[serde(rename = "isSidechain")]
    sidechain: Option<bool>,
    message: ClaudeMessage,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    model: Option<String>,
    usage: Option<ClaudeTokens>,
}

#[derive(Deserialize)]
struct ClaudeTokens {
    input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Codex {
    payload: CodexPayload,
}

#[derive(Deserialize)]
struct CodexPayload {
    model: Option<String>,
    info: Option<CodexInfo>,
}

#[derive(Deserialize)]
struct CodexInfo {
    last_token_usage: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Gemini {
    model: Option<String>,
    tokens: Option<GeminiTokens>,
}

#[derive(Deserialize)]
struct GeminiTokens {
    input: Option<u64>,
}

#[derive(Deserialize)]
struct Pi {
    message: PiMessage,
}

#[derive(Deserialize)]
struct PiMessage {
    role: Option<String>,
    model: Option<String>,
    usage: Option<PiTokens>,
}

/// Tokens only: what a provider says a reply cost says nothing about a
/// subscription.
#[derive(Deserialize)]
struct PiTokens {
    input: Option<u64>,
    #[serde(rename = "cacheRead")]
    cache_read: Option<u64>,
    #[serde(rename = "cacheWrite")]
    cache_write: Option<u64>,
}

impl Usage {
    /// What one line says about it.
    pub(crate) fn of(agent: Agent, line: &str) -> Option<Self> {
        let (model, context) = match (agent, type_of(line).as_deref()?) {
            (Agent::Claude, "assistant") => {
                let line: Claude = serde_json::from_str(line).ok()?;
                // A subagent has its own. Claude Code's own words have no model.
                let model = line.message.model.filter(|model| line.sidechain != Some(true) && model != "<synthetic>")?;
                let tokens = |t: ClaudeTokens| {
                    let all = [t.input_tokens, t.cache_read_input_tokens, t.cache_creation_input_tokens];
                    all.into_iter().flatten().fold(0, u64::saturating_add)
                };
                (Some(model), line.message.usage.map(tokens))
            }
            (Agent::Codex, "turn_context") => (serde_json::from_str::<Codex>(line).ok()?.payload.model, None),
            (Agent::Codex, "event_msg") => (None, serde_json::from_str::<Codex>(line).ok()?.payload.info?.last_token_usage?.input_tokens),
            (Agent::Gemini, "gemini") => {
                let line: Gemini = serde_json::from_str(line).ok()?;
                (Some(line.model?), line.tokens.and_then(|tokens| tokens.input))
            }
            (Agent::Pi, "message") => {
                let line: Pi = serde_json::from_str(line).ok()?;
                if line.message.role.as_deref() != Some("assistant") {
                    return None;
                }
                let tokens = |t: PiTokens| [t.input, t.cache_read, t.cache_write].into_iter().flatten().fold(0, u64::saturating_add);
                (line.message.model, line.message.usage.map(tokens))
            }
            _ => return None,
        };
        (model.is_some() || context.is_some()).then_some(Self { model, context })
    }

    /// The last of it in `agent`'s lines.
    pub fn last(agent: &str, jsonl: &[u8]) -> Self {
        let mut last = Self::default();
        let Some(agent) = Agent::of(agent) else { return last };
        for line in jsonl.split(|&b| b == b'\n').rev() {
            let Some(said) = Self::of(agent, &String::from_utf8_lossy(line)) else { continue };
            last = Self { model: last.model.or(said.model), context: last.context.or(said.context) };
            // Codex says them in two lines.
            if agent != Agent::Codex || (last.model.is_some() && last.context.is_some()) {
                break;
            }
        }
        last
    }
}
