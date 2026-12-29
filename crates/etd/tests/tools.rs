//! Where the tests' programs are required (CI), they are all there, at the
//! versions the tests need: `scripts/check-test-tools.sh`. A workflow that
//! runs that script first fails sooner; this holds without it.
use std::process::Command;

#[path = "support/tools.rs"]
mod tools;

#[test]
fn the_programs_of_the_tests_are_there_where_required() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/check-test-tools.sh");
    let out = Command::new("bash").arg(script).output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if !out.status.success() {
        tools::skip(&said.trim().replace('\n', "; "));
    }
}
