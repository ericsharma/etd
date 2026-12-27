//! Stage 1: a short summary of each transcript, made again only for what
//! is new in it.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::logbook::jsonl::{self, Kind, Part, Reading, Said, GAP};
use crate::logbook::model::{Model, Quote};
use crate::logbook::run::Progress;
use crate::logbook::store::Entry;
use crate::{config, text};

/// Digests made at the same time.
const PARALLEL: usize = 4;
const DIGEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// A digest gets the start of the new exchanges (the goal is often there)
/// and their end, at most this many characters of each.
const HEAD: usize = 6_000;
const TAIL: usize = 40_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Digest {
    /// The archive's copy is digested up to here.
    pub offset: u64,
    pub text: String,
    pub at: u64,
}

/// One line for a tool call: its most telling input.
fn tool_line(name: &str, input: &Value) -> String {
    let what = jsonl::telling(input, &["description", "command", "file_path", "path", "pattern", "url", "query", "prompt"]);
    format!("- tool {name}: {}\n", text::cut(what, 120))
}

/// The name of the agent `id` in a prompt: "Claude", "Codex", "Grok"; of one
/// without a profile, its id.
pub(super) fn agent_name(id: &str) -> String {
    // An archive from before there was another one.
    let id = if id.is_empty() { "claude" } else { id };
    let profile = et_proto::agents::builtin().into_iter().find(|p| p.id == id);
    let name = profile.map_or_else(|| id.into(), |p| p.name);
    name.split(' ').next().unwrap_or_default().into()
}

/// The exchanges of a transcript as text for a digest: the owner's prompts,
/// the agent's text, each tool call as one line, no tool output.
#[derive(Debug, Default)]
pub(super) struct Rendered {
    pub text: String,
    /// Lines are missing here. Said before what comes next: alone it is
    /// nothing to make a digest of.
    pub gap: bool,
    reading: Reading,
}

impl Rendered {
    pub(super) fn read(&mut self, agent: &str, jsonl: &[u8]) {
        let name = agent_name(agent);
        let mut reading = std::mem::take(&mut self.reading);
        for event in reading.events(agent, jsonl).filter(|e| !e.aside()) {
            match event.kind {
                Kind::Gap => self.gap = true,
                Kind::User => {
                    let text = event.text();
                    match event.said {
                        _ if text.is_empty() => {}
                        Said::Prompt => self.add(&format!("\n## Owner\n{text}\n\n")),
                        Said::Note => self.add(&format!("\n## A background task's note\n{text}\n\n")),
                        Said::Interrupt => self.add(&format!("(The owner stopped {name} here.)\n")),
                        Said::Command | Said::Caveat => {}
                    }
                }
                Kind::Assistant => {
                    for part in &event.parts {
                        match part {
                            Part::Text(text) => self.add(&format!("{name}: {text}\n")),
                            Part::Call { name, input, .. } => self.add(&tool_line(name, input)),
                            Part::Result { .. } => {}
                        }
                    }
                }
                Kind::Compacted | Kind::End => {}
            }
        }
        self.reading = reading;
    }

    fn add(&mut self, text: &str) {
        if std::mem::take(&mut self.gap) {
            self.text.push_str(&format!("\n{GAP}\n"));
        }
        self.text.push_str(text);
    }
}

pub(super) fn facts(e: &Entry) -> String {
    let m = &e.meta;
    let mut out = format!("machine {}", e.machine);
    if !m.mm_session.is_empty() {
        let _ = write!(out, ", manymux session {}", m.mm_session);
    }
    let _ = write!(out, ", folder {}", m.cwd);
    if let Some(repo) = &m.repo {
        let _ = write!(out, ", repo {repo}");
    }
    if let Some(branch) = &m.branch {
        let _ = write!(out, ", branch {branch}");
    }
    if let Some(title) = &e.title {
        let _ = write!(out, ", {}'s title \"{title}\"", agent_name(&m.agent));
    }
    out
}

pub(super) fn digest_prompt(quote: &Quote, e: &Entry, previous: Option<&str>, exchanges: &str) -> String {
    format!(
        "You keep a short summary of one session of an AI coding agent ({agent}), for a progress report on all the owner's sessions.\n\
         {}\n\n\
         The session:\n{}\n\n\
         Previous summary:\n{}\n\n\
         New part of the transcript (the owner's prompts, {agent}'s replies, tool calls as one line each):\n{}\n\n\
         Write the new summary: at most 150 words, these 4 lines and nothing else.\n\
         Goal: what the owner wants from this session.\n\
         Done: what is finished.\n\
         Open: what is in progress or next.\n\
         Blocked: what stops progress, or \"nothing\".",
        quote.rule(),
        quote.block("session", &facts(e)),
        previous.map_or("(none: this is the start of the session)".into(), |text| quote.block("summary", text)),
        quote.block("transcript", &text::ends(&quote.clean(exchanges), HEAD, TAIL)),
        agent = agent_name(&e.meta.agent),
    )
}

