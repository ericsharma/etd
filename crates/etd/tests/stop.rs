//! A stop while etd starts (Board #411): a TERM before etd is online takes
//! its status and socket away too, as a TERM later does. The daemon is the
//! program, in a box of its own: home, etd files, socket, tmux.
use std::process::Stdio;
use std::time::Duration;

#[path = "support/wait.rs"]
mod wait;
use wait::until;

#[tokio::test]
async fn a_term_while_etd_starts_takes_its_files_away() {
    let dir = tempfile::tempdir().unwrap();
    let (home, etd_home, run, tmux) = (dir.path().join("home"), dir.path().join("etd"), dir.path().join("run"), dir.path().join("tmux"));
    for d in [&home, &etd_home, &run, &tmux] {
        std::fs::create_dir(d).unwrap();
        std::fs::set_permissions(d, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    }
    let (status, socket, log) = (etd_home.join("status.json"), run.join("etd.sock"), dir.path().join("etd.log"));
    let mut etd = tokio::process::Command::new(env!("CARGO_BIN_EXE_etd"))
        .arg("run")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SHELL", "/bin/sh")
        .env("HOME", &home)
        .env("ETD_HOME", &etd_home)
        .env("ETD_SOCKET", &socket)
        .env("TMUX_TMPDIR", &tmux)
        .env("ETD_LOG_FILE", &log)
        // A relay that never answers: etd waits for it the whole ONLINE_TIMEOUT
        // (15 s), and n0's come only after its first checks fail (60 s).
        .env("ETD_RELAYS", "http://127.0.0.1:9")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    until("etd writes its status and socket", async || status.exists() && socket.exists()).await;
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!text.contains("etd::server: online"), "online already, the test proves nothing: {text}");
    // SAFETY: a plain system call, to the process this test started.
    unsafe { libc::kill(etd.id().unwrap() as i32, libc::SIGTERM) };
    let ended = tokio::time::timeout(Duration::from_secs(10), etd.wait()).await.expect("etd runs on").unwrap();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(ended.success(), "etd ended with {ended}: {text}");
    assert!(text.contains("stopping"), "no stopping: {text}");
    assert!(!status.exists(), "status.json stays: {text}");
    assert!(!socket.exists(), "the socket stays: {text}");
}
