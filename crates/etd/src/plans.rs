//! Plan tables and the Board (et-ios docs/PLAN-board.md T5). A Markdown
//! table with a `Status` column is a plan's work list: its first column is
//! the row's id (`L5`, `T3`, `013`). `etd task import` makes a task of each
//! `todo` row; `etd task done` on such a task writes `DONE <date> (Board #N)`
//! into the row, in the working tree of the agent that did it (it commits
//! the change with its work).
use std::path::{Path, PathBuf};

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

fn cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    let inner = line.strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(|c| c.trim().to_string()).collect())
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

/// Each table with a `Status` column: its rows, with the line number of each.
fn tables(md: &str) -> Vec<(usize, Row)> {
    let mut out = vec![];
    let lines: Vec<&str> = md.lines().collect();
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
    tables(md).into_iter().map(|(_, row)| row).collect()
}

/// `md` with row `id`'s status cell set to `status`; None when no table has
/// that row.
pub fn set_status(md: &str, id: &str, status: &str) -> Option<String> {
    let (line_no, _) = tables(md).into_iter().find(|(_, row)| row.id == id)?;
    let mut lines: Vec<String> = md.lines().map(String::from).collect();
    // The status column of this row's table: from its header, above.
    let header = (0..line_no).rev().find(|&i| cells(&lines[i]).is_some() && cells(&lines[i + 1]).is_some_and(|c| is_rule(&c)))?;
    let col = cells(&lines[header])?.iter().position(|h| h.eq_ignore_ascii_case("status"))?;
    let mut row = cells(&lines[line_no])?;
    row[col] = status.replace('|', "/");
    lines[line_no] = format!("| {} |", row.join(" | "));
    let mut out = lines.join("\n");
    if md.ends_with('\n') {
        out.push('\n');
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

    #[test]
    fn writes_one_status_cell() {
        let out = set_status(LAN, "L5", "DONE 2026-12-18 (Board #4)").unwrap();
        assert!(out.contains("| L5 | Test on cellular: Seerr, AdGuard | C | 15 min | DONE 2026-12-18 (Board #4) |"), "{out}");
        assert!(out.contains("| T3 | App: Board tab | A, B | 1 day | todo |"), "other rows stay");
        assert_eq!(out.lines().count(), LAN.lines().count());
        assert!(set_status(LAN, "Z9", "x").is_none());
        assert!(set_status(PLANS, "013", "DONE").unwrap().contains("| P1 | M | — | DONE |"));
    }
}
