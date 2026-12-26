//! An archive's settings (`logbook.json`) and the commands that set them.
use anyhow::bail;
use et_proto::agents::builtin;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::model::{self, WRITERS};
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
    pub redact: Redact,
    /// The agent that writes the reports and the findings: the id of its
    /// profile, one of `WRITERS`. None: the first of them that is installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer: Option<String>,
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
        Self { archive: false, nightly: true, redact: Redact::default(), writer: None }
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

/// `etd logbook writer [auto|<agent>]`.
pub fn writer_cli(paths: &Paths, env: &Env, to: Option<&str>) -> anyhow::Result<()> {
    let mut s = settings(paths);
    if let Some(to) = to {
        s.writer = match to {
            "auto" => None,
            agent if WRITERS.contains(&agent) => Some(agent.into()),
            _ => bail!("not an agent that can write the reports: {to} (auto, {})", WRITERS.join(", ")),
        };
        save_settings(paths, &s)?;
    }
    let (agent, program) = model::writer(env, s.writer.as_deref());
    let name = builtin().into_iter().find(|p| p.id == agent).map_or(agent, |p| p.name);
    let why = if s.writer.is_some() { "etd logbook writer auto: the first one installed" } else { "the first one installed" };
    println!("Reports and findings: written by {name} ({program}; {why})");
    Ok(())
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

    #[test]
    fn the_commands_keep_only_what_they_know() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path().into());
        let env = Env::new();
        writer_cli(&paths, &env, Some("codex")).unwrap();
        redact_cli(&paths, Some("archive")).unwrap();
        assert!(writer_cli(&paths, &env, Some("antigravity")).is_err());
        assert!(redact_cli(&paths, Some("maybe")).is_err());
        let s = settings(&paths);
        assert_eq!((s.writer.as_deref(), s.redact), (Some("codex"), Redact::Archive));
        writer_cli(&paths, &env, Some("auto")).unwrap();
        assert_eq!(settings(&paths).writer, None);
    }
}
