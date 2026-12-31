//! `etd update`: the newest release on GitHub in place of this program, and
//! the service of `etd install` started again with it.
//!
//! install.sh does the first part, as at the first install: it finds the
//! newest release that has this machine's files, checks what it downloads,
//! tries it, and renames it over the old files. It is built in, so an update
//! runs no script from the network.
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::private;

use crate::config::{self, Paths};
use crate::service;

const INSTALLER: &str = include_str!("../../../install.sh");
/// This program's version.
const OWN: &str = env!("CARGO_PKG_VERSION");

pub fn run(paths: &Paths) -> anyhow::Result<()> {
    // Asked now: once the file is replaced, Linux says "<path> (deleted)".
    let exe = std::env::current_exe()?.canonicalize()?;
    let manager = service::manager(&exe);
    match manager {
        "nix" => bail!(
            "Nix installed this etd ({}), so Nix updates it: run `nix flake update etd` in the flake that has it, then rebuild",
            exe.display()
        ),
        "app" => {
            bail!("this etd is a part of E.T. for Mac: update the app (https://github.com/ericsharma/et-ios/releases/latest)")
        }
        _ => {}
    }

    let tag = newest()?;
    let newest = tag.trim_start_matches('v');
    let (there, own) = (version_triple(newest).with_context(|| format!("not a version: {tag}"))?, version_triple(OWN).context(OWN)?);
    let newer = there > own;
    if newer {
        println!("etd {OWN} is here, {newest} is the newest release");
        let bin = exe.parent().context("etd is in no folder")?;
        let status = installer().env("ETD_VERSION", &tag).env("ETD_BIN", bin).env("ETD_FILES_ONLY", "1").status().context("run sh")?;
        if !status.success() {
            bail!("etd is not updated: it is still {OWN}");
        }
    } else if there == own {
        println!("etd {OWN} is the newest release");
    } else {
        // Built from source, or the package of this version was taken back.
        println!("etd {OWN} is newer than the newest release for this machine, {newest}");
    }

    let now = if newer { newest } else { OWN };
    let running = config::running_status(paths)?;
    // Also when only the files were new: an update that stopped halfway.
    let behind = running.as_ref().filter(|s| s.version != now);
    if manager == "cli" {
        if newer || behind.is_some() {
            restart(paths, &exe)
                .with_context(|| format!("etd {now} is installed, but its service is not; try `{} install`", exe.display()))?;
            println!("etd {now} runs now");
        }
        return Ok(());
    }
    // `etd install` did not set this one up, so it is not started here.
    if let Some(s) = behind {
        let other = s.exe.as_deref().map(Path::new).filter(|other| *other != exe);
        let how = match other.map(service::manager) {
            Some("nix") => "Nix updates that one".to_string(),
            Some("app") => "E.T. for Mac updates that one".to_string(),
            Some(_) => format!("it is another program: run `{} update`", s.exe.as_deref().unwrap_or("etd")),
            None => format!("stop it and start it again to run {now}"),
        };
        println!("note: the etd that runs here is {}; {how}", s.version);
    }
    Ok(())
}

fn installer() -> Command {
    let mut sh = Command::new("/bin/sh");
    // In a command that an etd runs (`ops::exec`), ETD_VERSION is that etd's
    // own version; for install.sh it is the one to install.
    sh.args(["-c", INSTALLER, "install.sh"]).env_remove("ETD_VERSION").env_remove("ETD_NEWEST").stdin(Stdio::null());
    sh
}

/// The tag of the newest release that has this machine's files.
fn newest() -> anyhow::Result<String> {
    // It says itself, on stderr, what went wrong.
    let out = installer().env("ETD_NEWEST", "1").stderr(Stdio::inherit()).output().context("run sh")?;
    if !out.status.success() {
        bail!("etd is not updated: it is still {OWN}");
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// `etd install` of the new program: it keeps the service's settings and
/// starts etd again, not the manymux node. In a session of its own, with its
/// output in a file: this command can run through the very etd that stops
/// (`etd-ssh`, the app), and ends with it. On macOS nobody would then load the
/// service again.
fn restart(paths: &Paths, exe: &Path) -> anyhow::Result<()> {
    private::make_dir(&paths.state)?;
    let file = paths.state.join("update.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&file)
        .with_context(|| format!("open {}", file.display()))?;
    let mut install = Command::new(exe);
    install.arg("install").stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        install.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    };
    let mut child = install.spawn().with_context(|| format!("run {} install", exe.display()))?;
    let mut log = std::fs::File::open(&file)?;
    loop {
        // First whether it ended, then what it wrote: so the end is shown too.
        let ended = child.try_wait()?;
        std::io::copy(&mut log, &mut std::io::stdout())?;
        match ended {
            Some(status) if status.success() => return Ok(()),
            Some(status) => bail!("{} install: {status}", exe.display()),
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `0.0.38` of `0.0.38`, `0.0.38-rc1` and `0.0.38+build`.
pub fn version_triple(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.trim().split(['-', '+']).next()?.split('.').map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_candidate_has_a_version() {
        for v in ["0.0.38", " 0.0.38\n", "0.0.38-rc1", "0.0.38+abc.1"] {
            assert_eq!(version_triple(v), Some((0, 0, 38)), "{v:?}");
        }
        assert_eq!(version_triple("0.0"), None);
        assert_eq!(version_triple(""), None);
        assert!(version_triple("0.0.100") > version_triple("0.0.53"), "by number, not by letter");
    }
}
