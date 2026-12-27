//! An archive's settings (`logbook.json`) and the commands that set them.
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context};
use et_proto::agents::builtin;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::model::{Model, WRITERS};
use super::pi_writer::{PiModel, CHOOSE, PI};
use super::store::{Keep, Store};
use crate::config::{self, Paths};
use crate::tmux::Env;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    /// This machine keeps the transcripts of the network.
    pub archive: bool,
    /// An archive makes a report every night (watcher/; on unless
    /// `etd logbook schedule off`).
    pub nightly: bool,
    /// How much an archive keeps (`etd logbook keep`); all, unless set.
    pub keep: Keep,
    pub redact: Redact,
    /// The agent that writes the reports and the findings: the id of its
    /// profile, one of `WRITERS`, or `PI`. None: the first of `WRITERS`
    /// that is installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer: Option<String>,
    /// What Pi writes with, when `writer` is `PI`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi: Option<PiModel>,
}

/// Where etd takes the secrets it knows (secrets.rs) out of the transcripts.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Redact {
    Off,
    /// Where they leave the archive: the prompts of the reports and of the
    /// meta agent, and what "send to session" copies.
    #[default]
    On,
    /// Also in the archive's own copy, in the lines that come from now on.
    Archive,
}

impl Default for Settings {
    fn default() -> Self {
        Self { archive: false, nightly: true, keep: Keep::default(), redact: Redact::default(), writer: None, pi: None }
    }
}

impl Settings {
    /// Whether secrets are taken out of what leaves the archive.
    pub fn redacts(&self) -> bool {
        self.redact != Redact::Off
    }
}

pub fn settings(paths: &Paths) -> Settings {
    config::read_json(&paths.logbook_settings())
        .unwrap_or_else(|e| {
            warn!("logbook: {e:#}");
            None
        })
        .unwrap_or_default()
}

pub fn save_settings(paths: &Paths, settings: &Settings) -> anyhow::Result<()> {
    config::write_json(&paths.logbook_settings(), settings)
}

/// `etd logbook redact [on|off|archive]`.
pub fn redact_cli(paths: &Paths, to: Option<&str>) -> anyhow::Result<()> {
    let mut s = settings(paths);
    if let Some(to) = to {
        s.redact = match to {
            "on" => Redact::On,
            "off" => Redact::Off,
            "archive" => Redact::Archive,
            _ => bail!("etd logbook redact on|off|archive"),
        };
        save_settings(paths, &s)?;
    }
    println!(
        "Secrets: {}",
        match s.redact {
            Redact::On =>
                "taken out of the prompts of the reports and of what is sent to a session; the archive keeps the lines as they are",
            Redact::Off => "not taken out of anything (etd logbook redact on)",
            Redact::Archive => "taken out of new lines in the archive, of the prompts of the reports and of what is sent to a session",
        }
    );
    println!("Known secrets only: keys and tokens by their form, passwords by their name. Others stay.");
    Ok(())
}

/// How long Pi has to say whether it can write.
const PI_CHECK: Duration = Duration::from_secs(60);

/// `etd logbook writer [auto|<agent>|pi <provider> <model>]`.
pub async fn writer_cli(paths: &Paths, env: &Env, words: &[&str]) -> anyhow::Result<()> {
    let mut s = settings(paths);
    let before = s.writer.clone().filter(|writer| writer != PI);
    let (writer, pi) = match words {
        [] => (s.writer.clone(), s.pi.clone()),
        ["auto"] => (None, None),
        [PI, provider, model] => (Some(PI.into()), Some(PiModel { provider: provider.to_string(), model: model.to_string() })),
        [PI, ..] => bail!("Pi writes only with a model that you name: {CHOOSE}"),
        [agent] if WRITERS.contains(agent) => (Some(agent.to_string()), None),
        _ => bail!("not an agent that can write the reports: {} (auto, {}, or {CHOOSE})", words.join(" "), WRITERS.join(", ")),
    };
    (s.writer, s.pi) = (writer, pi);
    let model = Model::new(env, Path::new("/"), &s);
    if model.agent == PI {
        let ready = model.pi(PI_CHECK).await;
        if let (Err(e), false) = (&ready, words.is_empty()) {
            bail!("{e:#}\nNothing was changed.");
        }
        let chosen = s.pi.clone().unwrap_or_default();
        match ready {
            Ok(pi) => println!("Reports and findings: written by Pi {} ({})", pi.version, pi.program.display()),
            Err(e) => println!("Reports and findings: Pi is chosen, but none can be written: {e:#}"),
        }
        println!("Provider: {}\nModel: {}", chosen.provider, chosen.model);
        println!("Parts of the transcripts go to that provider, on this machine's login of Pi, and to no other.");
        if !words.is_empty() {
            save_settings(paths, &s)?;
        }
        match before {
            Some(agent) => println!("Back to the writer before: etd logbook writer {agent}"),
            None => println!("Back to the first one installed: etd logbook writer auto"),
        }
        return Ok(());
    }
    if !words.is_empty() {
        save_settings(paths, &s)?;
    }
    let (agent, program) = (model.agent, model.program);
    let name = builtin().into_iter().find(|p| p.id == agent).map_or(agent, |p| p.name);
    let why = if s.writer.is_some() { "etd logbook writer auto: the first one installed" } else { "the first one installed" };
    println!("Reports and findings: written by {name} ({program}; {why})");
    Ok(())
}

