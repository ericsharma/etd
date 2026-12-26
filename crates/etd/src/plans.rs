//! Plan tables and the Board (et-ios docs/PLAN-board.md T5). A Markdown
//! table with a `Status` column is a plan's work list: its first column is
//! the row's id (`L5`, `T3`, `013`). `etd task import` makes a task of each
//! `todo` row; `etd task done` on such a task writes `DONE <date> (Board #N)`
//! into the row, in the working tree of the agent that did it (it commits
//! the change with its work). Accept of a task's branch writes and commits
//! it itself (`commit_done`).
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;

/// One work row of a plan table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub work: String,
    /// The `Who` cell: `A`, `B`, `C` (the owner), `A, B`; empty if none.
    pub who: String,
    pub status: String,
    /// A file the work cell links to, relative to the plan's folder.
    pub link: Option<String>,
}

impl Row {
    pub fn is_todo(&self) -> bool {
        self.status.trim().to_lowercase().starts_with("todo")
    }

    /// Work only the owner does (`C` alone in the Who cell).
    pub fn owners(&self) -> bool {
        let roles: Vec<&str> = self.who.split([',', ' ', '+']).filter(|r| !r.is_empty()).collect();
        !roles.is_empty() && roles.iter().all(|r| *r == "C")
    }
}

/// The cells of a table line: split on each `|` that is neither escaped
/// (`\|`) nor in inline code (`` `a | b` ``). None if it is no table line.
fn cells(line: &str) -> Option<Vec<String>> {
    let inner = line.trim().strip_prefix('|')?;
    let bytes = inner.as_bytes();
    let (mut out, mut start, mut i) = (vec![], 0, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                // Code ends at the next run of as many backticks; without
                // one, the backticks are text.
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += run;
                let mut j = i;
                while j < bytes.len() {
                    let n = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                    if n == run {
                        i = j + n;
                        break;
                    }
                    j += n.max(1);
                }
            }
            b'|' => {
                out.push(inner[start..i].trim().to_string());
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    // It ends with a `|` of its own.
    (start == inner.len() && !out.is_empty()).then_some(out)
}

fn is_rule(cells: &[String]) -> bool {
    cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

/// `[text](target)` → (`text`, first target); other text as it is.
fn unlink(cell: &str) -> (String, Option<String>) {
    let mut out = String::new();
    let mut link = None;
    let mut rest = cell;
    while let Some(open) = rest.find('[') {
        let Some(mid) = rest[open..].find("](").map(|m| open + m) else { break };
        let Some(close) = rest[mid..].find(')').map(|c| mid + c) else { break };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..mid]);
        link.get_or_insert_with(|| rest[mid + 2..close].to_string());
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    (out, link)
}

/// A code fence (```` ``` ````, `~~~`): its character, its length and the
/// text after it.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let rest = line.trim_start_matches(' ');
    let ch = rest.chars().next().filter(|c| matches!(c, '`' | '~') && line.len() - rest.len() <= 3)?;
    let n = rest.chars().take_while(|c| *c == ch).count();
    (n >= 3).then(|| (ch, n, &rest[n..]))
}

/// The fence of the code block that `md` leaves open, if any.
pub(crate) fn open_fence(md: &str) -> Option<(char, usize)> {
    md.lines().fold(None, |open, line| match (open, fence(line)) {
        (None, Some((ch, n, info))) if ch == '~' || !info.contains('`') => Some((ch, n)),
        (Some((ch, n)), Some((c, m, rest))) if c == ch && m >= n && rest.trim().is_empty() => None,
        _ => open,
    })
}

/// The lines of `md`, those of fenced code blocks blank: an example table
/// in one is no work.
fn outside_code(md: &str) -> Vec<&str> {
    let mut open: Option<(char, usize)> = None;
    md.lines()
        .map(|line| match (open, fence(line)) {
            (None, Some((ch, n, info))) if ch == '~' || !info.contains('`') => {
                open = Some((ch, n));
                ""
            }
            (Some((ch, n)), Some((c, m, rest))) if c == ch && m >= n && rest.trim().is_empty() => {
                open = None;
                ""
            }
            (Some(_), _) => "",
            (None, _) => line,
        })
        .collect()
}

