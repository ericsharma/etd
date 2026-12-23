//! Shared by the unit tests, and by the tests in `tests/` here and in et-link
//! (they include this file with `#[path]`).
use std::path::Path;
use std::process::Command;

/// Writes an executable `sh` script `dir/name`. A child writes it; this
/// process never has it open for writing: a test on another thread that
/// starts a program at that moment would hand it the open file, and the
/// script could not run ("Text file busy").
pub fn script(dir: &Path, name: &str, body: &str) {
    let write = r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod 755 "$1""#;
    let status = Command::new("/bin/sh").args(["-c", write, "sh"]).arg(dir.join(name)).arg(body).status();
    assert!(status.unwrap().success());
}
