//! Agent instruction files (et-ios docs/PLAN-logbook-v2.md D9, package A3):
//! `AgentConfig` reads this machine's allow-listed files (`CLAUDE.md` and
//! what it imports, memory, skills, each agent's global instruction file);
//! `ConfigWrite` replaces one, with a base hash check and a backup. Over the
//! local socket, `AgentConfig` asks every machine, and `etd meta drift`
//! compares them.
//!
//! Never on the list: settings, hooks, shell files, keys. A file inside a
//! git repository (the skills repo) is listed but not written: it changes
//! through an agent, which commits it (D8).
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context};
use et_proto::network::{Member, Network};
use et_proto::{private, read_frame, write_frame, Request, Response};
use iroh::{Endpoint, EndpointId};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, info};

use crate::config::{self, Paths};
use crate::local::Connections;
use crate::network;
use crate::retention;
use crate::secrets;
use crate::tmux::Env;

/// Content larger than this is not sent (`too_big`).
const MAX_CONTENT: u64 = 64 * 1024;
/// Largest `ConfigWrite`.
const MAX_WRITE: usize = 256 * 1024;
/// `@` imports followed from `CLAUDE.md`, as Claude Code does.
const IMPORT_DEPTH: usize = 5;
/// Folders looked into under `~/.claude/skills`.
const SKILL_DEPTH: usize = 4;
/// Other agents' global instruction files: (agent, path from home).
/// Codex reads the override in place of its `AGENTS.md`; Antigravity CLI
/// reads Gemini CLI's.
const OTHER_AGENTS: [(&str, &str); 4] =
    [("codex", ".codex/AGENTS.md"), ("codex", ".codex/AGENTS.override.md"), ("gemini", ".gemini/GEMINI.md"), ("grok", ".grok/AGENTS.md")];
/// The agents' folders in a home: the only hidden ones with instructions.
const AGENT_FOLDERS: [&str; 4] = [".claude", ".codex", ".gemini", ".grok"];

/// One allow-listed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    /// The same file on every machine: `path` with this machine's
    /// Claude project folder for the home directory as `<home>`.
    pub id: String,
    /// From the home directory: `~/.claude/CLAUDE.md`.
    pub path: String,
    /// `instructions`, `import`, `memory` or `skill`.
    pub kind: String,
    pub agent: String,
    pub sha256: String,
    pub size: u64,
    /// Unix seconds.
    pub mtime: u64,
    /// Inside a git repository: change it through an agent (D8).
    pub git: bool,
    /// A link (a file Home Manager makes): where it points. Listed, never
    /// written: change its source (nixos-config) through an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Absent when `too_big`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub too_big: bool,
}

/// `AgentConfig`'s JSON. `machine` is filled in by the asker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine: String,
    pub files: Vec<File>,
    /// Why this machine has no list (over the local socket only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn home(env: &Env) -> anyhow::Result<PathBuf> {
    env.get("HOME").map(PathBuf::from).or_else(dirs::home_dir).context("no home directory")
}