/// Each table with a `Status` column: its rows, with the line number of
/// each and the table's status column.
fn tables(md: &str) -> Vec<(usize, usize, Row)> {
    let mut out = vec![];
    let lines = outside_code(md);
    let mut i = 0;
    while i + 1 < lines.len() {
        let (Some(head), Some(rule)) = (cells(lines[i]), cells(lines[i + 1])) else {
            i += 1;
            continue;
        };
        let find = |names: &[&str]| head.iter().position(|h| names.contains(&h.to_lowercase().as_str()));
        let Some(status) = find(&["status"]).filter(|_| is_rule(&rule) && head.len() >= 3) else {
            i += 1;
            continue;
        };
        let work = find(&["work", "what", "title", "task"]).unwrap_or(1);
        let who = find(&["who"]);
        i += 2;
        while let Some(row) = lines.get(i).and_then(|l| cells(l)) {
            if row.len() == head.len() && !row[0].is_empty() {
                let (text, link) = unlink(&row[work]);
                out.push((
                    i,
                    status,
                    Row {
                        id: row[0].trim_matches('*').to_string(),
                        work: text,
                        who: who.map(|w| row[w].clone()).unwrap_or_default(),
                        status: row[status].clone(),
                        link,
                    },
                ));
            }
            i += 1;
        }
    }
    out
}

pub fn rows(md: &str) -> Vec<Row> {
    tables(md).into_iter().map(|(_, _, row)| row).collect()
}

