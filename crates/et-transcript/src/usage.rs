//! What the agent writes with its replies about the model and its context:
//! for a turn, and for a running process (etd's `AgentProcess`), so that both
//! say the same. And what each reply spent in tokens (Board #451).
use serde::{Deserialize, Serialize};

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

/// What replies cost in tokens: one type with the archive's answer.
pub use et_proto::logbook::Tokens;

/// One reply's tokens. Every line of a reply has the same `id`, and so has a
/// fork's copy of it: count each id once, with the largest of each count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spent {
    pub id: String,
    /// Unix seconds; 0: the line says no time.
    pub at: u64,
    /// Empty: not said.
    pub model: String,
    pub tokens: Tokens,
}

#[derive(Deserialize)]
struct ClaudeSpent {
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request: Option<String>,
    uuid: Option<String>,
    message: ClaudeSpentMessage,
}

#[derive(Deserialize)]
struct ClaudeSpentMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeSpentTokens>,
}

#[derive(Deserialize)]
struct ClaudeSpentTokens {
    input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CodexSpent {
    timestamp: Option<String>,
    payload: CodexSpentPayload,
}

#[derive(Deserialize)]
struct CodexSpentPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    model: Option<String>,
    info: Option<CodexSpentInfo>,
}

#[derive(Deserialize)]
struct CodexSpentInfo {
    total_token_usage: Option<CodexSpentTokens>,
}

#[derive(Deserialize)]
struct CodexSpentTokens {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct GeminiSpent {
    id: Option<String>,
    timestamp: Option<String>,
    model: Option<String>,
    tokens: Option<GeminiSpentTokens>,
}

#[derive(Deserialize)]
struct GeminiSpentTokens {
    input: Option<u64>,
    cached: Option<u64>,
    output: Option<u64>,
    thoughts: Option<u64>,
}

#[derive(Deserialize)]
struct PiSpent {
    id: Option<String>,
    timestamp: Option<String>,
    message: PiSpentMessage,
}

#[derive(Deserialize)]
struct PiSpentMessage {
    role: Option<String>,
    model: Option<String>,
    usage: Option<PiSpentTokens>,
}

#[derive(Deserialize)]
struct PiSpentTokens {
    input: Option<u64>,
    output: Option<u64>,
    #[serde(rename = "cacheRead")]
    cache_read: Option<u64>,
    #[serde(rename = "cacheWrite")]
    cache_write: Option<u64>,
}

/// What one transcript's replies spent, read line by line in order (Board
/// #451). Its state goes on between reads of a growing file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spending {
    /// Codex's last `total_token_usage`: it counts up over the whole
    /// session, and sometimes starts again at 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<Tokens>,
    /// Codex says the model in `turn_context`, before its counts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    model: String,
}

impl Spending {
    /// Whether the agent writes its tokens: Grok Build and Antigravity CLI
    /// write none, so theirs are "not reported", never 0.
    pub fn reported(agent: Agent) -> bool {
        matches!(agent, Agent::Claude | Agent::Codex | Agent::Gemini | Agent::Pi)
    }

