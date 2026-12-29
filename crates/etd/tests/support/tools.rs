//! Test support: the programs that some tests need besides cargo, `mm` and
//! `node`. A test without its program passes and tests nothing, so where they
//! are required it fails instead: in CI (`CI` is set) or with
//! `ETD_REQUIRE_TOOLS=1`. `ETD_REQUIRE_TOOLS=0` lets it skip there too.
//! Elsewhere it says `skipped: …`, and adds that line to the file that
//! `ETD_SKIPPED` names: `scripts/test.sh` lists them at the end.
#![allow(dead_code)]
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

/// Whether a missing program fails the test.
pub fn required() -> bool {
    match std::env::var("ETD_REQUIRE_TOOLS").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => std::env::var("CI").is_ok_and(|ci| !ci.is_empty() && ci != "false"),
    }
}

/// The test does not run, for `why`; where the programs are required, it fails.
pub fn skip(why: &str) {
    // libtest names the thread after the test.
    let test = std::thread::current().name().unwrap_or("?").to_owned();
    assert!(!required(), "{test}: {why}, and this run requires it (ETD_REQUIRE_TOOLS=0 lets it skip)");
    eprintln!("skipped: {why}");
    if let Some(file) = std::env::var_os("ETD_SKIPPED") {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(file).expect("ETD_SKIPPED opens");
        file.write_all(format!("{test}: {why}\n").as_bytes()).expect("ETD_SKIPPED takes a line");
    }
}

/// The real `mm` on PATH, for the manymux tests.
pub fn mm() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|d| d.join("mm")).find(|p| p.is_file());
    if found.is_none() {
        skip("no `mm` on PATH");
    }
    found
}

/// Whether PATH has this version of `node` or a later one, for the fake Pi.
/// `scripts/check-test-tools.sh` asks for the highest one named here.
pub fn node(major: u32, minor: u32) -> bool {
    let version = Command::new("node").arg("--version").output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    let version = version.unwrap_or_default();
    let mut parts = version.trim().trim_start_matches('v').split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    let there = (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (major, minor);
    if !there {
        skip(&format!("no node {major}.{minor} or later on PATH ({version:?})"));
    }
    there
}