/// Claude Code's folder name for a working directory.
fn project_slug(dir: &Path) -> String {
    dir.display().to_string().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `~/x` for a path in `home`.
fn tilde(home: &Path, path: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// A folder above `path`, below `home`, has `.git`.
fn in_git(home: &Path, path: &Path) -> bool {
    path.ancestors().skip(1).take_while(|d| d.starts_with(home) && *d != home).any(|d| d.join(".git").exists())
}

/// Where `text` is code, in order: an `@` there is no import. Only where that
/// is sure. Claude Code has its own Markdown parser, so a fence that is not
/// closed, or that it could see closed sooner (```` ```~ ````), is text, and
/// so is what is code only with or only without front matter.
fn code(text: &str) -> [Vec<Range<usize>>; 2] {
    let closed = |block: &str| {
        let mut lines = block.trim_end().lines();
        let open = lines.next().unwrap_or_default().trim_start();
        let run = &open[..open.len() - open.trim_start_matches(open.chars().next().unwrap_or_default()).len()];
        let mut ends = lines.map(|l| l.trim().starts_with(run) && l.trim().chars().all(|c| c == '`' || c == '~'));
        ends.any(|end| end) && ends.next().is_none()
    };
    [Options::empty(), Options::ENABLE_YAML_STYLE_METADATA_BLOCKS].map(|more| {
        let events = Parser::new_ext(text, Options::ENABLE_TABLES | more).into_offset_iter();
        events
            .filter(|(event, at)| match event {
                Event::Code(_) => true,
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => closed(&text[at.clone()]),
                _ => false,
            })
            .map(|(_, at)| at)
            .collect()
    })
}

/// Each `@word` in `text` that is not in code (`code`), an address
/// (`eric@example.org`) or a URL (`https://example.org/@eric`): the character
/// before the `@`, and the word.
fn mentions(text: &str) -> Vec<(Option<char>, &str)> {
    let code = code(text);
    let in_code = |at: usize| code.iter().all(|c| c.get(c.partition_point(|r| r.end <= at)).is_some_and(|r| r.contains(&at)));
    text.match_indices('@')
        .filter(|(at, _)| !in_code(*at))
        .filter_map(|(at, _)| {
            let before = text[..at].chars().next_back();
            let word = text[at + 1..].split(char::is_whitespace).next().unwrap_or_default();
            let word = word.trim_end_matches(|c: char| ".,;:!?)]}>'\"`*_|".contains(c));
            let path = word.starts_with(|c: char| c.is_alphanumeric() || "._-~/\\".contains(c));
            (path && !before.is_some_and(|c| c.is_alphanumeric() || c == '/')).then_some((before, word))
        })
        .collect()
}

/// The path that `@word` in `file` names.
fn target(home: &Path, file: &Path, word: &str) -> PathBuf {
    match word.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => file.parent().unwrap_or(home).join(word),
    }
}

/// The `@path` imports in a `CLAUDE.md`, as files that exist in `home`.
fn imports(home: &Path, file: &Path, text: &str) -> Vec<PathBuf> {
    mentions(text)
        .into_iter()
        .filter(|(before, _)| before.is_none_or(char::is_whitespace))
        .map(|(_, word)| target(home, file, word))
        .filter(|p| listable(home, p) && p.is_file())
        .collect()
}

/// An `@` in `text`, the new content of `file`, that names what no agent
/// should read (a key, settings, anything outside home), also if it is not on
/// disk yet. In `CLAUDE.md` every `@word` must be an instruction file.
/// Elsewhere it can be a person or a package (`@eric`, `@types/node`), so a
/// bare word counts only if there is such a file.
fn bad_import(home: &Path, file: &Path, text: &str) -> Option<PathBuf> {
    bad_imports(home, file, text).into_iter().next()
}

fn bad_imports(home: &Path, file: &Path, text: &str) -> Vec<PathBuf> {
    let strict = file == home.join(".claude/CLAUDE.md");
    let counts = |word: &str| {
        let path = word.starts_with(['/', '~', '.']) || word.contains("..") || word.contains('\\');
        let full = target(home, file, word);
        strict || path || (full.symlink_metadata().is_ok() && !full.is_dir())
    };
    mentions(text)
        .into_iter()
        // `[@a.txt](b.md)`: the import can be the word or only its start.
        .flat_map(|(_, word)| [word, word.split(|c: char| "()[]<>'\"`*|".contains(c)).next().unwrap_or(word)])
        .filter(|word| counts(word))
        .map(|word| target(home, file, word))
        .filter(|path| !import_allowed(home, path))
        .collect()
}

/// The first `@` import that `new` has and `old` has not, of the file `path`
/// (`~/…`) on some machine, and that `write_file` refuses on each: by the text
/// alone, as the files of that machine are not here.
pub(crate) fn new_bad_import(path: &str, old: &str, new: &str) -> Option<String> {
    // No such folder: nothing on this machine's disk counts.
    let home = Path::new("/no-home");
    let file = home.join(path.strip_prefix("~/").unwrap_or(path));
    let before = bad_imports(home, &file, old);
    bad_imports(home, &file, new).into_iter().find(|bad| !before.contains(bad)).map(|bad| tilde(home, &bad))
}

/// Whether `write_file` may accept an `@` import of `path` (Board #154):
/// must be `instruction_shaped`, inside `home` with no `..`, and either a
/// plain path (existing or not) or a link into `/nix/store/` or an
/// `instruction_shaped` target in `home`.
fn import_allowed(home: &Path, path: &Path) -> bool {
    if !instruction_shaped(home, path) {
        return false;
    }
    if safe_in(home, path) {
        return true;
    }
    match listed_link(home, path) {
        Some(target) if target.starts_with("/nix/store/") => true,
        Some(target) => home.canonicalize().is_ok_and(|canon| instruction_shaped(&canon, &target)),
        None => false,
    }
}

/// An `@` import that may be listed (and so written): a Markdown file in
/// home, not in a hidden folder other than an agent's own, not settings,
/// not in a hooks folder. Anything else a `CLAUDE.md` names
/// (`@~/.claude/settings.json`, `@~/.ssh/id_ed25519`) stays off the list,
/// so `ConfigWrite` can never reach it through an import.
fn instruction_shaped(home: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(home) else { return false };
    let md = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("md"));
    let settings = path.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("settings"));
    let folders: Vec<String> =
        rel.parent().into_iter().flat_map(|p| p.components()).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let hidden = folders.iter().enumerate().any(|(i, f)| f.starts_with('.') && !(i == 0 && AGENT_FOLDERS.contains(&f.as_str())));
    let hooks = folders.iter().any(|f| f.eq_ignore_ascii_case("hooks"));
    md && !settings && !hidden && !hooks
}

