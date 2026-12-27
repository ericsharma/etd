//! Pi as the writer of the reports, where the owner chose it (plan 008,
//! docs/PI.md "Reports"): never by default, always with a provider and a
//! model that the owner named.
//!
//! Its profile's `headless` runs it with none of what the user has set up in
//! Pi. Whether this Pi can do all of that is asked before it gets a text;
//! and whether it has that very model: Pi takes a name that is only like
//! one's (`--model gpt` is some gpt), and sends one it does not know as it is.
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context};
use et_proto::agents::{builtin, version_in};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::model::run;
use crate::agents::find;
use crate::tmux::Env;

pub const PI: &str = "pi";

/// The versions whose options are known: 1.12 and later ones of 1.
const VERSION: (u32, u32) = (1, 12);

/// How to choose it.
pub const CHOOSE: &str = "etd logbook writer pi <provider> <model>, both as `pi --list-models` shows them";

/// What writes, by its exact names in `pi --list-models`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PiModel {
    pub provider: String,
    pub model: String,
}

/// A Pi that can write: `check` made it.
#[derive(Debug, Clone)]
pub struct Ready {
    pub program: PathBuf,
    pub version: String,
}

/// The profile's arguments, without the program.
fn headless() -> Vec<String> {
    let profile = builtin().into_iter().find(|p| p.id == PI);
    profile.map(|p| p.headless.into_iter().skip(1).collect()).unwrap_or_default()
}

/// The arguments for one prompt on standard input. The provider stands twice:
/// alone it keeps Pi from looking at others, and before the model it makes a
/// model id with a "/" plain.
pub fn args(chosen: &PiModel) -> Vec<String> {
    let model = format!("{}/{}", chosen.provider, chosen.model);
    headless().into_iter().chain(["--provider".into(), chosen.provider.clone(), "--model".into(), model]).collect()
}

/// Pi with these arguments, and nothing of etd's own environment.
pub fn command(program: &std::path::Path, args: &[String], env: &Env) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args).env_clear().envs(env);
    cmd
}

/// Whether the Pi on the login `PATH` can write with `chosen` and with
/// nothing else. It gets no text here.
pub async fn check(chosen: Option<&PiModel>, env: &Env, dir: &std::path::Path, limit: Duration) -> anyhow::Result<Ready> {
    let chosen = chosen.with_context(|| format!("no model is chosen for Pi: {CHOOSE}"))?;
    let program = find(PI, env).context("Pi is not installed here (no `pi` on the login PATH)")?;
    let says = |args: Vec<String>| {
        let mut cmd = command(&program, &args, env);
        cmd.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        async move {
            let asked = args.last().cloned().unwrap_or_default();
            let (out, _) = run(&mut cmd, &[], limit, "pi").await?;
            ensure!(out.status.success(), "pi {asked} failed ({}): {}", out.status, last_words(&out.stderr));
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
    };
    let version = version_in(&says(vec!["--version".into()]).await?).context("pi --version names no version")?;
    let mut parts = version.split('.').map(|n| n.parse::<u32>().ok());
    let known =
        matches!((parts.next().flatten(), parts.next().flatten()), (Some(major), Some(minor)) if major == VERSION.0 && minor >= VERSION.1);
    ensure!(
        known,
        "Pi {version} cannot write the reports: etd knows how to shut it off from {}.{} on, before {}",
        VERSION.0,
        VERSION.1,
        VERSION.0 + 1
    );

    // With these two, Pi would say the rest on stderr.
    let prints = ["--print", "--mode", "text"];
    let shut_off: Vec<String> = headless().into_iter().filter(|a| !prints.contains(&a.as_str())).collect();
    let with = |last: &str| shut_off.iter().cloned().chain([last.to_string()]).collect::<Vec<_>>();
    let help = says(with("--help")).await?;
    let has: Vec<&str> = help.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).collect();
    let needed = args(chosen);
    if let Some(missing) = needed.iter().filter(|a| a.starts_with("--")).find(|a| !has.contains(&a.as_str())) {
        bail!("Pi {version} cannot write the reports: it has no {missing}, so it would not be shut off");
    }

    let list = says(with("--list-models")).await?;
    let listed: Vec<(&str, &str)> = list
        .lines()
        // Its header.
        .skip(1)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some((words.next()?, words.next()?))
        })
        .collect();
    let PiModel { provider, model } = chosen;
    ensure!(
        listed.contains(&(provider.as_str(), model.as_str())),
        "Pi has no model {model} of {provider} that it can use here: see `pi --list-models` (log in: `pi auth login {provider}`; a new \
         model: `pi update --models`)"
    );
    // Pi does not tell upper from lower case.
    let same = |(p, m): &&(&str, &str)| p.eq_ignore_ascii_case(provider) && m.eq_ignore_ascii_case(model);
    ensure!(listed.iter().filter(same).count() == 1, "Pi has more than one model {model} of {provider}: etd cannot say which one answers");
    Ok(Ready { program, version })
}

/// The end of what it wrote to stderr: its warnings stand before the error.
pub fn last_words(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = crate::secrets::redact(text.trim());
    let skip = text.chars().count().saturating_sub(300);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests;