/// `md` with row `id`'s status cell set to `status`; None when no table has
/// that row. Only that line changes: the others, and each line's end
/// (`\n`, `\r\n`), stay as they are.
pub fn set_status(md: &str, id: &str, status: &str) -> Option<String> {
    let (line_no, col, _) = tables(md).into_iter().find(|(_, _, row)| row.id == id)?;
    // One cell on one line: no line break, `|` or lone backtick of its own.
    let status: String = status
        .chars()
        .map(|c| match c {
            '|' => '/',
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let mut out = String::with_capacity(md.len() + status.len());
    for (i, line) in md.split_inclusive('\n').enumerate() {
        let text = line.trim_end_matches(['\n', '\r']);
        if i == line_no {
            let mut row = cells(text)?;
            row[col] = status.trim().to_string();
            out.push_str(&format!("| {} |", row.join(" | ")));
            out.push_str(&line[text.len()..]);
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

/// The git repository that holds `dir`: (root, folder name).
pub fn repo_of(dir: &Path) -> Option<(PathBuf, String)> {
    let root = dir.ancestors().find(|d| d.join(".git").exists())?;
    // A worktree's project is its main checkout's (board::project_of).
    Some((root.to_path_buf(), crate::board::project_of(root)))
}

/// The plan files of a repository: `docs/*.md` and `plans/*.md`.
pub fn plan_files(root: &Path) -> Vec<PathBuf> {
    let mut files = vec![];
    for dir in ["docs", "plans"] {
        if let Ok(entries) = std::fs::read_dir(root.join(dir)) {
            files.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")));
        }
    }
    files.sort();
    files
}

/// A task's ref for a row: `<path from the repo root>#<id>`.
pub fn row_ref(rel: &str, id: &str) -> String {
    format!("{rel}#{id}")
}

/// A row's task title, before it is cut to the Board's length: `<plan
/// stem> <id>: <work>`.
pub fn title(stem: &str, row: &Row) -> String {
    format!("{stem} {}: {}", row.id, row.work)
}

/// Whether a task with `title` and `refs` is row `id` of plan `rel`: its
/// ref, or the plan's file and a `title` of that row (`PLAN 1:`, not
/// `PLAN 11:` or `PLAN L1:`).
pub fn is_task_of(title: &str, refs: &[String], rel: &str, stem: &str, id: &str) -> bool {
    refs.contains(&row_ref(rel, id)) || (refs.iter().any(|r| r == rel) && title.starts_with(&format!("{stem} {id}:")))
}

/// The file that `rel`, a path from the repository's root, names. None
/// when it is absolute, a URL, has `..`, or leads (by a link) out of the
/// repository: a task's refs come from any agent (Board #251).
fn in_repo(root: &Path, rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    if rel.contains("://") || !path.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) {
        return None;
    }
    let file = root.join(path).canonicalize().ok()?;
    file.starts_with(root.canonicalize().ok()?).then_some(file)
}

/// `text` into `file` through a new file beside it, so no reader sees half
/// of it. It keeps the file's mode.
fn replace(file: &Path, text: &str) -> std::io::Result<()> {
    let name = file.file_name().ok_or(std::io::ErrorKind::InvalidInput)?.to_string_lossy();
    let tmp = file.with_file_name(format!(".{name}.etd-{}.tmp", std::process::id()));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let written = out
        .write_all(text.as_bytes())
        .and_then(|()| out.set_permissions(std::fs::metadata(file)?.permissions()))
        .and_then(|()| std::fs::rename(&tmp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `status` into each row that `refs` names, in the repository at `root`
/// and nowhere else: what it did, a line each.
pub fn write_back(root: &Path, refs: &[String], status: &str) -> Vec<String> {
    let mut said = vec![];
    for reference in refs {
        let Some((rel, id)) = reference.rsplit_once('#') else { continue };
        let Some(file) = in_repo(root, rel) else { continue };
        let Ok(md) = std::fs::read_to_string(&file) else { continue };
        match set_status(&md, id, status) {
            Some(out) if out != md => match replace(&file, &out) {
                Ok(()) => said.push(format!("{rel} ({id}): {status}; commit it with your work")),
                Err(e) => said.push(format!("{rel}: not written: {e}")),
            },
            _ => {}
        }
    }
    said
}

/// What a done task's plan row says.
pub fn done(id: u32, note: Option<&str>) -> String {
    match note {
        Some(note) => format!("DONE {} (Board #{id}: {note})", today()),
        None => format!("DONE {} (Board #{id})", today()),
    }
}

/// `etd plan-done <commit> <task> <ref>…`, which Accept's merge runs: a new
/// commit on top of `commit` in the repository at `repo`, where each row in
/// `refs` that is still `todo` says DONE. Any other status is its agent's own
/// words and stays. None: no such row. No branch, index or file in the
/// checkout changes.
pub fn commit_done(repo: &Path, commit: &str, id: u32, refs: &[&str]) -> anyhow::Result<Option<String>> {
    let status = done(id, None);
    let mut files: BTreeMap<&str, (String, String)> = BTreeMap::new();
    for (rel, row) in refs.iter().filter_map(|r| r.rsplit_once('#')) {
        if !files.contains_key(rel) {
            let Some(file) = committed(repo, commit, rel)? else { continue };
            files.insert(rel, file);
        }
        let Some((_, md)) = files.get_mut(rel) else { continue };
        if rows(md).iter().find(|r| r.id == row).is_some_and(Row::is_todo) {
            *md = set_status(md, row, &status).context("the row is gone")?;
        }
    }
    // An index of its own, in the repository's git folder.
    let index = Path::new(&git(repo, Path::new(""), &["rev-parse", "--absolute-git-dir"], "")?)
        .join(format!("etd-plan-index-{}", std::process::id()));
    let made = commit_files(repo, &index, commit, &files, &format!("docs: the plan row of Board #{id} is done"));
    let _ = std::fs::remove_file(&index);
    made
}

/// A commit on top of `commit` with these files (path: mode, text), made in
/// `index`. None: they are as they were.
fn commit_files(
    repo: &Path,
    index: &Path,
    commit: &str,
    files: &BTreeMap<&str, (String, String)>,
    message: &str,
) -> anyhow::Result<Option<String>> {
    git(repo, index, &["read-tree", commit], "")?;
    for (rel, (mode, md)) in files {
        let blob = git(repo, index, &["hash-object", "-w", "--stdin"], md)?;
        git(repo, index, &["update-index", "--cacheinfo", &format!("{mode},{blob},{rel}")], "")?;
    }
    let tree = git(repo, index, &["write-tree"], "")?;
    if tree == git(repo, index, &["rev-parse", &format!("{commit}^{{tree}}")], "")? {
        return Ok(None);
    }
    git(repo, index, &["-c", "commit.gpgSign=false", "commit-tree", &tree, "-p", commit, "-m", message], "").map(Some)
}

/// The file `rel` of `commit`: its mode and text. None when it has no such
/// plain text file (a link leads elsewhere).
fn committed(repo: &Path, commit: &str, rel: &str) -> anyhow::Result<Option<(String, String)>> {
    if !Path::new(rel).components().all(|c| matches!(c, Component::Normal(_))) {
        return Ok(None);
    }
    let none = Path::new("");
    let entry = git(repo, none, &["--literal-pathspecs", "ls-tree", "-z", "--full-tree", commit, "--", rel], "")?;
    let Some((meta, name)) = entry.trim_end_matches('\0').split_once('\t') else { return Ok(None) };
    let meta: Vec<&str> = meta.split(' ').collect();
    match meta.as_slice() {
        [mode @ ("100644" | "100755"), "blob", blob] if name == rel => {
            // As it is: with its last line's end, or without one.
            let out = Command::new("git").arg("-C").arg(repo).args(["cat-file", "blob", blob]).output()?;
            anyhow::ensure!(out.status.success(), "git cat-file: {}", String::from_utf8_lossy(&out.stderr).trim());
            Ok(String::from_utf8(out.stdout).ok().map(|md| (mode.to_string(), md)))
        }
        _ => Ok(None),
    }
}

/// What `git <args>` prints in `repo`, with `input`; `index`: instead of the
/// checkout's own, if not empty.
fn git(repo: &Path, index: &Path, args: &[&str], input: &str) -> anyhow::Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if !index.as_os_str().is_empty() {
        command.env("GIT_INDEX_FILE", index);
    }
    let mut child = command.spawn().context("git")?;
    child.stdin.take().expect("piped").write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    anyhow::ensure!(out.status.success(), "git {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8(out.stdout)?.trim_end().to_string())
}

/// `etd plan-done`: prints the new commit, or nothing.
pub fn done_cli(rest: &[&str]) -> anyhow::Result<()> {
    let [commit, id, refs @ ..] = rest else { anyhow::bail!("etd plan-done <commit> <task> <ref>…") };
    if let Some(new) = commit_done(&std::env::current_dir()?, commit, id.parse()?, refs)? {
        println!("{new}");
    }
    Ok(())
}

/// Today in local time, `YYYY-MM-DD`.
pub fn today() -> String {
    let now = crate::config::now_secs() as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: &str = "\
# Plan

| # | Work | Who | Time | Status |
|---|---|---|---|---|
| L4 | The Browser screen | B | 2 days | BUILT 2026-12-17 |
| L5 | Test on cellular: Seerr, AdGuard | C | 15 min | todo |
| T3 | App: Board tab | A, B | 1 day | todo |

| Fact | Where |
|---|---|
| x | y |
";

    const PLANS: &str = "\
| Plan | Title | Priority | Effort | Depends on | Status |
|------|-------|----------|--------|------------|--------|
| 012 | [Alert triage](012-alert-triage.md) | P2 | M | 011 | REJECTED: built |
| 013 | [A monthly restore drill](013-restore-drill.md) | P1 | M | — | TODO |
";

    #[test]
    fn reads_rows_of_tables_with_a_status_column() {
        let rows = rows(LAN);
        assert_eq!(rows.len(), 3, "the Fact table has no Status column");
        assert!(rows[1].is_todo() && rows[1].owners(), "C alone is the owner's");
        assert!(rows[2].is_todo() && !rows[2].owners());
        assert!(!rows[0].is_todo());
        let plans = super::rows(PLANS);
        assert_eq!(plans[1].work, "A monthly restore drill");
        assert_eq!(plans[1].link.as_deref(), Some("013-restore-drill.md"));
        assert!(plans[1].is_todo() && !plans[1].owners(), "no Who column: anyone");
    }

    /// Board #293: the commit that Accept puts on top of a task's branch.
    #[test]
    fn commit_done_writes_todo_rows_into_a_commit_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let run = |args: &[&str]| git(repo, Path::new(""), args, "").unwrap();
        run(&["init", "-q"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@t"]);
        std::fs::create_dir(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/PLAN.md"), LAN).unwrap();
        std::os::unix::fs::symlink("PLAN.md", repo.join("docs/LINK.md")).unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "one"]);
        let head = run(&["rev-parse", "HEAD"]);
        for refs in [
            &["docs/PLAN.md#L4", "docs/PLAN.md#Z9", "docs/PLAN.md"][..],
            &["docs/LINK.md#L5", "../x.md#L5", "docs#L5", "no.md#L5", "--x#1"],
        ] {
            assert_eq!(commit_done(repo, &head, 7, refs).unwrap(), None, "{refs:?}: built already, not a row, or not a file");
        }
        let new = commit_done(repo, &head, 7, &["docs/PLAN.md#L5", "docs/PLAN.md#T3"]).unwrap().unwrap();
        assert_eq!(run(&["rev-parse", &format!("{new}^")]), head);
        assert_eq!(run(&["diff", "--name-only", &head, &new]), "docs/PLAN.md");
        let md = run(&["show", &format!("{new}:docs/PLAN.md")]);
        let status = done(7, None);
        assert_eq!(rows(&md).iter().map(|r| r.status.as_str()).collect::<Vec<_>>(), ["BUILT 2026-12-17", &status, &status]);
        assert_eq!((run(&["rev-parse", "HEAD"]), run(&["status", "--porcelain"])), (head, String::new()), "the checkout stays");
        assert_eq!(commit_done(repo, &new, 7, &["docs/PLAN.md#L5"]).unwrap(), None, "once");
    }

    #[test]
    fn writes_one_status_cell() {
        let out = set_status(LAN, "L5", "DONE 2026-12-18 (Board #4)").unwrap();
        assert!(out.contains("| L5 | Test on cellular: Seerr, AdGuard | C | 15 min | DONE 2026-12-18 (Board #4) |"), "{out}");
        assert!(out.contains("| T3 | App: Board tab | A, B | 1 day | todo |"), "other rows stay");
        assert_eq!(out.lines().count(), LAN.lines().count());
        assert!(set_status(LAN, "Z9", "x").is_none());
        assert!(set_status(PLANS, "013", "DONE").unwrap().contains("| P1 | M | — | DONE |"));
    }

    #[test]
    fn write_back_refuses_paths_outside_repo_and_strips_newlines() {
        let home = tempfile::tempdir().unwrap();
        let (repo, other) = (home.path().join("repo"), home.path().join("other"));
        for dir in [repo.join("docs"), other.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(repo.join("docs/PLAN.md"), LAN).unwrap();
        std::fs::write(other.join("PLAN.md"), LAN).unwrap();
        std::os::unix::fs::symlink(other.join("PLAN.md"), repo.join("docs/LINK.md")).unwrap();
        let outside = other.join("PLAN.md").display().to_string();
        let refs: Vec<String> =
            [&format!("{outside}#L5"), "../other/PLAN.md#L5", "docs/../../other/PLAN.md#L5", "docs/LINK.md#L5", "file:///x.md#L5"]
                .iter()
                .map(|r| r.to_string())
                .collect();
        assert!(write_back(&repo, &refs, "DONE (Board #1)").is_empty(), "nothing out of the repository");
        assert_eq!(std::fs::read_to_string(other.join("PLAN.md")).unwrap(), LAN);
        let said = write_back(&repo, &["docs/PLAN.md#L5".to_string()], "DONE (Board #1: one\nline\r\n| x |\ttab)");
        assert_eq!(said.len(), 1, "{said:?}");
        let out = std::fs::read_to_string(repo.join("docs/PLAN.md")).unwrap();
        assert_eq!(out.lines().count(), LAN.lines().count(), "{out}");
        assert!(out.contains("| L5 | Test on cellular: Seerr, AdGuard | C | 15 min | DONE (Board #1: one line  / x / tab) |"), "{out}");
        assert_eq!(rows(&out).len(), 3);
        // A file with CRLF line ends keeps them, everywhere.
        let crlf = LAN.replace('\n', "\r\n");
        let out = set_status(&crlf, "L5", "DONE").unwrap();
        assert_eq!(out.matches("\r\n").count(), out.matches('\n').count(), "{out:?}");
        assert!(out.contains("| 15 min | DONE |\r\n| T3 |"), "{out:?}");
    }

    #[test]
    fn plans_ignores_fenced_code_blocks_and_escaped_pipes() {
        let md = "\
| # | Work | Status |
|---|---|---|
| A1 | Split on `a | b` and a \\| pipe | todo |

```md
| # | Work | Status |
|---|---|---|
| X1 | An example, not work | todo |
```

~~~
| # | Work | Status |
|---|---|---|
| X2 | Another example | todo |
~~~
";
        let rows = rows(md);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].work, "Split on `a | b` and a \\| pipe");
        assert!(rows[0].is_todo());
        let out = set_status(md, "A1", "DONE").unwrap();
        assert!(out.contains("| A1 | Split on `a | b` and a \\| pipe | DONE |"), "{out}");
        assert!(set_status(md, "X1", "DONE").is_none(), "the example stays");
    }

    #[test]
    fn import_does_not_confuse_row_1_with_11() {
        let rel = "docs/PLAN.md";
        let refs = vec![rel.to_string()];
        assert!(is_task_of("PLAN 1: First", &refs, rel, "PLAN", "1"));
        assert!(!is_task_of("PLAN 11: Eleventh", &refs, rel, "PLAN", "1"));
        assert!(!is_task_of("PLAN L1: Lan", &refs, rel, "PLAN", "1"));
        assert!(!is_task_of("OTHER 1: Elsewhere", &refs, rel, "PLAN", "1"));
        assert!(is_task_of("anything", &[row_ref(rel, "1")], rel, "PLAN", "1"));
        assert!(!is_task_of("anything", &[row_ref(rel, "11")], rel, "PLAN", "1"));
    }
}
