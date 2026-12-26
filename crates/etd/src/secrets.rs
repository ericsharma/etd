//! Secrets in text (docs/SECURITY.md): found by their form, so an agent
//! instruction file does not get one (agentcfg.rs, meta/settle.rs), and so
//! they do not leave the archive in a prompt or an export (`redact`).
//!
//! By form only: a password in a sentence stays. What is found goes out as
//! `[redacted: <kind>]`.
use std::borrow::Cow;
use std::ops::Range;

use serde_json::Value;

/// Text that must never go into an instruction file, also when it is only
/// the start of a secret.
const MARKS: [&str; 9] = ["-----BEGIN", "PRIVATE KEY", "ghp_", "github_pat_", "sk-ant-", "AKIA", "xoxb-", "xoxp-", "AGE-SECRET-KEY-"];

/// Why `text` may not go into an instruction file: the mark, or the kind of
/// the secret in it. Not for `KEY=value` lines: a file can explain those.
pub fn in_instructions(text: &str) -> Option<&'static str> {
    MARKS.into_iter().find(|mark| text.contains(mark)).or_else(|| {
        let found = |at: usize| private_key(text, at).or_else(|| token(text, at)).or_else(|| jwt(text, at));
        starts(text).find_map(found).map(|(kind, _)| kind)
    })
}

/// `text` without its secrets.
pub fn redact(text: &str) -> Cow<'_, str> {
    let (mut out, mut done) = (String::new(), 0);
    for at in starts(text) {
        if at < done {
            continue;
        }
        let found = FINDERS.iter().find_map(|find| find(text, at));
        if let Some((kind, range)) = found {
            out.push_str(&text[done..range.start]);
            out.push_str(&format!("[redacted: {kind}]"));
            done = range.end;
        }
    }
    if done == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[done..]);
    Cow::Owned(out)
}

/// Whole JSONL lines without the secrets in their strings. A line that has
/// none, or that is not JSON, stays as it is, byte for byte (what is not JSON
/// has its secrets taken out as text).
pub fn redact_lines(jsonl: &[u8]) -> Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    let mut done = 0;
    for line in jsonl.split_inclusive(|&b| b == b'\n') {
        let clean = redact_line(line);
        if clean.is_some() && out.is_none() {
            out = Some(jsonl[..done].to_vec());
        }
        if let Some(out) = &mut out {
            out.extend_from_slice(clean.as_deref().unwrap_or(line));
        }
        done += line.len();
    }
    out.map_or(Cow::Borrowed(jsonl), Cow::Owned)
}

/// None: there is no secret in it.
fn redact_line(line: &[u8]) -> Option<Vec<u8>> {
    let end: &[u8] = if line.ends_with(b"\n") { b"\n" } else { b"" };
    let text = match serde_json::from_slice::<Value>(line) {
        Ok(mut value) => redact_value(&mut value).then(|| value.to_string())?,
        Err(_) => match redact(&String::from_utf8_lossy(&line[..line.len() - end.len()])) {
            Cow::Owned(text) if text.contains("[redacted: ") => text,
            _ => return None,
        },
    };
    Some([text.as_bytes(), end].concat())
}

/// True if a string in it had a secret. A field's name counts for its value:
/// `"password": "…"`.
fn redact_value(value: &mut Value) -> bool {
    match value {
        Value::String(text) => match redact(text) {
            Cow::Owned(clean) => {
                *text = clean;
                true
            }
            Cow::Borrowed(_) => false,
        },
        Value::Array(items) => items.iter_mut().fold(false, |any, item| redact_value(item) | any),
        Value::Object(fields) => fields.iter_mut().fold(false, |any, (name, value)| {
            let secret = matches!(value, Value::String(text) if names_a_secret(name) && is_a_value(text));
            if secret {
                *value = "[redacted: secret]".into();
            }
            secret | redact_value(value) | any
        }),
        _ => false,
    }
}

/// What a finder found: the kind, and where.
type Found = (&'static str, Range<usize>);

/// Each looks for a secret that starts at a place in the text.
const FINDERS: [fn(&str, usize) -> Option<Found>; 6] = [private_key, token, jwt, authorization, url_password, assignment];

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Where a secret can start: at a word (`ghp_…` in `xghp_…` is none), at the
/// `-----` of a key, and at the `://` of a URL.
fn starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut before = None;
    text.char_indices().filter_map(move |(at, c)| {
        // After `\n` in a string of source code or JSON, too.
        let escaped = matches!(before, Some('n' | 't' | 'r')) && at >= 2 && text.as_bytes()[at - 2] == b'\\';
        let word = is_word(c) && (escaped || !before.is_some_and(is_word));
        let other = (c == '-' && before != Some('-')) || (c == ':' && text[at..].starts_with("://"));
        before = Some(c);
        (word || other).then_some(at)
    })
}

