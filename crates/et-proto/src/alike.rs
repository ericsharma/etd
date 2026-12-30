//! Tasks that look the same (Board #142): agents filed one problem twice
//! (#123 and #125, from two projects 13 minutes apart; #47 to #49, three
//! agents in 7 minutes), because `etd task add` did not say that a similar
//! task was there. An agent's add is now compared with the open tasks of
//! every project and those done in the last day; on a match it adds nothing
//! and lists them. `--new` (`NewTask::anyway`) adds it all the same. The
//! owner's adds, `etd task import` and `etd agent start` are never stopped.
//!
//! Plain word overlap. A word counts 1, a `#N` 2, a commit hash or a test
//! name (`tests::b`, by its last part; also from the bodies) 3. Two tasks look
//! the same when what they share weighs 3 or more with at least two words, or
//! 5 or more without (`#41 5d1df19`), and at least 60% of the shorter title's
//! words. Words in a quarter of all titles (on a Board of 20 tasks or more:
//! `etd` itself) do not count.
use std::collections::{BTreeMap, BTreeSet};

use crate::board::{Board, Status, Task};

/// Done tasks this recent are compared too.
pub const DONE_RECENT: u64 = 24 * 3600;
/// At most this many are listed.
const SHOWN: usize = 5;
/// Common words are found only on a Board this large.
const COMMON_FROM: usize = 20;

const WORD: u32 = 1;
const REF: u32 = 2;
const STRONG: u32 = 3;

const STOP: &[&str] = &[
    "a", "an", "the", "and", "or", "but", "of", "to", "in", "on", "at", "by", "for", "from", "with", "without", "into", "onto", "as", "is",
    "are", "be", "been", "was", "were", "it", "its", "this", "that", "these", "those", "there", "then", "than", "so", "not", "no", "does",
    "do", "did", "done", "can", "could", "should", "would", "will", "must", "may", "might", "has", "have", "had", "he", "she", "they",
    "we", "you", "your", "our", "when", "while", "after", "before", "if", "else", "also", "too", "only", "just", "all", "any", "each",
    "every", "one", "two", "three", "some", "more", "most", "less", "new", "now", "still", "again", "via", "etc", "me", "my", "what",
    "which", "who", "whom", "why", "how", "up", "down", "out", "off", "over", "under", "about", "says", "say", "need", "needs",
];

/// The same work in other words.
fn same(stem: &str) -> &str {
    match stem {
        "instal" | "reinstal" | "upgrad" | "updat" | "rebuild" | "switch" => "update",
        other => other,
    }
}

/// `word` without its ending, the same for all its forms: `fix` for fixes and
/// fixed, `clos` for close and closing. Not always a word.
fn stem(word: &str) -> String {
    let vowel = |s: &str| s.contains(['a', 'e', 'i', 'o', 'u', 'y']);
    // `rest` of a word that ends in `suffix`, long enough to be one.
    let cut = |w: &str, suffix: &str| w.strip_suffix(suffix).filter(|r| r.len() >= 3).map(String::from);
    let mut w = word.to_string();
    if let Some(rest) = cut(&w, "ies") {
        w = rest + "y";
    } else if let Some(rest) = cut(&w, "es").filter(|r| ["s", "x", "z", "ch", "sh"].iter().any(|end| r.ends_with(end))) {
        w = rest;
    } else if !["ss", "us", "is"].iter().any(|end| w.ends_with(end)) {
        w = cut(&w, "s").unwrap_or(w);
    }
    if let Some(rest) = cut(&w, "ied") {
        w = rest + "y";
    } else if let Some(rest) = cut(&w, "ing").or_else(|| cut(&w, "ed").filter(|r| !r.ends_with('e'))).filter(|r| vowel(r)) {
        w = rest;
    }
    // stopp(ed) and stop, call and call(ing), cache and cach(ing).
    let end: Vec<char> = w.chars().rev().take(2).collect();
    if w.len() >= 3 && (end[0] == end[1] && !vowel(&w[w.len() - 1..]) || end[0] == 'e' && w.len() > 3 && end[1] != 'e') {
        w.pop();
    }
    same(&w).to_string()
}