    /// The reply that `line` says tokens of, if any.
    pub fn line(&mut self, agent: Agent, line: &str) -> Option<Spent> {
        let at = |time: &Option<String>| time.as_deref().and_then(et_proto::time::parse_time).unwrap_or(0);
        let n = |n: Option<u64>| n.unwrap_or(0);
        match (agent, type_of(line).as_deref()?) {
            (Agent::Claude, "assistant") => {
                let line: ClaudeSpent = serde_json::from_str(line).ok()?;
                // Claude Code's own words have no model, and spent nothing.
                let model = line.message.model.filter(|m| m != "<synthetic>")?;
                let t = line.message.usage?;
                let input = n(t.input_tokens).saturating_add(n(t.cache_read_input_tokens)).saturating_add(n(t.cache_creation_input_tokens));
                let tokens = Tokens { input, cached: n(t.cache_read_input_tokens), output: n(t.output_tokens) };
                // One reply is written on several lines, each with the reply's id.
                let id = line.message.id.or(line.request).or(line.uuid)?;
                Some(Spent { id: format!("claude:{id}"), at: at(&line.timestamp), model, tokens })
            }
            (Agent::Codex, "turn_context") => {
                self.model = serde_json::from_str::<CodexSpent>(line).ok()?.payload.model.unwrap_or_default();
                None
            }
            (Agent::Codex, "event_msg") => {
                let line: CodexSpent = serde_json::from_str(line).ok()?;
                if line.payload.kind.as_deref() != Some("token_count") {
                    return None;
                }
                let t = line.payload.info?.total_token_usage?;
                let total = Tokens { input: n(t.input_tokens), cached: n(t.cached_input_tokens), output: n(t.output_tokens) };
                let before = self.total.replace(total).unwrap_or_default();
                // Smaller than before: it started again at 0.
                let again = total.input < before.input || total.output < before.output || total.cached < before.cached;
                let tokens = match again {
                    true => total,
                    false => Tokens {
                        input: total.input - before.input,
                        cached: total.cached - before.cached,
                        output: total.output - before.output,
                    },
                };
                // The same count again (Codex writes one at each rate limit): nothing new.
                if tokens.is_zero() {
                    return None;
                }
                // A fork's copy of these lines has the same time and totals.
                let time = line.timestamp.clone().unwrap_or_default();
                let id = format!("codex:{time}:{}:{}:{}", total.input, total.cached, total.output);
                Some(Spent { id, at: at(&line.timestamp), model: self.model.clone(), tokens })
            }
            (Agent::Gemini, "gemini") => {
                let line: GeminiSpent = serde_json::from_str(line).ok()?;
                let t = line.tokens?;
                let tokens = Tokens { input: n(t.input), cached: n(t.cached), output: n(t.output).saturating_add(n(t.thoughts)) };
                Some(Spent { id: format!("gemini:{}", line.id?), at: at(&line.timestamp), model: line.model.unwrap_or_default(), tokens })
            }
            (Agent::Pi, "message") => {
                let line: PiSpent = serde_json::from_str(line).ok()?;
                if line.message.role.as_deref() != Some("assistant") {
                    return None;
                }
                let t = line.message.usage?;
                let input = n(t.input).saturating_add(n(t.cache_read)).saturating_add(n(t.cache_write));
                let tokens = Tokens { input, cached: n(t.cache_read), output: n(t.output) };
                let model = line.message.model.unwrap_or_default();
                Some(Spent { id: format!("pi:{}", line.id?), at: at(&line.timestamp), model, tokens })
            }
            _ => None,
        }
    }