/// `path` has no `..` and is a regular file or folder in `home`, not a
/// link.
fn safe_in(home: &Path, path: &Path) -> bool {
    if path.components().any(|c| matches!(c, Component::ParentDir)) || !path.starts_with(home) {
        return false;
    }
    let mut at = home.to_path_buf();
    for part in path.strip_prefix(home).map(|p| p.components().collect::<Vec<_>>()).unwrap_or_default() {
        at.push(part);
        match at.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => return false,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    true
}

/// Where `path` links to, if it is a link that may be listed (not
/// written): to the Nix store (a file Home Manager makes) or into `home`,
/// in a folder with no links.
fn listed_link(home: &Path, path: &Path) -> Option<PathBuf> {
    if !path.symlink_metadata().ok()?.file_type().is_symlink() || !safe_in(home, path.parent()?) {
        return None;
    }
    let target = path.canonicalize().ok()?;
    let home = home.canonicalize().ok()?;
    (target.starts_with("/nix/store/") || target.starts_with(&home)).then_some(target)
}

/// May be listed: a plain file in `home`, or a link `listed_link` takes.
fn listable(home: &Path, path: &Path) -> bool {
    safe_in(home, path) || listed_link(home, path).is_some()
}

/// Every allow-listed file that exists: (path, kind, agent).
fn allow_list(home: &Path) -> Vec<(PathBuf, &'static str, &'static str)> {
    let mut list = Vec::new();
    let claude = home.join(".claude");
    // CLAUDE.md and its imports.
    let main = claude.join("CLAUDE.md");
    if main.is_file() {
        list.push((main.clone(), "instructions", "claude"));
        let mut seen = BTreeSet::from([main.clone()]);
        let mut todo = vec![(main, 0)];
        while let Some((file, depth)) = todo.pop() {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            for import in imports(home, &file, &text) {
                if !instruction_shaped(home, &import) {
                    debug!("agent instructions: {} imports {}: not listed", file.display(), import.display());
                    continue;
                }
                if depth < IMPORT_DEPTH && seen.insert(import.clone()) {
                    list.push((import.clone(), "import", "claude"));
                    todo.push((import, depth + 1));
                }
            }
        }
    }
    // Memory of every project.
    for project in std::fs::read_dir(claude.join("projects")).into_iter().flatten().flatten() {
        let memory = project.path().join("memory");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&memory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "md") && p.is_file())
            .collect();
        files.sort();
        list.extend(files.into_iter().map(|p| (p, "memory", "claude")));
    }
    // Skills.
    let mut dirs = vec![(claude.join("skills"), 0)];
    let mut skills = Vec::new();
    while let Some((dir, depth)) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() && depth < SKILL_DEPTH => dirs.push((path, depth + 1)),
                Ok(t) if t.is_file() && name == "SKILL.md" => skills.push(path),
                _ => {}
            }
        }
    }
    skills.sort();
    list.extend(skills.into_iter().map(|p| (p, "skill", "claude")));
    for (agent, rel) in OTHER_AGENTS {
        let path = home.join(rel);
        if path.is_file() {
            list.push((path, "instructions", agent));
        }
    }
    list.retain(|(p, ..)| listable(home, p));
    list
}

/// This machine's allow-listed files.
pub fn snapshot(home: &Path) -> Snapshot {
    let own_project = format!("~/.claude/projects/{}/", project_slug(home));
    let files = allow_list(home)
        .into_iter()
        .filter_map(|(path, kind, agent)| {
            let meta = std::fs::metadata(&path).ok()?;
            let bytes = if meta.len() <= MAX_CONTENT { Some(std::fs::read(&path).ok()?) } else { None };
            let sha = match &bytes {
                Some(b) => sha256_hex(b),
                None => sha256_hex(&std::fs::read(&path).ok()?),
            };
            let shown = tilde(home, &path);
            let id = match shown.strip_prefix(&own_project) {
                Some(rest) => format!("~/.claude/projects/<home>/{rest}"),
                None => shown.clone(),
            };
            Some(File {
                id,
                path: shown,
                kind: kind.into(),
                agent: agent.into(),
                sha256: sha,
                size: meta.len(),
                mtime: meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()),
                git: in_git(home, &path),
                link: listed_link(home, &path).map(|t| t.display().to_string()),
                content: bytes.map(|b| String::from_utf8_lossy(&b).into_owned()),
                too_big: meta.len() > MAX_CONTENT,
            })
        })
        .collect();
    Snapshot { files, ..Default::default() }
}