/// A token and its weight, by kind.
type Tokens = BTreeMap<String, u32>;

fn put(tokens: &mut Tokens, token: String, weight: u32) {
    let w = tokens.entry(token).or_default();
    *w = (*w).max(weight);
}

/// `name.ext`: a file. Not `e.g` or `i.e`.
fn file(s: &str) -> bool {
    let Some((name, ext)) = s.rsplit_once('.') else { return false };
    let letters = s.split('.').all(|p| p.len() == 1) && !matches!(ext, "c" | "h");
    !letters
        && (1..=5).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_lowercase())
        && name.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `0.0.39`, `v0.0.35`.
fn version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    s.contains('.') && s.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn hash(s: &str) -> bool {
    (7..=40).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
}

/// A title's tokens, and the test names in `body`.
fn tokens(title: &str, body: &str) -> Tokens {
    let mut out = Tokens::new();
    let trim = |chunk: &'_ str| chunk.trim_matches(|c: char| "()[]{},;:'\"`!?.<>".contains(c)).to_string();
    for name in body.split_whitespace().map(trim).filter_map(|c| test_name(&c)) {
        put(&mut out, name, STRONG);
    }
    for chunk in title.split_whitespace().map(trim).filter(|c| !c.is_empty()) {
        let test = test_name(&chunk);
        let chunk = chunk.to_lowercase();
        let name = chunk.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
        if let Some(n) = chunk.strip_prefix('#').filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            put(&mut out, format!("#{n}"), REF);
        } else if let Some(test) = test {
            put(&mut out, test, STRONG);
        } else if chunk.contains("::") {
            put(&mut out, chunk, WORD);
        } else if hash(&chunk) {
            put(&mut out, chunk[..7].to_string(), STRONG);
        } else if version(&chunk) {
            put(&mut out, chunk.trim_start_matches('v').to_string(), WORD);
        } else if file(name) {
            put(&mut out, name.to_string(), WORD);
        } else {
            for word in chunk.split(|c: char| !c.is_ascii_alphanumeric()) {
                if word.len() < 2 || STOP.contains(&word) || word.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                put(&mut out, stem(word), WORD);
            }
        }
    }
    out
}

/// The last part of a test's path: `proxy::tests::opens_only_local_names()`,
/// also without `tests` when it reads like one (three words or more, or
/// `test_…`). None for a path that much code has: `Status::Open`, `Vec::new`,
/// `Path::to_path_buf`, `std::fs::read_to_string` (Board #269).
fn test_name(path: &str) -> Option<String> {
    let (before, last) = path.trim_end_matches("()").rsplit_once("::")?;
    if last.len() < 3 || !last.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return None;
    }
    let tests = before.split("::").any(|p| p == "tests" || p.ends_with("_tests"));
    let library = ["std", "core", "alloc", "tokio", "serde_json", "libc"].contains(&before.split("::").next().unwrap_or_default());
    // A type before it: a method.
    let method = before.rsplit("::").next().is_some_and(|p| p.starts_with(|c: char| c.is_ascii_uppercase()));
    let reads_like_one = last.starts_with("test_") || last.matches('_').count() >= 2;
    (tests || reads_like_one && !library && !method).then(|| last.to_string())
}

/// How much of the shorter title `old` shares with `new`, or None: not enough.
fn score(new: &Tokens, old: &Tokens, common: &BTreeSet<String>) -> Option<f64> {
    let counts = |t: &String| !common.contains(t);
    let (mut shared, mut words) = (0, 0);
    for (t, w) in new.iter().filter(|(t, _)| counts(t)) {
        if old.contains_key(t) {
            shared += w;
            words += u32::from(*w == WORD);
        }
    }
    let size = |tokens: &Tokens| tokens.iter().filter(|(t, w)| **w == WORD && counts(t)).count() as u32;
    let shorter = size(new).min(size(old)).max(1);
    (((words >= 2 && shared >= 3) || shared >= REF + STRONG) && shared * 10 >= shorter * 6).then(|| f64::from(shared) / f64::from(shorter))
}

