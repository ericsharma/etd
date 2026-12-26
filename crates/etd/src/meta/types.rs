//! What a run keeps (the `Meta` JSON), and what the model answers.
use serde::{Deserialize, Serialize};

use crate::agentcfg;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaRun {
    pub id: String,
    pub taken: u64,
    pub findings: Vec<Finding>,
    /// Files that differ between the machines that answered.
    pub drift: Vec<agentcfg::Drift>,
    /// Applied proposals, before and after (A5).
    #[serde(default)]
    pub followup: Vec<Followup>,
    /// Machines that did not answer `AgentConfig`, and proposals etd left
    /// out, with why.
    #[serde(default)]
    pub dropped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub id: String,
    pub title: String,
    /// A signal kind, or `other`.
    pub kind: String,
    pub why: String,
    /// Evidence items, and the transcripts they are in.
    pub count: u32,
    pub sessions: u32,
    pub evidence: Vec<Evidence>,
    pub proposals: Vec<Proposal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub key: String,
    pub turn: String,
    pub kind: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    /// `write` (the app writes each target with `config_write`), `agent`
    /// (the file is in git, or a link: send it to an agent), `note` (no
    /// file etd may change: text for the owner).
    pub route: String,
    /// The file's `id` (agentcfg), empty for a note.
    pub file: String,
    /// What is still to write, against the files as they were at the last
    /// read (`fresh`): empty when every machine has it.
    pub targets: Vec<Target>,
    /// What changes, as a diff (or the note's text).
    pub patch: String,
    pub why: String,
    pub expect: String,
    /// The change itself: `find` (empty: add at the end) → `replace`.
    #[serde(default)]
    pub find: String,
    #[serde(default)]
    pub replace: String,
    /// The machines whose file has the change (written, or an `applied`
    /// decision).
    #[serde(default)]
    pub applied: Vec<String>,
    /// For each machine in `applied` whose file is known: how to undo it,
    /// `ConfigWrite { path, base, content }`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undo: Vec<Undo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undo {
    pub machine: String,
    pub path: String,
    /// The file's sha256 now (with the change).
    pub base: String,
    /// The file without the change.
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub machine: String,
    pub path: String,
    /// The file's sha256 now (empty: a new file).
    pub base: String,
    /// The whole new file.
    pub content: String,
    /// The file before the change (empty: a new file), and the new file's
    /// sha256: Undo is `ConfigWrite { path, base: after, content: old }`.
    #[serde(default)]
    pub old: String,
    #[serde(default)]
    pub after: String,
    /// `write`, or `agent` when this machine's copy is in git or a link
    /// (other machines may still be `write`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub route: String,
}

/// An applied proposal: its finding's signal kinds on its machines, in
/// the same time before and after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Followup {
    /// The run of the finding: another run can use its name for another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    pub finding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    pub title: String,
    /// Unix seconds: when the first of `machines` got it (after an undo:
    /// got it again).
    pub applied: u64,
    /// Empty: all machines.
    pub machines: Vec<String>,
    pub kinds: Vec<String>,
    /// Seconds in each window: `[applied - span, applied)` and
    /// `[applied, applied + span)`; at most 30 days. A machine that got it
    /// later is counted from then.
    pub span: u64,
    pub before: u32,
    pub after: u32,
    /// An `undo` came after it, on one of the machines.
    pub undone: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct Answer {
    /// Must be there, also when it is empty.
    pub findings: Vec<AnswerFinding>,
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerFinding {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub evidence: Vec<AnswerEvidence>,
    #[serde(default)]
    pub proposals: Vec<AnswerProposal>,
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerEvidence {
    pub key: String,
    pub turn: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerProposal {
    /// `change` or `note`.
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub file: String,
    /// `["all"]` or machine names.
    #[serde(default)]
    pub machines: Vec<String>,
    /// Exact text in the file to replace; empty: add `replace` at the end.
    #[serde(default)]
    pub find: String,
    #[serde(default)]
    pub replace: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub expect: String,
}