/// How far `text` goes on from `at` with characters that `ok` takes.
fn run(text: &str, at: usize, ok: impl Fn(char) -> bool) -> usize {
    text[at..].find(|c| !ok(c)).map_or(text.len(), |n| at + n)
}

fn token_char(c: char) -> bool {
    is_word(c) || c == '-'
}

/// Tokens with a start of their own: the start, and how many characters come
/// after it at least (fewer than in a whole one: a cut one is a secret too).
const TOKENS: [(&str, &str, usize); 36] = [
    ("GitHub token", "ghp_", 10),
    ("GitHub token", "gho_", 10),
    ("GitHub token", "ghu_", 10),
    ("GitHub token", "ghs_", 10),
    ("GitHub token", "ghr_", 10),
    ("GitHub token", "github_pat_", 10),
    ("GitLab token", "glpat-", 10),
    ("Anthropic key", "sk-ant-", 10),
    ("OpenAI key", "sk-proj-", 10),
    ("OpenAI key", "sk-svcacct-", 10),
    ("OpenAI key", "sk-admin-", 10),
    ("OpenRouter key", "sk-or-v1-", 10),
    ("xAI key", "xai-", 20),
    ("Google key", "AIza", 20),
    ("Google token", "GOCSPX-", 10),
    ("Google token", "ya29.", 10),
    ("Slack token", "xoxb-", 10),
    ("Slack token", "xoxp-", 10),
    ("Slack token", "xoxa-", 10),
    ("Slack token", "xoxr-", 10),
    ("Slack token", "xoxs-", 10),
    ("Slack token", "xoxe-", 10),
    ("Slack token", "xoxe.", 10),
    ("Slack token", "xapp-", 10),
    ("Stripe key", "sk_live_", 10),
    ("Stripe key", "sk_test_", 10),
    ("Stripe key", "rk_live_", 10),
    ("Stripe key", "whsec_", 16),
    ("npm token", "npm_", 30),
    ("PyPI token", "pypi-", 30),
    ("Hugging Face token", "hf_", 20),
    ("Tailscale key", "tskey-", 10),
    ("DigitalOcean token", "dop_v1_", 10),
    ("SendGrid key", "SG.", 30),
    ("age key", "AGE-SECRET-KEY-", 10),
    ("OpenAI key", "sk-", 32),
];

/// AWS: 4 letters that say what it is, then 16 more.
const AWS: [&str; 2] = ["AKIA", "ASIA"];

fn token(text: &str, at: usize) -> Option<Found> {
    let rest = &text[at..];
    for (kind, start, least) in TOKENS {
        if !rest.starts_with(start) {
            continue;
        }
        let from = at + start.len();
        let dots = start.ends_with('.');
        let end = run(text, from, |c| token_char(c) || (dots && c == '.'));
        // `sk-learn-…`, `hf_model_name`: words, not a key.
        let random = start != "sk-" && least <= 10 || text[from..end].contains(|c: char| c.is_ascii_digit());
        if end - from >= least && random {
            return Some((kind, at..end));
        }
    }
    let aws = AWS.iter().any(|start| rest.starts_with(start));
    let end = run(text, at, |c| c.is_ascii_uppercase() || c.is_ascii_digit());
    (aws && end - at == 20 && !text[end..].starts_with(is_word)).then_some(("AWS key", at..end))
}

/// `eyJ….eyJ….…`: a JSON Web Token.
fn jwt(text: &str, at: usize) -> Option<Found> {
    if !text[at..].starts_with("eyJ") {
        return None;
    }
    let end = run(text, at, |c| token_char(c) || c == '.');
    let parts: Vec<&str> = text[at..end].trim_end_matches('.').split('.').collect();
    // Cut off after the claims: still what it says.
    (parts.len() >= 2 && parts[1].starts_with("eyJ") && parts[0].len() >= 10).then_some(("JWT", at..end))
}

/// The longest private key that is looked for, in bytes.
const KEY: usize = 32 * 1024;