/// `AgentConfig`: `AgentConfig { json }`.
pub async fn info(env: &Env) -> Response {
    let made = async {
        let home = home(env)?;
        let snapshot = tokio::task::spawn_blocking(move || snapshot(&home)).await?;
        anyhow::Ok(serde_json::to_string(&snapshot)?)
    };
    match made.await {
        Ok(json) => Response::AgentConfig { json },
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// Where `path` (`~/…` or absolute) is, if `ConfigWrite` may write it.
fn writable(home: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let full = match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    };
    if !safe_in(home, &full) {
        bail!("{path} is not a plain file in the home directory");
    }
    let listed = allow_list(home).into_iter().any(|(p, ..)| p == full);
    // A new file may be: a memory file of a project, or an agent's
    // instruction file that does not exist yet.
    let new_memory = full.extension().is_some_and(|x| x == "md")
        && full.parent().is_some_and(|m| m.file_name().is_some_and(|n| n == "memory"))
        && full.parent().and_then(Path::parent).and_then(Path::parent).map(Path::to_path_buf) == Some(home.join(".claude/projects"));
    let new_instructions = full == home.join(".claude/CLAUDE.md") || OTHER_AGENTS.iter().any(|(_, rel)| full == home.join(rel));
    if !listed && !((new_memory || new_instructions) && !full.exists()) {
        bail!("{path} is not an agent instruction file etd may change (PLAN-logbook-v2 D9)");
    }
    if in_git(home, &full) {
        bail!("{path} is in a git repository: change it through an agent, which commits it (PLAN-logbook-v2 D8)");
    }
    Ok(full)
}

/// The bytes and the mode of a plain file; None if there is none. A link is
/// an error, also one made since `writable` looked.
fn read_plain(path: &Path) -> std::io::Result<Option<(Vec<u8>, u32)>> {
    let open = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let mut file = match open {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a plain file"));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(Some((bytes, meta.permissions().mode() & 0o777)))
}

/// Replaces `path` with `content` if its sha256 is still `base` (empty: it
/// must not exist; empty `content`: remove it). The old file goes to
/// `backups/<time>/` first: returns that copy's path, or an empty string
/// for a new file.
fn write_file(home: &Path, backups: &Path, path: &str, base: &str, content: &str, now: u64) -> anyhow::Result<String> {
    if content.len() > MAX_WRITE {
        bail!("{} bytes is too large for an instruction file (at most {MAX_WRITE})", content.len());
    }
    if let Some(secret) = secrets::in_instructions(content) {
        bail!("the new content looks like it holds a secret ({secret}…): not written");
    }
    // One write at a time, by this process or another: the checks, the
    // backup and the rename of two writes must not interleave.
    private::make_dir(backups)?;
    std::fs::set_permissions(backups, std::fs::Permissions::from_mode(0o700))?;
    let _writing = config::FileLock::take(&backups.join("write"))?;
    let full = writable(home, path)?;
    // Claude Code would load it into every session.
    if let Some(bad) = bad_import(home, &full, content) {
        bail!("the new content imports {}, which is not an agent instruction file: not written", tilde(home, &bad));
    }
    let old = read_plain(&full).with_context(|| format!("read {path}"))?;
    match (&old, base) {
        (None, "") if content.is_empty() => bail!("{path} does not exist: nothing to remove"),
        (None, "") => {}
        (None, _) => bail!("{path} does not exist any more"),
        (Some(_), "") => bail!("{path} exists now: read it again"),
        (Some((old, _)), base) if sha256_hex(old) != base => bail!("{path} changed since it was read: read it again"),
        _ => {}
    }
    let mode = old.as_ref().map_or(0o644, |(_, mode)| *mode);
    let mut backup = String::new();
    if let Some((old, _)) = &old {
        let rel = full.strip_prefix(home)?;
        let mut dir = backups.join(now.to_string());
        let mut n = 1;
        while dir.join(rel).exists() {
            n += 1;
            dir = backups.join(format!("{now}-{n}"));
        }
        let copy = dir.join(rel);
        private::write(&copy, old)?;
        backup = copy.display().to_string();
    }
    // Empty content removes the file (the undo of a new file).
    if content.is_empty() {
        std::fs::remove_file(&full)?;
        return Ok(backup);
    }
    let parent = full.parent().context("no folder")?;
    std::fs::create_dir_all(parent)?;
    // A new file of its own (never through a link, never another write's).
    let tmp = parent.join(format!(".{}.{}-{now}.etd-tmp", full.file_name().context("no file name")?.to_string_lossy(), std::process::id()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        std::io::Write::write_all(&mut file, content.as_bytes())?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_data()?;
        std::fs::rename(&tmp, &full)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {path}"));
    }
    Ok(backup)
}

fn backups(paths: &Paths) -> PathBuf {
    paths.data.join("config-backups")
}

/// The newest backups stay, however old they are.
const BACKUPS: usize = 20;

/// Removes old backups: how many (retention.rs).
pub fn clean(paths: &Paths, now: u64) -> anyhow::Result<usize> {
    let dir = backups(paths);
    if !dir.is_dir() {
        return Ok(0);
    }
    let _writing = config::FileLock::take(&dir.join("write"))?;
    // `<time>`, or `<time>-<n>` for another one in the same second.
    let time = |name: &str| name.split('-').next().and_then(|time| time.parse::<u64>().ok());
    let all = retention::entries(&dir).filter(|(_, path)| path.is_dir()).filter_map(|(name, path)| Some((time(&name)?, path)));
    let mut removed = 0;
    for path in retention::old_backups(all.collect(), BACKUPS, now) {
        removed += usize::from(retention::remove(&path)?);
    }
    Ok(removed)
}

/// `ConfigWrite`: `ConfigWritten { backup }`.
pub async fn write(env: &Env, paths: &Paths, path: &str, base: &str, content: &str) -> Response {
    let (backups, now) = (backups(paths), config::now_secs());
    let (file, base, content) = (path.to_string(), base.to_string(), content.to_string());
    let written = async {
        let home = home(env)?;
        tokio::task::spawn_blocking(move || write_file(&home, &backups, &file, &base, &content, now)).await?
    };
    match written.await {
        Ok(backup) => {
            info!("agent instructions: {path} written (backup: {})", if backup.is_empty() { "none, a new file" } else { &backup });
            Response::ConfigWritten { backup }
        }
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// This machine and the others on its side (`same_side_machines`), in the
/// network's order: their instruction files belong together. A managed
/// machine is someone else's (Board #246): its files are no text for the
/// owner's meta agent, and the owner's rules are not proposed for it.
pub(crate) fn own_side(network: &Network, me: EndpointId) -> impl Iterator<Item = Member<'_>> {
    let managed = network.member(&me).is_some_and(|m| m.managed);
    network.machines().filter(move |m| m.managed == managed)
}

/// `AgentConfig` over the local socket: the files of this machine and of
/// each other one on its side (`own_side`; one that does not answer has an
/// `error`).
pub async fn everywhere(endpoint: &Endpoint, paths: &Paths, connections: &Connections) -> Vec<Snapshot> {
    everywhere_of(endpoint, paths, connections, None, std::time::Duration::from_secs(15)).await
}

/// `everywhere`, for the machines in `only` (all: `None`), each with `limit`.
pub async fn everywhere_of(
    endpoint: &Endpoint,
    paths: &Paths,
    connections: &Connections,
    only: Option<&BTreeSet<String>>,
    limit: std::time::Duration,
) -> Vec<Snapshot> {
    let me = endpoint.id();
    let Ok(Some(signed)) = network::load(paths) else { return Vec::new() };
    // All at once: a machine that is off costs its time limit once.
    let wanted = |name: &str| only.is_none_or(|o| o.contains(name));
    let asks = own_side(&signed.network, me).filter(|m| wanted(m.name)).map(|m| async move {
        let mut snapshot = if m.id == me {
            match home(&Env::new()) {
                Ok(home) => tokio::task::spawn_blocking(move || snapshot(&home)).await.unwrap_or_default(),
                Err(e) => Snapshot { error: Some(format!("{e:#}")), ..Default::default() },
            }
        } else {
            let asked = async {
                let conn = connections.to(endpoint, m.id).await?;
                let (mut up, mut down) = conn.open_bi().await?;
                write_frame(&mut up, &Request::AgentConfig).await?;
                up.finish()?;
                read_frame::<Response>(&mut down).await?.context("no answer")
            };
            match tokio::time::timeout(limit, asked).await {
                Ok(Ok(Response::AgentConfig { json })) => serde_json::from_str(&json)
                    .unwrap_or_else(|e| Snapshot { error: Some(format!("bad answer: {e}")), ..Default::default() }),
                Ok(Ok(Response::Error(e))) => Snapshot { error: Some(e), ..Default::default() },
                other => {
                    debug!("no agent config from {}: {other:?}", m.name);
                    let why = match other {
                        Err(_) => format!("no answer in {} s", limit.as_secs()),
                        Ok(Err(e)) => format!("{e:#}"),
                        Ok(Ok(r)) => format!("unexpected answer {r:?}"),
                    };
                    Snapshot { error: Some(why), ..Default::default() }
                }
            }
        };
        snapshot.machine = m.name.to_string();
        snapshot
    });
    n0_future::join_all(asks).await
}

/// One file that is not the same on every machine that answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drift {
    pub id: String,
    pub kind: String,
    /// Machine → sha256, `None`: the machine does not have it.
    pub machines: BTreeMap<String, Option<String>>,
}

/// The files that differ, or that some machines do not have.
pub fn drift(snapshots: &[Snapshot]) -> Vec<Drift> {
    let answered: Vec<&Snapshot> = snapshots.iter().filter(|s| s.error.is_none()).collect();
    let mut by_id: BTreeMap<&str, (&str, BTreeMap<String, Option<String>>)> = BTreeMap::new();
    for s in &answered {
        for f in &s.files {
            by_id.entry(&f.id).or_insert_with(|| (&f.kind, BTreeMap::new())).1.insert(s.machine.clone(), Some(f.sha256.clone()));
        }
    }
    by_id
        .into_iter()
        .filter_map(|(id, (kind, mut machines))| {
            for s in &answered {
                machines.entry(s.machine.clone()).or_insert(None);
            }
            let shas: BTreeSet<&Option<String>> = machines.values().collect();
            (shas.len() > 1).then(|| Drift { id: id.into(), kind: kind.into(), machines })
        })
        .collect()
}

/// `etd meta drift`: the files that differ between machines.
pub async fn drift_cli(paths: &Paths) -> anyhow::Result<()> {
    let socket = crate::local::socket_path(paths);
    let mut stream =
        tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    crate::local::send(&mut stream, &Request::AgentConfig).await?;
    let json = match crate::local::receive::<_, Response>(&mut stream).await?.context("etd closed the connection")? {
        Response::AgentConfig { json } => json,
        Response::Error(e) => bail!("{e}"),
        other => bail!("unexpected answer: {other:?}"),
    };
    let snapshots: Vec<Snapshot> = serde_json::from_str::<Everywhere>(&json)?.machines;
    for s in &snapshots {
        match &s.error {
            Some(e) => println!("{:<12} no answer: {e}", s.machine),
            None => {
                let count = |kind: &str| s.files.iter().filter(|f| f.kind == kind).count();
                println!(
                    "{:<12} {} instruction file(s), {} import(s), {} memory, {} skill(s)",
                    s.machine,
                    count("instructions"),
                    count("import"),
                    count("memory"),
                    count("skill")
                );
            }
        }
    }
    let drift = drift(&snapshots);
    if drift.is_empty() {
        println!("no differences");
        return Ok(());
    }
    println!("\n{} file(s) differ:", drift.len());
    for d in &drift {
        let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (machine, sha) in &d.machines {
            let label = sha.as_ref().map_or_else(|| "missing".to_string(), |s| s[..8].to_string());
            groups.entry(label).or_default().push(machine);
        }
        let parts: Vec<String> = groups.iter().map(|(label, ms)| format!("{} {label}", ms.join("+"))).collect();
        println!("  {:<60} {}", d.id, parts.join(" · "));
    }
    Ok(())
}

/// `AgentConfig`'s JSON over the local socket.
#[derive(Debug, Serialize, Deserialize)]
pub struct Everywhere {
    pub machines: Vec<Snapshot>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A home with every kind of file, and files that must not be listed.
    fn home_dir() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        put(&h.join(".claude/CLAUDE.md"), "Rules.\n@adhd-rules.md\n```\n@not-this.md\n```\nSee @~/notes/extra.md.\n");
        put(&h.join(".claude/adhd-rules.md"), "Be brief. @nested.md");
        put(&h.join(".claude/nested.md"), "x");
        put(&h.join(".claude/not-this.md"), "x");
        put(&h.join("notes/extra.md"), "x");
        put(&h.join(format!(".claude/projects/{}/memory/MEMORY.md", project_slug(h))), "- [a](a.md)");
        put(&h.join(".claude/projects/-srv-app/memory/a.md"), "fact");
        put(&h.join(".claude/skills/garage/SKILL.md"), "skill");
        std::fs::create_dir_all(h.join(".claude/skills/.git")).unwrap();
        put(&h.join(".claude/settings.json"), "{}");
        put(&h.join(".codex/AGENTS.md"), "codex rules");
        home
    }

    #[test]
    fn lists_instructions_imports_memory_skills_not_settings() {
        let home = home_dir();
        let s = snapshot(home.path());
        let got: Vec<(&str, &str, &str, bool)> =
            s.files.iter().map(|f| (f.id.as_str(), f.kind.as_str(), f.agent.as_str(), f.git)).collect();
        let mut want = vec![
            ("~/.claude/CLAUDE.md", "instructions", "claude", false),
            ("~/.claude/adhd-rules.md", "import", "claude", false),
            ("~/notes/extra.md", "import", "claude", false),
            ("~/.claude/nested.md", "import", "claude", false),
            ("~/.claude/projects/-srv-app/memory/a.md", "memory", "claude", false),
            ("~/.claude/projects/<home>/memory/MEMORY.md", "memory", "claude", false),
            ("~/.claude/skills/garage/SKILL.md", "skill", "claude", true),
            ("~/.codex/AGENTS.md", "instructions", "codex", false),
        ];
        let sort = |v: &mut Vec<(&str, &str, &str, bool)>| v.sort();
        let mut got = got;
        sort(&mut got);
        sort(&mut want);
        assert_eq!(got, want);
        let main = s.files.iter().find(|f| f.kind == "instructions" && f.agent == "claude").unwrap();
        assert_eq!(main.sha256, sha256_hex(main.content.as_ref().unwrap().as_bytes()));
    }

    #[test]
    fn writes_with_the_base_and_keeps_a_backup() {
        let home = home_dir();
        let h = home.path();
        let backups = h.join("backups");
        let base = sha256_hex(&std::fs::read(h.join(".claude/CLAUDE.md")).unwrap());
        let backup = write_file(h, &backups, "~/.claude/CLAUDE.md", &base, "New rules.\n", 1000).unwrap();
        assert_eq!(std::fs::read_to_string(h.join(".claude/CLAUDE.md")).unwrap(), "New rules.\n");
        assert!(std::fs::read_to_string(&backup).unwrap().starts_with("Rules."));
        assert_eq!(PathBuf::from(&backup), backups.join("1000/.claude/CLAUDE.md"));
        // The same base again: the file changed since.
        let err = write_file(h, &backups, "~/.claude/CLAUDE.md", &base, "x", 1001).unwrap_err();
        assert!(err.to_string().contains("changed since"), "{err}");
        // A new memory file: empty base, no backup.
        let new = format!("~/.claude/projects/{}/memory/new.md", project_slug(h));
        assert_eq!(write_file(h, &backups, &new, "", "a fact\n", 1002).unwrap(), "");
        let err = write_file(h, &backups, &new, "", "again", 1003).unwrap_err();
        assert!(err.to_string().contains("exists now"), "{err}");
        // Undo of the new file: empty content removes it, with a backup.
        let full = h.join(new.strip_prefix("~/").unwrap());
        let backup = write_file(h, &backups, &new, &sha256_hex(b"a fact\n"), "", 1004).unwrap();
        assert!(!full.exists());
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "a fact\n");
        let err = write_file(h, &backups, &new, "", "", 1005).unwrap_err();
        assert!(err.to_string().contains("nothing to remove"), "{err}");
    }

    #[test]
    fn refuses_what_is_not_an_instruction_file() {
        let home = home_dir();
        let h = home.path();
        let b = h.join("backups");
        let sha = |rel: &str| sha256_hex(&std::fs::read(h.join(rel)).unwrap());
        for (path, base, why) in [
            ("~/.claude/settings.json", sha(".claude/settings.json"), "not an agent instruction file"),
            ("~/.bashrc", String::new(), "not an agent instruction file"),
            ("~/.claude/skills/garage/SKILL.md", sha(".claude/skills/garage/SKILL.md"), "git repository"),
            ("~/.claude/../.ssh/authorized_keys", String::new(), "not a plain file"),
            ("/etc/passwd", String::new(), "not a plain file"),
            ("~/.claude/not-this.md", sha(".claude/not-this.md"), "not an agent instruction file"),
        ] {
            let err = write_file(h, &b, path, &base, "x", 1).unwrap_err().to_string();
            assert!(err.contains(why), "{path}: {err}");
        }
        let base = sha(".claude/CLAUDE.md");
        let err = write_file(h, &b, "~/.claude/CLAUDE.md", &base, "token sk-ant-abc", 1).unwrap_err().to_string();
        assert!(err.contains("secret"), "{err}");
        // A link to a file elsewhere is not followed.
        let outside = tempfile::tempdir().unwrap();
        put(&outside.path().join("target.md"), "x");
        std::fs::remove_file(h.join(".codex/AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("target.md"), h.join(".codex/AGENTS.md")).unwrap();
        let err = write_file(h, &b, "~/.codex/AGENTS.md", "", "x", 1).unwrap_err().to_string();
        assert!(err.contains("not a plain file"), "{err}");
        assert_eq!(std::fs::read_to_string(outside.path().join("target.md")).unwrap(), "x");
    }

    /// An `@` import of settings, a key or a hook is not listed, so it can
    /// not be written; new content that imports one is refused.
    #[test]
    fn imports_of_settings_or_keys_are_not_listed_or_written() {
        let home = home_dir();
        let h = home.path();
        put(&h.join(".ssh/id_ed25519"), "key");
        put(&h.join(".claude/hooks/pre.md"), "hook");
        let main = "@~/.claude/settings.json @~/.ssh/id_ed25519 @hooks/pre.md @adhd-rules.md\n";
        put(&h.join(".claude/CLAUDE.md"), main);
        let s = snapshot(h);
        let paths: Vec<&str> = s.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"~/.claude/adhd-rules.md"), "{paths:?}");
        for never in ["~/.claude/settings.json", "~/.ssh/id_ed25519", "~/.claude/hooks/pre.md"] {
            assert!(!paths.contains(&never), "{never} listed: {paths:?}");
            let err = write_file(h, &h.join("backups"), never, &sha256_hex(b"{}"), "x", 1).unwrap_err().to_string();
            assert!(err.contains("may change") || err.contains("changed"), "{never}: {err}");
        }
        assert_eq!(std::fs::read_to_string(h.join(".claude/settings.json")).unwrap(), "{}");
        let base = sha256_hex(main.as_bytes());
        let err = write_file(h, &h.join("backups"), "~/.claude/CLAUDE.md", &base, "@~/.ssh/id_ed25519\n", 1).unwrap_err().to_string();
        assert!(err.contains("imports ~/.ssh/id_ed25519"), "{err}");
        write_file(h, &h.join("backups"), "~/.claude/CLAUDE.md", &base, "@adhd-rules.md\nBe brief.\n", 1).unwrap();
    }

    /// Board #154: `write_file` checks every `@` target, including paths
    /// outside home, through symlinks, with `..`, or not on disk yet.
    #[test]
    fn write_refuses_bad_imports_outside_home_through_links_or_missing() {
        let home = home_dir();
        let h = home.path();
        let b = h.join("backups");
        let outside = tempfile::tempdir().unwrap();
        put(&outside.path().join("secret.md"), "top secret");
        put(&h.join(".ssh/id_ed25519"), "key");
        std::os::unix::fs::symlink(outside.path().join("secret.md"), h.join(".claude/evil.md")).unwrap();
        std::os::unix::fs::symlink(h.join(".ssh/id_ed25519"), h.join(".claude/sneaky.md")).unwrap();
        let base = sha256_hex(&std::fs::read(h.join(".claude/CLAUDE.md")).unwrap());

        for bad in [
            "@/run/secrets/github-token\n",
            "@/etc/passwd\n",
            "@/tmp/outside.md\n",
            "@../../etc/passwd\n",
            "@../../tmp/outside.md\n",
            "@~/.ssh/not-there-yet\n",
            "@~/.claude/settings.local.json\n",
            "@~/.claude/evil.md\n",
            "@~/.claude/sneaky.md\n",
        ] {
            let err = write_file(h, &b, "~/.claude/CLAUDE.md", &base, bad, 1).expect_err(&format!("must refuse {bad:?}")).to_string();
            assert!(err.contains("not an agent instruction file"), "{bad:?}: {err}");
        }

        // Valid targets stay allowed: a symlink to an instruction file in home,
        // and an instruction-shaped path that does not exist yet.
        put(&h.join("store/rules.md"), "Be brief.");
        std::os::unix::fs::symlink(h.join("store/rules.md"), h.join(".claude/rules.md")).unwrap();
        write_file(h, &b, "~/.claude/CLAUDE.md", &base, "@rules.md\n@~/notes/future.md\n", 1).unwrap();
    }

    /// Board #245: text that only looks like code, and an `@` after
    /// punctuation. Code itself may name anything.
    #[test]
    fn an_import_cannot_hide_behind_code_or_punctuation() {
        let home = home_dir();
        let h = home.path();
        let b = h.join("backups");
        put(&h.join(".claude/Hooks/pre.md"), "hook");
        let base = sha256_hex(&std::fs::read(h.join(".claude/CLAUDE.md")).unwrap());
        let write = |text: &str| write_file(h, &b, "~/.claude/CLAUDE.md", &base, text, 1);
        for bad in [
            // Fences: another character, a longer one, text after it, never closed.
            "~~~\n```\n~~~\n@/etc/passwd\n",
            "````\n```\n````\n@/etc/passwd\n",
            "```\n``` text\n```\n@/etc/passwd\n",
            "```\n@/etc/passwd\n",
            // Claude Code's parser ends a fence here, CommonMark does not.
            "```\n```~\n@/etc/passwd\n```\n",
            // In a list, in HTML, in front matter.
            "- ```\n  x\n  ```\n@/etc/passwd\n```\nx\n```\n",
            "<!--\n```\n-->\n\n@/etc/passwd\n\n```\nx\n```\n",
            "---\n```\n---\n```\n@/etc/passwd\n```\n",
            // Backticks that are no pair.
            "@~/.ssh/id_ed25519`\n",
            "a ` b\n` @/etc/passwd `\n",
            "| ` | @/etc/passwd ` |\n|---|---|\n",
            "(@/etc/passwd)\n",
            "\"@/run/secrets/token\"\n",
            "**@/etc/passwd**\n",
            "[@~/secret.txt](x.md)\n",
            "@x.md(/../../.ssh/id_ed25519\n",
            "@~/.claude/Hooks/pre.md\n",
            "@settings.local.json\n",
        ] {
            let err = write(bad).expect_err(&format!("must refuse {bad:?}")).to_string();
            assert!(err.contains("not an agent instruction file"), "{bad:?}: {err}");
        }
        let good = "```sh\ncurl -d @/tmp/x\n```\n~~~\n@/etc/passwd\n~~~\n````\n```\n@/etc/passwd\n```\n````\n\
                    `@types/node`, ``a ` @/etc/passwd``, eric@example.org, https://example.org/@eric/1.\n\
                    @adhd-rules.md, (@nested.md) and \"@~/notes/future.md\".\n";
        write(good).unwrap();
    }

    /// Board #245: only Claude Code's own file is all imports. Elsewhere `@`
    /// also names people and packages.
    #[test]
    fn prose_may_mention_people_and_packages() {
        let home = home_dir();
        let h = home.path();
        let b = h.join("backups");
        put(&h.join(".claude/projects/-srv-app/memory/key.txt"), "key");
        let prose = "@eric uses @types/node, @scope/pkg@1.2 and @TODO. Ask @eric's team.\n";
        for path in [
            "~/.claude/projects/-srv-app/memory/a.md",
            "~/.codex/AGENTS.md",
            "~/.codex/AGENTS.override.md",
            "~/.gemini/GEMINI.md",
            "~/.grok/AGENTS.md",
            "~/.claude/nested.md",
        ] {
            let base = std::fs::read(h.join(&path[2..])).map(|old| sha256_hex(&old)).unwrap_or_default();
            for bad in ["@/etc/passwd", "@~/.ssh/new", "(@../../../settings.json)", "@.env", "@a\\ /../../../../.ssh/new"] {
                let err = write_file(h, &b, path, &base, &format!("{prose}{bad}\n"), 1).expect_err(bad).to_string();
                assert!(err.contains("not an agent instruction file"), "{path}: {bad}: {err}");
            }
            write_file(h, &b, path, &base, prose, 1).unwrap();
        }
        // A bare name that is a file.
        let err = write_file(h, &b, "~/.claude/projects/-srv-app/memory/b.md", "", "@key.txt", 1).unwrap_err().to_string();
        assert!(err.contains("memory/key.txt, which is not"), "{err}");
    }

    #[test]
    fn old_backups_go_but_not_the_newest() {
        let home = home_dir();
        let paths = Paths::at(home.path().join("etd"));
        let file = "~/.codex/AGENTS.md";
        put(&home.path().join(".codex/AGENTS.md"), "rules 0");
        let day = retention::DAY;
        // Two in one second, then one each day.
        for (n, at) in [day, day].into_iter().chain((2..=BACKUPS as u64 + 4).map(|d| d * day)).enumerate() {
            let base = sha256_hex(format!("rules {n}").as_bytes());
            write_file(home.path(), &backups(&paths), file, &base, &format!("rules {}", n + 1), at).unwrap();
        }
        assert_eq!(clean(&paths, 50 * day).unwrap(), 0, "all are of the last 90 days");
        assert_eq!(clean(&paths, 200 * day).unwrap(), 5);
        let left: Vec<u64> = retention::entries(&backups(&paths)).filter_map(|(name, _)| name.parse().ok()).collect();
        assert_eq!((left.len(), left.iter().min()), (BACKUPS, Some(&(5 * day))));
        assert_eq!(clean(&Paths::at(home.path().join("none")), 0).unwrap(), 0);
    }

    #[test]
    fn backups_are_private_and_the_file_keeps_its_mode() {
        let home = home_dir();
        let h = home.path();
        let b = h.join("backups");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // Made by an older etd.
        std::fs::create_dir(&b).unwrap();
        std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = h.join(".codex/AGENTS.md");
        for (n, wanted) in [0o600, 0o644, 0o640].into_iter().enumerate() {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(wanted)).unwrap();
            let base = sha256_hex(&std::fs::read(&file).unwrap());
            let backup = write_file(h, &b, "~/.codex/AGENTS.md", &base, &format!("rules {n}"), 7).unwrap();
            assert_eq!((mode(&file), mode(Path::new(&backup))), (wanted, 0o600));
            for dir in Path::new(&backup).ancestors().skip(1).take_while(|d| d.starts_with(&b)) {
                assert_eq!(mode(dir), 0o700, "{}", dir.display());
            }
        }
    }

    #[test]
    fn a_home_manager_link_is_listed_but_not_written() {
        let home = home_dir();
        let h = home.path();
        put(&h.join(".claude/CLAUDE.md"), "@rules.md\n");
        // As Home Manager does it, with a folder in the home for the test.
        put(&h.join("store/rules.md"), "Be brief.");
        std::os::unix::fs::symlink(h.join("store/rules.md"), h.join(".claude/rules.md")).unwrap();
        let s = snapshot(h);
        let rules = s.files.iter().find(|f| f.path == "~/.claude/rules.md").expect("the import is listed");
        assert_eq!((rules.kind.as_str(), rules.content.as_deref()), ("import", Some("Be brief.")));
        assert_eq!(rules.link.as_deref(), Some(&*h.canonicalize().unwrap().join("store/rules.md").display().to_string()));
        let err = write_file(h, &h.join("backups"), "~/.claude/rules.md", &rules.sha256, "x", 1).unwrap_err().to_string();
        assert!(err.contains("not a plain file"), "{err}");
    }

    #[test]
    fn drift_names_files_that_differ_or_are_missing() {
        let file = |id: &str, sha: &str| File {
            id: id.into(),
            path: id.into(),
            kind: "memory".into(),
            agent: "claude".into(),
            sha256: sha.into(),
            size: 1,
            mtime: 0,
            git: false,
            content: None,
            link: None,
            too_big: false,
        };
        let snap = |machine: &str, files: Vec<File>| Snapshot { machine: machine.into(), files, error: None };
        let snapshots = vec![
            snap("trigkey", vec![file("a", "1"), file("b", "2"), file("c", "3")]),
            snap("mac-mini", vec![file("a", "1"), file("b", "9")]),
            Snapshot { machine: "gmktec".into(), error: Some("off".into()), ..Default::default() },
        ];
        let d = drift(&snapshots);
        let ids: Vec<&str> = d.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"], "a is the same; gmktec did not answer");
        assert_eq!(d[1].machines["mac-mini"], None);
    }
}