    /// Each reply of `agent`'s lines once, in the order of their first line,
    /// with the largest of each count of its lines.
    pub fn all(agent: Agent, jsonl: &str) -> Vec<Spent> {
        let mut spending = Spending::default();
        let mut all: Vec<Spent> = vec![];
        for spent in jsonl.lines().filter_map(|line| spending.line(agent, line)) {
            match all.iter_mut().find(|s| s.id == spent.id) {
                Some(seen) => seen.tokens = seen.tokens.max(spent.tokens),
                None => all.push(spent),
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude(id: &str, uuid: &str, output: u64, sidechain: bool) -> String {
        format!(
            r#"{{"type":"assistant","uuid":"{uuid}","isSidechain":{sidechain},"timestamp":"2026-12-30T10:00:00Z","requestId":"req-{id}","message":{{"id":"{id}","model":"claude-opus-4-5","role":"assistant","content":[{{"type":"text","text":"x"}}],"usage":{{"input_tokens":10,"cache_creation_input_tokens":200,"cache_read_input_tokens":5000,"output_tokens":{output}}}}}}}"#
        )
    }

    fn codex_count(time: &str, input: u64, cached: u64, output: u64) -> String {
        format!(
            r#"{{"timestamp":"{time}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":0,"total_tokens":{}}},"last_token_usage":{{"input_tokens":1}}}}}}}}"#,
            input + output
        )
    }

    const CODEX_MODEL: &str =
        r#"{"timestamp":"2026-12-30T10:00:00Z","type":"turn_context","payload":{"model":"gpt-5.2-codex","cwd":"/w"}}"#;

    fn sum(spent: &[Spent]) -> Tokens {
        let mut sum = Tokens::default();
        spent.iter().for_each(|s| sum.add(s.tokens));
        sum
    }

    /// Claude Code writes one reply on several lines, one for each part,
    /// with the reply's id and its usage on each: once, with the last count.
    #[test]
    fn a_reply_on_several_lines_counts_once() {
        let lines = [
            claude("msg_1", "u1", 3, false),
            claude("msg_1", "u2", 3, false),
            claude("msg_1", "u3", 180, false),
            claude("msg_2", "u4", 40, false),
        ];
        let spent = Spending::all(Agent::Claude, &lines.join("\n"));
        assert_eq!(spent.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["claude:msg_1", "claude:msg_2"]);
        assert_eq!(spent[0].tokens, Tokens { input: 5210, cached: 5000, output: 180 });
        assert_eq!((spent[0].model.as_str(), spent[0].at), ("claude-opus-4-5", 1_798_624_800));
        assert_eq!(sum(&spent), Tokens { input: 10_420, cached: 10_000, output: 220 });
    }

    /// A subagent in the same file has replies of its own; Claude Code's own
    /// words (`<synthetic>`) spent nothing.
    #[test]
    fn a_subagents_replies_count_and_claude_codes_own_words_do_not() {
        let synthetic = claude("msg_s", "u9", 0, false).replace("claude-opus-4-5", "<synthetic>");
        let lines = [claude("msg_1", "u1", 10, false), claude("msg_2", "u2", 10, true), synthetic];
        assert_eq!(Spending::all(Agent::Claude, &lines.join("\n")).len(), 2);
    }

    /// Codex counts up over the whole session, says the same count again,
    /// and sometimes starts again at 0.
    #[test]
    fn codex_counts_what_its_total_grew_by_and_starts_again_at_0() {
        let lines = [
            CODEX_MODEL.to_string(),
            codex_count("2026-12-30T10:00:01Z", 1000, 800, 50),
            codex_count("2026-12-30T10:00:02Z", 1000, 800, 50),
            codex_count("2026-12-30T10:00:05Z", 2500, 2000, 90),
            codex_count("2026-12-30T10:00:09Z", 300, 0, 20),
            codex_count("2026-12-30T10:00:12Z", 700, 200, 30),
        ];
        let spent = Spending::all(Agent::Codex, &lines.join("\n"));
        let tokens: Vec<Tokens> = spent.iter().map(|s| s.tokens).collect();
        assert_eq!(
            tokens,
            [
                Tokens { input: 1000, cached: 800, output: 50 },
                Tokens { input: 1500, cached: 1200, output: 40 },
                Tokens { input: 300, cached: 0, output: 20 },
                Tokens { input: 400, cached: 200, output: 10 },
            ]
        );
        assert!(spent.iter().all(|s| s.model == "gpt-5.2-codex"));
        // The state goes on between two reads of the file.
        let mut first = Spending::default();
        lines[..3].iter().for_each(|l| drop(first.line(Agent::Codex, l)));
        let mut next: Spending = serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
        assert_eq!(next.line(Agent::Codex, &lines[3]).map(|s| s.tokens), Some(tokens[1]));
    }

    /// A fork copies its parent's lines: the same ids, so the archive counts
    /// them once; what the fork adds has ids of its own.
    #[test]
    fn a_forks_copy_has_its_parents_ids() {
        let parent = [CODEX_MODEL.to_string(), codex_count("2026-12-30T10:00:01Z", 1000, 800, 50)];
        let fork = [parent[0].clone(), parent[1].clone(), codex_count("2026-12-30T11:00:00Z", 1600, 1000, 70)];
        let (parent, fork) = (Spending::all(Agent::Codex, &parent.join("\n")), Spending::all(Agent::Codex, &fork.join("\n")));
        assert_eq!(fork[0].id, parent[0].id);
        assert_eq!(fork[1].tokens, Tokens { input: 600, cached: 200, output: 20 }, "from the copied total");
        let claude_parent = Spending::all(Agent::Claude, &claude("msg_1", "u1", 10, false));
        let claude_fork = Spending::all(Agent::Claude, &[claude("msg_1", "f1", 10, false), claude("msg_9", "f2", 5, false)].join("\n"));
        assert_eq!(claude_fork[0].id, claude_parent[0].id);
    }

    #[test]
    fn gemini_and_pi_say_theirs_and_grok_and_antigravity_none() {
        let gemini = r#"{"type":"gemini","id":"g1","timestamp":"2026-12-30T10:00:00Z","model":"gemini-2.5-pro","tokens":{"input":900,"output":30,"cached":600,"thoughts":12,"tool":0,"total":942}}"#;
        let again = gemini.replace(r#""output":30"#, r#""output":45"#);
        let spent = Spending::all(Agent::Gemini, &[gemini, again.as_str()].join("\n"));
        assert_eq!((spent.len(), spent[0].tokens), (1, Tokens { input: 900, cached: 600, output: 57 }));
        let pi = r#"{"type":"message","id":"p1","timestamp":"2026-12-30T10:00:00Z","message":{"role":"assistant","model":"claude-sonnet-4-5","usage":{"input":1200,"output":40,"cacheRead":3000,"cacheWrite":500}}}"#;
        assert_eq!(Spending::all(Agent::Pi, pi)[0].tokens, Tokens { input: 4700, cached: 3000, output: 40 });
        assert!(!Spending::reported(Agent::Grok) && !Spending::reported(Agent::Antigravity) && Spending::reported(Agent::Pi));
    }
}
