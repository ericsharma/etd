//! What of a reply that is still being written can be shown. A secret is
//! known by its form (secrets.rs), so half of one is not known yet: the end
//! of the text waits until it is clear that no secret goes on there.
use crate::secrets;

/// The most of one reply that is followed live; the transcript has the rest.
const LONGEST: usize = 256 * 1024;

/// One reply, as the agent writes it.
#[derive(Debug, Default)]
pub(super) struct Writing {
    pub id: u64,
    /// As it came. Never leaves this process.
    raw: String,
    /// What was shown of it.
    shown: String,
    full: bool,
    done: bool,
}

/// What to do with the text that was shown before.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Edit {
    pub cut: u64,
    pub add: String,
}

impl Writing {
    pub fn new(id: u64) -> Self {
        Self { id, ..Default::default() }
    }

    pub fn add(&mut self, more: &str) {
        if self.done || self.full {
            return;
        }
        if self.raw.len() + more.len() > LONGEST {
            self.full = true;
            return;
        }
        self.raw.push_str(more);
    }

    pub fn end(&mut self) {
        self.done = true;
    }

    /// What is new to show, if anything. `redact`: without the secrets.
    pub fn edit(&mut self, redact: bool) -> Option<Edit> {
        let now = match (redact, self.done && !self.full) {
            (false, _) => self.raw.clone(),
            (true, true) => secrets::redact(&self.raw).into_owned(),
            (true, false) => secrets::redact(&self.raw[..settled(&self.raw)]).into_owned(),
        };
        if now == self.shown {
            return None;
        }
        let same = self.shown.bytes().zip(now.bytes()).take_while(|(a, b)| a == b).count();
        let same = et_proto::live::floor(&now, same).min(et_proto::live::floor(&self.shown, same));
        let edit = Edit { cut: (self.shown.len() - same) as u64, add: now[same..].to_string() };
        self.shown = now;
        Some(edit)
    }
}

/// How much of `text`, which goes on, holds no part of a secret whose end is
/// not there yet. Up to the last word: a token, a password or a key's line
/// has no space in it. After a character that is not ASCII too, for a
/// language without spaces, unless the word can be a value (`name=…`,
/// `https://…`). And no private key without its end.
fn settled(text: &str) -> usize {
    let word = text.rfind(char::is_whitespace).map_or(0, |at| at + text[at..].chars().next().map_or(1, char::len_utf8));
    let before = text[..word].split_whitespace().next_back().unwrap_or_default();
    let names_it = before.ends_with([':', '=', '"', '\'']) || before.starts_with("--") || {
        let word = before.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        ["bearer", "basic"].iter().any(|scheme| word.eq_ignore_ascii_case(scheme))
    };
    let last = &text[word..];
    let foreign = last.char_indices().rfind(|(_, c)| !c.is_ascii()).map(|(at, c)| word + at + c.len_utf8());
    let to = match foreign {
        Some(at) if !names_it && !last.contains([':', '=', '@', '-']) => at,
        _ => word,
    };
    // Its end has to be in what is shown: half of an end is none.
    open_key(&text[..to]).unwrap_or(to)
}

/// Where a private key begins that has no end yet.
fn open_key(text: &str) -> Option<usize> {
    const BEGIN: &str = "-----BEGIN ";
    let at = text.rfind(BEGIN)?;
    let label = text[at + BEGIN.len()..].split("-----").next().unwrap_or_default();
    // `label` is all of the rest while its line is not whole.
    let key = label.contains("PRIVATE KEY") || !text[at + BEGIN.len()..].contains("-----");
    let ended = text[at..].contains(&format!("-----END {label}-----"));
    (key && label.len() <= 60 && !ended).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything that a follower would see of `text`, written in pieces of
    /// `size` characters: each state of it, the last one whole.
    fn seen(text: &str, size: usize) -> Vec<String> {
        let mut writing = Writing::new(1);
        let mut view = et_proto::live::View::default();
        let mut states = Vec::new();
        let chars: Vec<char> = text.chars().collect();
        let mut show = |writing: &mut Writing| {
            if let Some(Edit { cut, add }) = writing.edit(true) {
                view.apply(&et_proto::live::Change::Text { id: 1, cut, add, done: false, entry: None });
                states.push(view.text.as_ref().unwrap().text.clone());
            }
        };
        for piece in chars.chunks(size) {
            writing.add(&piece.iter().collect::<String>());
            show(&mut writing);
        }
        writing.end();
        show(&mut writing);
        states
    }

    #[test]
    fn plain_text_comes_word_by_word_and_whole() {
        let states = seen("Let me look at the tests first.", 3);
        assert!(states.len() > 3 && states[0] == "Let ", "{states:?}");
        assert_eq!(states.last().unwrap(), "Let me look at the tests first.");
        // With no spaces, after each character.
        let states = seen("これはテストです。", 2);
        assert_eq!((states[0].as_str(), states.last().unwrap().as_str()), ("これ", "これはテストです。"));
    }

    /// No part of a secret is shown at any time, however it is cut in pieces.
    #[test]
    fn a_secret_in_pieces_is_never_shown() {
        let body = "a1B2c3D4e5F6g7H8i9J0kLmNoPqRsTuVwXyZ";
        let line = body.repeat(2);
        let texts = [
            (format!("use ghp_{body} now"), "use [redacted: GitHub token] now", body),
            (format!("DB_PASSWORD = {body}\nnext"), "DB_PASSWORD = [redacted: secret]\nnext", body),
            (format!("run it with --password {body} please"), "run it with --password [redacted: secret] please", body),
            (format!("Authorization: Bearer {body}"), "Authorization: Bearer [redacted: authorization]", body),
            ("see postgres://etd:s3cret-pä55@db:5432/x now".into(), "see postgres://etd:[redacted: password]@db:5432/x now", "s3cret-pä55"),
            ("password: pä55w0rd-of-mine".into(), "password: [redacted: secret]", "pä55w0rd-of-mine"),
            (
                format!("cat id\n-----BEGIN RSA PRIVATE KEY-----\n{line}\n{line}\naB3=\n-----END RSA PRIVATE KEY-----\nand on"),
                "cat id\n[redacted: private key]\nand on",
                "aB3=",
            ),
        ];
        for (text, clean, secret) in &texts {
            for size in [1, 2, 5, 7, 40] {
                let states = seen(text, size);
                assert_eq!(states.last().unwrap(), clean, "in pieces of {size}");
                let leaks = |state: &String| {
                    let start: String = secret.chars().take(3).collect();
                    state.contains(&start) || state.contains(&body[..4])
                };
                assert!(!states.iter().any(leaks), "in pieces of {size}: {states:?}");
            }
        }
    }

    #[test]
    fn a_reply_without_an_end_stops_at_the_limit() {
        let mut writing = Writing::new(1);
        for _ in 0..LONGEST / 1000 + 5 {
            writing.add(&"word ".repeat(200));
        }
        assert!(writing.raw.len() <= LONGEST && writing.full);
        writing.end();
        assert_eq!(writing.edit(true).unwrap().add.len(), writing.shown.len());
        assert_eq!(writing.edit(true), None);
    }
}