/// `-----BEGIN … PRIVATE KEY-----` to its end, or as far as the text goes on
/// like a key (it is cut off).
fn private_key(text: &str, at: usize) -> Option<Found> {
    let label = text[at..].strip_prefix("-----BEGIN ")?.split("-----").next()?;
    let named = label.len() <= 40 && (label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK"));
    let body = at + "-----BEGIN ".len() + label.len();
    if !named || !text[body..].starts_with("-----") {
        return None;
    }
    let body = body + "-----".len();
    let end = format!("-----END {label}-----");
    if let Some(len) = text[body..].find(&end).filter(|len| *len <= KEY) {
        // The next key's end is not this one's.
        if !text[body..body + len].contains("-----BEGIN ") {
            return Some(("private key", at..body + len + end.len()));
        }
    }
    let mut to = body;
    loop {
        // Line ends, as they are or as a string has them; a cut text has
        // spaces in their place.
        let mut next = to;
        while let Some(more) = ["\\n", "\\r", "\n", "\r", " ", "\t"].iter().find(|gap| text[next..].starts_with(**gap)) {
            next += more.len();
        }
        let word = run(text, next, |c| c.is_ascii_alphanumeric() || "+/=".contains(c));
        // Words of a sentence are shorter than a key's lines.
        if word - next < 24 {
            break;
        }
        to = word;
    }
    (to > body).then_some(("private key", at..to))
}

/// `Authorization: Bearer …` and `Basic …`: what comes after the scheme.
fn authorization(text: &str, at: usize) -> Option<Found> {
    let scheme = ["bearer ", "basic "].into_iter().find(|s| starts_with_any_case(&text[at..], s))?;
    let from = run(text, at + scheme.len(), |c| c == ' ');
    let end = run(text, from, |c| token_char(c) || "+/=.~".contains(c));
    let value = text[from..end].trim_end_matches('.');
    // "basic authentication", "bearer certificates": no digit.
    let random = value.len() >= 16 && value.contains(|c: char| c.is_ascii_digit());
    random.then_some(("authorization", from..from + value.len()))
}

fn starts_with_any_case(text: &str, start: &str) -> bool {
    text.get(..start.len()).is_some_and(|head| head.eq_ignore_ascii_case(start))
}

/// `https://user:password@host`: the password.
fn url_password(text: &str, at: usize) -> Option<Found> {
    let from = at + text[at..].strip_prefix("://").map(|_| 3)?;
    let end = run(text, from, |c| !c.is_whitespace() && !"/?#\"'`<>\\".contains(c));
    let (login, _) = text[from..end].rsplit_once('@')?;
    let (user, password) = login.split_once(':')?;
    let start = from + user.len() + 1;
    is_a_value(password).then_some(("password", start..start + password.len()))
}

/// A name of something secret: `DB_PASSWORD`, `aws_secret_access_key`,
/// `apiKey`. Not `tokens`, `secret_name` or `keyboard`.
fn names_a_secret(name: &str) -> bool {
    let name: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    ["password", "passwd", "passphrase", "secret", "token", "apikey", "secretkey", "accesskey", "privatekey", "credential"]
        .iter()
        .any(|end| name.ends_with(end))
        // How many, not which; and systemd's `LoadCredential=name:/file`.
        && !["maxtoken", "pertoken", "nexttoken", "pagetoken", "loadcredential"].iter().any(|end| name.ends_with(end))
}

/// Not a place for a value (`$TOKEN`, `<token>`, `***`), and not a word: a
/// secret of 8 characters or more has digits or signs in it.
fn is_a_value(text: &str) -> bool {
    let place = text.starts_with(['$', '<', '{', '[', '*', '%', '(', '/', '~', '.']) || text.contains("...") || text.contains('…');
    text.len() >= 8
        && !place
        && !text.contains(char::is_whitespace)
        && text.contains(|c: char| !c.is_ascii_alphabetic() && !"_-.:".contains(c))
}

/// `NAME=value`, `name: "value"`, `--password value`: the value.
fn assignment(text: &str, at: usize) -> Option<Found> {
    let end = run(text, at, token_char);
    let given = text[end..].starts_with(|c| " =:\"'`\\".contains(c));
    if !given || end - at > 64 || !names_a_secret(&text[at..end]) {
        return None;
    }
    // `"name": "value"`, also inside a string (`\"name\": \"value\"`).
    let quotes = |c: char| "\"'`\\".contains(c);
    let mut from = run(text, end, quotes);
    let flag = text[..at].ends_with("--") && text[from..].starts_with([' ', '=']);
    from = run(text, from, |c| c == ' ');
    if !flag {
        let sign = [":=", "=", ":"].into_iter().find(|sign| text[from..].starts_with(sign))?;
        from = run(text, from + sign.len(), |c| c == ' ');
    } else if text[from..].starts_with('=') {
        from += 1;
    }
    let from = run(text, from, quotes);
    let to = run(text, from, |c| !c.is_whitespace() && !"\"'`\\,;()}]>".contains(c));
    // `token = read_token(path)`: code.
    let call = text[to..].starts_with('(');
    (!call && is_a_value(&text[from..to])).then_some(("secret", from..to))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made here, so that no scanner of this repository finds a "secret".
    fn made(start: &str, len: usize) -> String {
        let chars = "a1B2c3D4e5F6g7H8i9J0kLmNoPqRsTuVwXyZ";
        format!("{start}{}", chars.chars().cycle().take(len).collect::<String>())
    }

    fn aws() -> String {
        format!("{}{}", "AKIA", "Z2X4".repeat(4))
    }

    fn a_jwt() -> String {
        format!("{}.{}.{}", made("eyJ", 20), made("eyJ", 40), made("", 43))
    }

    fn pem(label: &str, newline: &str) -> String {
        let line = made("", 64);
        [format!("-----BEGIN {label}-----"), line.clone(), line, "aB3=".into(), format!("-----END {label}-----")].join(newline)
    }

    #[test]
    fn tokens_of_each_kind_are_taken_out() {
        for (kind, secret) in [
            ("AWS key", aws()),
            ("GitHub token", made("ghp_", 36)),
            ("GitHub token", made("github_pat_", 82)),
            ("GitLab token", made("glpat-", 20)),
            ("Anthropic key", made("sk-ant-api03-", 95)),
            ("OpenAI key", made("sk-proj-", 100)),
            ("OpenAI key", made("sk-", 48)),
            ("xAI key", made("xai-", 80)),
            ("Google key", made("AIza", 35)),
            ("Google token", made("ya29.", 60)),
            ("Slack token", made("xoxb-123456789012-", 24)),
            ("Slack token", made("xapp-1-", 40)),
            ("Stripe key", made("sk_live_", 24)),
            ("Tailscale key", made("tskey-auth-", 30)),
            ("age key", made("AGE-SECRET-KEY-1", 58)),
            ("JWT", a_jwt()),
        ] {
            // In a sentence, a string, an assignment, JSON in a string, and
            // after a line end of a string.
            for (before, after) in
                [("use ", " now"), ("(\"", "\")"), ("X=", "\n"), ("{\\\"k\\\":\\\"", "\\\"}"), ("a\\n", "\\nb"), ("", "")]
            {
                let text = format!("{before}{secret}{after}");
                assert_eq!(redact(&text), format!("{before}[redacted: {kind}]{after}"), "{text}");
                assert!(in_instructions(&text).is_some(), "{text}");
            }
        }
    }

    #[test]
    fn a_cut_token_is_a_secret_too() {
        assert_eq!(redact(&format!("{}…", made("ghp_", 20))), "[redacted: GitHub token]…");
        let (head, claims) = (made("eyJ", 20), made("eyJ", 12));
        assert_eq!(redact(&format!("{head}.{claims}…")), "[redacted: JWT]…");
    }

    #[test]
    fn private_keys_go_whole_or_as_far_as_they_are_there() {
        for label in ["OPENSSH PRIVATE KEY", "RSA PRIVATE KEY", "PRIVATE KEY", "PGP PRIVATE KEY BLOCK"] {
            for newline in ["\n", "\\n", "\r\n", " ", "\n12→"] {
                let text = format!("cat id\n{}\nand on", pem(label, newline));
                assert_eq!(redact(&text), "cat id\n[redacted: private key]\nand on", "{text}");
            }
        }
        // Cut off: what comes after is not the key.
        let key = pem("RSA PRIVATE KEY", "\n");
        let cut = format!("{}\nThen we go on with the work.", &key[..key.find("aB3=").unwrap() - 1]);
        assert_eq!(redact(&cut), "[redacted: private key]\nThen we go on with the work.");
        // Two of them are two; one that has no end does not take the next.
        let two = format!("{key}\nbetween\n{key}");
        assert_eq!(redact(&two), "[redacted: private key]\nbetween\n[redacted: private key]");
        let words = "Look for -----BEGIN RSA PRIVATE KEY----- in the file.";
        assert_eq!(redact(words), words);
        let public = pem("PUBLIC KEY", "\n");
        assert_eq!(redact(&public), public);
    }

    #[test]
    fn headers_urls_and_assignments_keep_their_names() {
        let secret = made("", 32);
        for (text, clean) in [
            (format!("Authorization: Bearer {secret}"), "Authorization: Bearer [redacted: authorization]"),
            (format!("-H 'authorization: basic {secret}=='"), "-H 'authorization: basic [redacted: authorization]'"),
            ("postgres://etd:s3cret-pw@db:5432/x".into(), "postgres://etd:[redacted: password]@db:5432/x"),
            (format!("AWS_SECRET_ACCESS_KEY={secret}\nNEXT=1"), "AWS_SECRET_ACCESS_KEY=[redacted: secret]\nNEXT=1"),
            ("db_password: \"hunter22!\"".into(), "db_password: \"[redacted: secret]\""),
            ("{\\\"apiKey\\\": \\\"abc123def456\\\"}".into(), "{\\\"apiKey\\\": \\\"[redacted: secret]\\\"}"),
            ("mm login --password hunter22! --user eric".into(), "mm login --password [redacted: secret] --user eric"),
            ("x --token=abc123def456".into(), "x --token=[redacted: secret]"),
        ] {
            assert_eq!(redact(&text), clean, "{text}");
        }
    }

    #[test]
    fn ordinary_text_stays() {
        for text in [
            "task-289, sk-learn-extra-long-name-of-a-package-here, risk-free",
            "let token: String = std::env::var(\"TOKEN\")?;",
            "password: String, secret: &[u8; 32]",
            "export TOKEN=$OTHER_TOKEN PASSWORD=<your password> API_KEY=***",
            "TOKEN_FILE=/run/secrets/token max_tokens: 200000000",
            "LoadCredential=key-1:/run/secrets/key-1",
            "token = token_from_env(); secret = read_secret(path)",
            "https://github.com/ericsharma/etd and ssh://git@github.com:22/x",
            "http://localhost:4799/a:b@c",
            "Bearer authentication, basic authentication-middleware",
            "commit 3aecd0f1b2c3d4e5f60718293a4b5c6d7e8f9012",
            "hf_model_name_that_is_long_enough AKIA ghp_ eyJ0 -----",
            "AKIAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "ünïcödé — ✓ 日本語",
            "",
        ] {
            assert!(matches!(redact(text), Cow::Borrowed(t) if t == text), "{text} → {}", redact(text));
        }
    }

    #[test]
    fn redacted_text_stays_as_it_is() {
        let text = format!("PASSWORD={} {} Bearer {}", made("", 20), made("ghp_", 36), made("", 30));
        let once = redact(&text).into_owned();
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn lines_stay_json_and_only_those_with_a_secret_change() {
        let token = made("ghp_", 36);
        let plain = "{ \"type\" : \"user\",  \"n\": 1.50 }\n";
        let line = serde_json::json!({"type": "user", "message": {"content": [{"text": format!("key {token}\n\"x\"")}]},
            "password": "hunter22!", "n": 7});
        let key = serde_json::json!({"out": format!("{}\nend", pem("PRIVATE KEY", "\n"))});
        let jsonl = format!("{plain}{line}\nnot json {token}\n{key}\n{plain}");
        let clean = String::from_utf8(redact_lines(jsonl.as_bytes()).into_owned()).unwrap();
        let lines: Vec<&str> = clean.split_inclusive('\n').collect();
        assert_eq!((lines.len(), lines[0], lines[4]), (5, plain, plain));
        let back: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(back["message"]["content"][0]["text"], "key [redacted: GitHub token]\n\"x\"");
        assert_eq!((&back["password"], &back["n"]), (&"[redacted: secret]".into(), &7.into()));
        assert_eq!(lines[2], "not json [redacted: GitHub token]\n");
        assert_eq!(serde_json::from_str::<Value>(lines[3]).unwrap()["out"], "[redacted: private key]\nend");
        assert!(matches!(redact_lines(plain.as_bytes()), Cow::Borrowed(_)));
        // Not UTF-8, and no secret: as it was.
        assert!(matches!(redact_lines(b"\xff\xfe\n"), Cow::Borrowed(_)));
    }

    #[test]
    fn marks_are_enough_to_refuse_an_instruction_file() {
        for text in ["token sk-ant-abc", "ghp_abc", "about AKIA123", "a PRIVATE KEY"] {
            assert!(in_instructions(text).is_some(), "{text}");
        }
        assert_eq!(in_instructions("Set API_KEY=abc123def456 in .env, never commit it."), None);
    }
}