/// `etd logbook keep [all | [<N>d] [<N>GB]]`: how much this archive keeps.
pub fn keep_cli(paths: &Paths, words: &[&str]) -> anyhow::Result<()> {
    let mut settings = settings(paths);
    if !words.is_empty() {
        settings.keep = parse_keep(words)?;
        save_settings(paths, &settings)?;
    }
    let Keep { days, gb } = settings.keep;
    let limits: Vec<String> =
        days.map(|d| format!("the last {d} day(s)")).into_iter().chain(gb.map(|gb| format!("the newest {gb} GB"))).collect();
    if limits.is_empty() {
        println!("This archive keeps all transcripts. A limit: etd logbook keep 180d 20GB");
        return Ok(());
    }
    println!("This archive keeps the transcripts of {}.", limits.join(", and at most "));
    let entries = Store::read_entries(&paths.logbook())?;
    let expired = settings.keep.expired(&entries, config::now_secs());
    if !expired.is_empty() {
        let bytes = expired.iter().map(|e| e.bytes).sum();
        println!(
            "{} of {} transcripts ({}) are past that: the running etd removes them within {} hours.\n\
             To keep them: etd logbook keep all",
            expired.len(),
            entries.len(),
            et_proto::files::mb(bytes),
            crate::retention::EVERY.as_secs() / 3600,
        );
    }
    Ok(())
}

fn parse_keep(words: &[&str]) -> anyhow::Result<Keep> {
    if words == ["all"] {
        return Ok(Keep::default());
    }
    let mut keep = Keep::default();
    for word in words {
        let digits = word.trim_end_matches(|c: char| !c.is_ascii_digit());
        let place = match word[digits.len()..].to_ascii_lowercase().as_str() {
            "d" => &mut keep.days,
            "g" | "gb" => &mut keep.gb,
            _ => anyhow::bail!("{word}: give days (180d), a size (20GB), both, or all"),
        };
        let n = digits.parse().ok().filter(|n| *n > 0).with_context(|| format!("{word}: a number from 1, then d or GB"))?;
        ensure!(place.replace(n).is_none(), "{word}: only one of each");
    }
    Ok(keep)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_of_an_older_etd_redact_what_leaves_the_archive() {
        let read = |json: &str| serde_json::from_str::<Settings>(json).unwrap();
        let old = read(r#"{"archive":true,"nightly":false}"#);
        assert_eq!(old, Settings { archive: true, nightly: false, ..Default::default() });
        assert!(old.redacts() && old.redact != Redact::Archive);
        assert!(!read(r#"{"redact":"off"}"#).redacts());
        let all = Settings { redact: Redact::Archive, writer: Some("codex".into()), ..old };
        assert_eq!(read(&serde_json::to_string(&all).unwrap()), all);
    }

    #[tokio::test]
    async fn the_commands_keep_only_what_they_know() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path().into());
        let env = Env::new();
        writer_cli(&paths, &env, &["codex"]).await.unwrap();
        redact_cli(&paths, Some("archive")).unwrap();
        assert!(writer_cli(&paths, &env, &["antigravity"]).await.is_err());
        assert!(redact_cli(&paths, Some("maybe")).is_err());
        let s = settings(&paths);
        assert_eq!((s.writer.as_deref(), s.redact), (Some("codex"), Redact::Archive));
        writer_cli(&paths, &env, &["auto"]).await.unwrap();
        assert_eq!(settings(&paths).writer, None);
    }

    #[test]
    fn a_limit_is_days_or_a_size() {
        assert_eq!(parse_keep(&["180d"]).unwrap(), Keep { days: Some(180), gb: None });
        assert_eq!(parse_keep(&["20GB", "30d"]).unwrap(), Keep { days: Some(30), gb: Some(20) });
        assert_eq!(parse_keep(&["all"]).unwrap(), Keep::default());
        for bad in [&["0d"][..], &["d"], &["20"], &["1d", "2d"], &["all", "1d"], &["-1d"], &["5TB"], &["99999999999d"]] {
            assert!(parse_keep(bad).is_err(), "{bad:?}");
        }
        // Settings of an older etd: no limit.
        let old: Settings = serde_json::from_str(r#"{"archive":true}"#).unwrap();
        assert_eq!((old.archive, old.nightly, old.keep), (true, true, Keep::default()));
    }
}