impl Board {
    /// The tasks, open or done in the last day, in every project, that look
    /// like a new task `title` (with `body`): the closest first.
    pub fn alike(&self, title: &str, body: &str, now: u64) -> Vec<&Task> {
        let titles: Vec<Tokens> = self.tasks.iter().map(|t| tokens(&t.title, "")).collect();
        let mut common = BTreeSet::new();
        if self.tasks.len() >= COMMON_FROM {
            let mut seen: BTreeMap<&String, usize> = BTreeMap::new();
            for t in titles.iter().flat_map(|t| t.keys()) {
                *seen.entry(t).or_default() += 1;
            }
            common = seen.into_iter().filter(|(_, n)| n * 4 > self.tasks.len()).map(|(t, _)| t.clone()).collect();
        }
        let new = tokens(title, body);
        let mut found: Vec<(f64, &Task)> = self
            .tasks
            .iter()
            .filter(|t| match t.status {
                Status::Done { at } => now.saturating_sub(at) < DONE_RECENT,
                Status::Dropped { .. } => false,
                _ => true,
            })
            .filter_map(|t| score(&new, &tokens(&t.title, &t.body), &common).map(|s| (s, t)))
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.id.cmp(&a.1.id)));
        found.into_iter().take(SHOWN).map(|(_, t)| t).collect()
    }
}

