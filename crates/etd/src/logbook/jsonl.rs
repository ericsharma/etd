//! The files of transcripts, for all that look into them: the overview, the
//! signals, "send to session", the questions (ask.rs) and the reports. What
//! the lines say is in et-transcript, which the app reads them with too.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(crate) use et_transcript::*;

use super::store::read_lines;

/// Bytes read at a time: the memory does not grow with the transcript.
pub(super) const PART: usize = 4 << 20;

/// For a reader, where lines are missing (`etd-gap`).
pub(super) const GAP: &str = "[Lines are missing here: they were not recorded.]";

/// The whole lines in the last `max` bytes of `path`.
pub(crate) fn tail(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Not at the start of the file: the first line is only a part.
    if from > 0 {
        let whole = bytes.iter().position(|&b| b == b'\n').unwrap_or(bytes.len());
        bytes.drain(..whole);
    }
    Ok(bytes)
}

/// Gives `each` the whole lines of the transcript `path` from `from` to `to`
/// (what the archive's index knows; lines after it can be dropped again,
/// store.rs), a `PART` at a time, with the byte where they start. Returns how
/// far that is.
pub(super) fn read_on(path: &Path, from: u64, to: u64, mut each: impl FnMut(u64, &[u8])) -> std::io::Result<u64> {
    let mut at = from;
    while at < to {
        let (start, mut bytes) = read_lines(path, at, PART.min((to - at) as usize))?;
        bytes.truncate(to.saturating_sub(start) as usize);
        if bytes.is_empty() {
            break;
        }
        each(start, &bytes);
        at = start + bytes.len() as u64;
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_is_read_only_as_far_as_the_index_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("t");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let read = |from, to| {
            let mut lines = String::new();
            let end = read_on(&file, from, to, |_, part| lines.push_str(std::str::from_utf8(part).unwrap())).unwrap();
            (end, lines)
        };
        assert_eq!(read(0, 8), (8, "one\ntwo\n".into()));
        assert_eq!(read(4, 14), (14, "two\nthree\n".into()));
        assert_eq!(read(14, 14), (14, String::new()));
    }
}
