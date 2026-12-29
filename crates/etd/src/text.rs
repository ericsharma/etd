//! Text made short, for a screen, a prompt or a file name.

/// `text` on one line, at most `max` characters, cut at a word with "…".
pub fn cut(text: &str, max: usize) -> String {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let head: String = text.chars().take(max - 1).collect();
    let head = match head.rfind(' ') {
        Some(at) if head[..at].chars().count() > max / 2 => &head[..at],
        _ => &head,
    };
    format!("{}…", head.trim_end_matches([',', ';', ':', '.', ' ']))
}

/// `text` with its lines, or its first `head` and last `tail` characters.
pub fn ends(text: &str, head: usize, tail: usize) -> String {
    let chars = text.chars().count();
    if chars <= head + tail {
        return text.to_string();
    }
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(chars - tail).collect();
    format!("{start}\n[… {} characters left out …]\n{end}", chars - head - tail)
}

/// `text` as an id or a part of a file name: ASCII words with "-" between
/// them, at most 40 characters. `none` when it has no such word.
pub fn slug(text: &str, none: &str) -> String {
    let slug: String = text.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let slug = slug.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if slug.is_empty() {
        none.into()
    } else {
        slug.chars().take(40).collect()
    }
}

/// A time as "40s", "3m", "2h" or "5d".
pub fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// A size as "12 B", "3.4 kB", "5.6 MB" or "7.89 GB".
pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_at_a_word() {
        // The place is counted in characters, not bytes.
        assert_eq!(cut(&format!("{} {}", "ä".repeat(15), "x".repeat(100)), 40).chars().count(), 40);
        let text = "word ".repeat(60);
        let line = cut(&text, 40);
        assert!(line.chars().count() <= 40 && line.ends_with('…'), "{line}");
        assert!(!line.contains("  "));
        assert_eq!(cut("short", 40), "short");
    }

    #[test]
    fn long_text_keeps_its_start_and_end() {
        assert_eq!(ends("abcdef", 2, 2), "ab\n[… 2 characters left out …]\nef");
        assert_eq!(ends("abcd", 2, 2), "abcd");
        assert_eq!(ends("äöüßé", 1, 1), "ä\n[… 3 characters left out …]\né");
    }

    #[test]
    fn slugs_and_spans() {
        assert_eq!(slug("The  Daemon: v2!", "x"), "the-daemon-v2");
        assert_eq!(slug("Ä ?", "project"), "project");
        assert_eq!(slug(&"a".repeat(60), "x").len(), 40);
        assert_eq!([59, 60, 7200, 200_000].map(span), ["59s", "1m", "2h", "2d"]);
        assert_eq!([999, 1_500, 2_340_000, 5_000_000_000].map(size), ["999 B", "1.5 kB", "2.3 MB", "5.00 GB"]);
    }
}