/// Why an agent's add made nothing: the tasks, and the two ways on.
pub fn refusal(alike: &[&Task]) -> String {
    let mut text = String::from("nothing was added: these tasks look the same\n");
    for t in alike {
        let project = if t.project.is_empty() { String::new() } else { format!(" ({})", t.project) };
        text.push_str(&format!("  #{} {}: {}{project}\n", t.id, t.status.word(), t.title));
    }
    let id = alike.first().map_or(0, |t| t.id);
    text.push_str(&format!("The same work: add what you know to it: etd task note {id} -m \"…\"\nOther work: the same command with --new"));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Ask, Caller, NewTask, Op, Reply};

    const NOW: u64 = 1_000_000;

    fn agent(session: &str, project: &str) -> Caller {
        Caller::Agent { session: session.into(), claude_session: String::new(), project: project.into(), cwd: String::new() }
    }

    fn add_as(board: &mut Board, by: Caller, title: &str, body: &str, anyway: bool) -> Reply {
        let task = NewTask {
            title: title.into(),
            body: body.into(),
            project: None,
            for_: None,
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway,
            choices: vec![],
            questions: vec![],
        };
        board.apply(Ask { by, op: Op::Add { task } }, "mac-mini", NOW).reply
    }

    fn add(board: &mut Board, title: &str) -> Reply {
        add_as(board, agent("claude", "etd"), title, "", false)
    }

    fn ids(board: &Board, title: &str) -> Vec<u32> {
        board.alike(title, "", NOW).iter().map(|t| t.id).collect()
    }

    const T123: &str = "etd 0.0.39: 2 proxy tests fail in the m1-mini (darwin) nix build";
    const T125: &str = "etd 0.0.39 does not build on macOS: two proxy tests fail";
    const T47: &str = "mac-mini: install etd from main (5d1df19, #38 Keychain token fix) and restart etd there; check its Capacity no longer says 'OAuth access token has expired'";
    const T48: &str = "Update etd on the Mac mini to 326964d (darwin-rebuild switch), then reopen #41";
    const T49: &str = "mac-mini: cd ~/nixos-config && sudo darwin-rebuild switch --flake .#m1-mini --override-input etd path:$HOME/etd (built by #47, etd 5d1df19; needs your sudo password)";

    #[test]
    fn the_second_proxy_report_is_stopped_by_the_first_from_another_project() {
        let mut board = Board::default();
        assert_eq!(add_as(&mut board, agent("claude", "nixos-config"), T123, "", false), Reply::Added { id: 1 });
        let Reply::Error { error } = add_as(&mut board, agent("claude-2", "etd"), T125, "", false) else { panic!() };
        assert!(error.starts_with("nothing was added"), "{error}");
        assert!(error.contains(&format!("#1 open: {T123} (nixos-config)")), "{error}");
        assert!(error.contains("etd task note 1 -m") && error.contains("--new"), "{error}");
        assert_eq!(board.tasks.len(), 1, "nothing was added");
        // Other work after all: --new adds it.
        assert_eq!(add_as(&mut board, agent("claude-2", "etd"), T125, "", true), Reply::Added { id: 2 });
    }

    #[test]
    fn the_three_mac_mini_updates_match() {
        let mut board = Board::default();
        assert_eq!(add(&mut board, T47), Reply::Added { id: 1 });
        assert_eq!(ids(&board, T48), [1]);
        assert!(matches!(add(&mut board, T48), Reply::Error { .. }));
        add_as(&mut board, agent("claude", "etd"), T48, "", true);
        // #49 is closer to #48 than to #47, which it names ("built by #47").
        assert_eq!(ids(&board, T49), [2]);
        assert!(matches!(add(&mut board, T49), Reply::Error { .. }));
    }

    #[test]
    fn two_tasks_about_one_file_do_not_match() {
        let mut board = Board::default();
        add(&mut board, "etd: crates/etd/src/proxy.rs: a lost mDNS answer sends a .local name the 407 way");
        assert_eq!(add(&mut board, "etd: crates/etd/src/proxy.rs: log each name lookup and how long it took"), Reply::Added { id: 2 });
        add(&mut board, "board.rs: Op::Add refuses an empty title");
        assert_eq!(add(&mut board, "board.rs: split Op::Change into its own module"), Reply::Added { id: 4 });
    }

    #[test]
    fn a_shared_test_name_weighs_more_also_from_the_body() {
        let mut board = Board::default();
        let body = "fails at proxy.rs:555: proxy::tests::opens_only_local_names_directly";
        add_as(&mut board, agent("claude", "etd"), "etd: a proxy unit test fails on a busy machine", body, false);
        // etd and fails: too little with another test...
        assert!(ids(&board, "etd: proxy::tests::a_lost_answer fails under nix").is_empty());
        // ...and enough with the same one.
        assert_eq!(ids(&board, "etd: proxy::opens_only_local_names_directly() fails under nix"), [1]);
    }

    #[test]
    fn the_owner_is_never_stopped() {
        let mut board = Board::default();
        add(&mut board, T123);
        // The owner, from the app or a shell.
        assert_eq!(add_as(&mut board, Caller::You { project: String::new() }, T125, "", false), Reply::Added { id: 2 });
        // `etd task import` and `etd agent start` add with `anyway`.
        assert_eq!(add_as(&mut board, agent("claude", "etd"), T125, "", true), Reply::Added { id: 3 });
    }

    #[test]
    fn done_today_counts_dropped_and_older_done_do_not() {
        let mut board = Board::default();
        add(&mut board, T123);
        board.tasks[0].status = Status::Done { at: NOW };
        assert_eq!(ids(&board, T125), [1], "done today");
        assert!(board.alike(T125, "", NOW + DONE_RECENT).is_empty(), "done a day ago");
        board.tasks[0].status = Status::Dropped { at: NOW };
        assert!(ids(&board, T125).is_empty(), "dropped");
    }

    #[test]
    fn a_word_in_a_quarter_of_all_titles_does_not_count() {
        let mut board = Board::default();
        for i in 0..20 {
            add_as(&mut board, agent("claude", "etd"), &format!("etd widget{i} gadget{i}"), "", true);
        }
        add_as(&mut board, agent("claude", "etd"), "etd proxy lookup timeout", "", true);
        // etd, proxy and lookup are shared, but etd does not count: too little.
        assert!(ids(&board, "etd proxy lookup errors").is_empty());
        assert_eq!(ids(&board, "etd proxy lookup timeout too short"), [21]);
    }

    /// Board #269: paths that much Rust code has in it name no work.
    #[test]
    fn common_rust_paths_in_bodies_do_not_cause_false_duplicates() {
        let paths = [
            "Status::Open",
            "Option::None",
            "String::from",
            "Vec::new()",
            "Board::default()",
            "Result::Ok(())",
            "Error::other",
            "Path::display",
            "std::process::Command",
            "Op::Add",
            "tokio::time::timeout",
            "HashMap",
            "serde_json::Value",
            "Self::helper",
            "crate::board::caller",
        ];
        for path in paths {
            let mut board = Board::default();
            let one = format!("the push goes out twice, see `{path}`");
            add_as(&mut board, agent("claude", "etd"), "etd: the relay forgets a phone after sleep", &one, false);
            let two = format!("{path} is wrong when the disk is full");
            let title = "etd: the relay page shows no disk size";
            assert!(board.alike(title, &two, NOW).is_empty(), "{path}");
        }
        // The name of a test is the same work, also when it is one word.
        for path in ["proxy::tests::a_lost_answer", "relay::tests::reconnects()", "tests::opens_local_names", "board::opens_local_names"] {
            let mut board = Board::default();
            add_as(&mut board, agent("claude", "etd"), "etd: the relay forgets a phone after sleep", path, false);
            let two = format!("cargo test says that {path} failed");
            assert_eq!(board.alike("etd: the relay test fails", &two, NOW).len(), 1, "{path}");
        }
    }

    /// Board #269: a title can be all numbers.
    #[test]
    fn duplicate_with_only_ref_and_hash_matches() {
        let mut board = Board::default();
        assert_eq!(add(&mut board, "#41 5d1df19"), Reply::Added { id: 1 });
        assert_eq!(ids(&board, "#41 5d1df19"), [1]);
        assert_eq!(ids(&board, "Reopen #41, 5d1df19abc did not help"), [1]);
        // Only one of them: other work on the same thing.
        assert!(ids(&board, "#41 326964d").is_empty());
        assert!(ids(&board, "#48 5d1df19").is_empty());
        // Two refs that long titles share say little.
        let mut board = Board::default();
        add(&mut board, "Write the release notes for the phone app, with #41 and #47 in the list of known problems");
        assert!(ids(&board, "Measure how long pairing takes on a slow relay (needs #41, #47) and draw a chart").is_empty());
    }

    /// Board #269.
    #[test]
    fn words_match_in_their_other_forms() {
        for (a, b) in [
            ("fixes", "fix"),
            ("running", "run"),
            ("stopping", "stop"),
            ("stopped", "stops"),
            ("updates", "updating"),
            ("closes", "closing"),
            ("retries", "retry"),
            ("caches", "cache"),
            ("pushes", "push"),
            ("fails", "failing"),
            ("calling", "call"),
            ("missed", "missing"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} {b}");
        }
        for (a, b) in [("process", "proceed"), ("string", "strip"), ("does", "doing"), ("address", "add")] {
            assert_ne!(stem(a), stem(b), "{a} {b}");
        }
        assert_eq!(tokens("e.g. the page, i.e the list", "").keys().collect::<Vec<_>>(), ["list", "pag"]);
        assert!(file("proxy.rs") && file("a.c") && file("board.json") && !file("e.g") && !file("i.e"));
    }

    #[test]
    fn tokens_of_a_title() {
        let t = tokens("Fix #41: proxy::tests::a_lost_answer() in crates/etd/src/proxy.rs, etd v0.0.39 (5d1df19abc) installs", "");
        let words: Vec<(&str, u32)> = t.iter().map(|(k, w)| (k.as_str(), *w)).collect();
        assert_eq!(
            words,
            [("#41", 2), ("0.0.39", 1), ("5d1df19", 3), ("a_lost_answer", 3), ("etd", 1), ("fix", 1), ("proxy.rs", 1), ("update", 1)]
        );
    }
}