/// The exchanges in `agent`'s transcript `path` from `from` to `to` (whole
/// lines), and how far that is.
pub(super) fn exchanges(agent: &str, path: &Path, from: u64, to: u64) -> std::io::Result<(u64, String)> {
    let mut out = Rendered::default();
    let to = jsonl::read_on(path, from, to, |_, lines| out.read(agent, lines))?;
    Ok((to, out.text))
}

/// What a new digest starts from: the last one that still holds, how far the
/// transcript goes now, and the exchanges between.
async fn new_exchanges(agent: String, file: PathBuf, bytes: u64, old: Option<Digest>) -> anyhow::Result<(Option<Digest>, u64, String)> {
    let shown = file.display().to_string();
    tokio::task::spawn_blocking(move || {
        let to = std::fs::metadata(&file)?.len().min(bytes);
        // Shorter than what the digest is about: the archive's copy was made
        // again, so from its start.
        let old = old.filter(|d| d.offset <= to);
        let (to, text) = exchanges(&agent, &file, old.as_ref().map_or(0, |d| d.offset), to)?;
        std::io::Result::Ok((old, to, text))
    })
    .await?
    .with_context(|| format!("read {shown}"))
}

/// Stage 1: the digests of the transcripts in `entries` (with their files),
/// new ones only where a transcript changed.
pub(super) async fn digests(
    model: &Model,
    entries: &[(Entry, PathBuf)],
    progress: Progress<'_>,
) -> anyhow::Result<BTreeMap<String, Digest>> {
    let path = model.dir.join("digests.json");
    let mut all: BTreeMap<String, Digest> = config::read_json(&path)
        .unwrap_or_else(|e| {
            warn!("logbook: {e:#}; making all digests again");
            None
        })
        .unwrap_or_default();
    let todo: Vec<(Entry, PathBuf, Option<Digest>)> = entries
        .iter()
        .filter_map(|(e, file)| {
            let old = all.get(&e.key()).cloned();
            // Also a smaller one: the archive's copy was made again.
            (old.as_ref().map_or(0, |d| d.offset) != e.bytes).then(|| (e.clone(), file.clone(), old))
        })
        .collect();
    let total = todo.len() as u32;
    progress("Digests", 0, total);
    let limit = Arc::new(tokio::sync::Semaphore::new(PARALLEL));
    let mut runs = tokio::task::JoinSet::new();
    for (e, file, old) in todo {
        let (model, limit) = (model.clone(), limit.clone());
        runs.spawn(async move {
            let _turn = limit.acquire_owned().await;
            let (asked, made) = match new_exchanges(e.meta.agent.clone(), file, e.bytes, old).await {
                Err(e) => (false, Err(e)),
                // Nothing to say (tool output, titles): only the offset moves.
                Ok((old, to, text)) if text.trim().is_empty() => {
                    let (text, at) = old.map_or((String::new(), 0), |d| (d.text, d.at));
                    (false, Ok(Digest { offset: to, text, at }))
                }
                Ok((old, to, text)) => {
                    let previous = old.as_ref().map(|d| d.text.as_str());
                    let answer = match model.quote() {
                        Ok(quote) => model.ask(&digest_prompt(&quote, &e, previous, &text), DIGEST_TIMEOUT).await,
                        Err(e) => Err(e),
                    };
                    (true, answer.map(|text| Digest { offset: to, text, at: config::now_secs() }))
                }
            };
            (e.key(), asked, made)
        });
    }
    let (mut done, mut asks, mut failed, mut first_error) = (0, 0, 0, None);
    while let Some(joined) = runs.join_next().await {
        let (key, asked, made) = joined?;
        done += 1;
        asks += u32::from(asked);
        failed += u32::from(asked && made.is_err());
        match made {
            Ok(digest) => {
                all.insert(key, digest);
                // Saved at once: a report that fails later keeps the work.
                config::write_json(&path, &all)?;
            }
            Err(e) => {
                warn!("logbook: digest of {key}: {e:#}");
                first_error.get_or_insert(e);
            }
        }
        progress("Digests", done, total);
    }
    match first_error {
        // The model answered not once: a report from the old digests would
        // look new.
        Some(e) if asks > 0 && failed == asks => Err(e.context(format!("none of the {asks} new digests could be made"))),
        Some(e) if all.is_empty() => Err(e),
        _ => Ok(all),
    }
}
