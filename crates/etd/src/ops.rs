//! `Exec` and `Upload`.
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::{Response, MAX_EXEC_OUTPUT, MAX_UPLOAD};
use iroh::endpoint::RecvStream;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::group::Group;
use crate::tmux::Env;

pub const EXEC_TIMEOUT: Duration = Duration::from_secs(120);
/// From SIGTERM to SIGKILL for a script past its time: git removes its locks.
const EXEC_GRACE: Duration = Duration::from_secs(5);
/// Longest wait for more of an upload: a sender that stops must not keep
/// the temporary file.
const UPLOAD_IDLE: Duration = Duration::from_secs(60);

/// The user's home directory, from the login environment.
pub fn home(env: &Env) -> anyhow::Result<PathBuf> {
    env.get("HOME").map(PathBuf::from).or_else(dirs::home_dir).context("no home directory")
}

/// `text` as one word for sh, bash and zsh.
pub(crate) fn sh_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `/bin/sh -c` in the home directory, stderr joined to stdout, with a time limit.
pub async fn exec(env: &Env, script: &str) -> Response {
    exec_within(env, script, EXEC_TIMEOUT).await
}

async fn exec_within(env: &Env, script: &str, limit: Duration) -> Response {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!("exec 2>&1\n{script}"))
        .env_clear()
        .envs(env)
        // The running etd's version, for `etd manage` (since 0.0.38): an
        // older etd leaves it unset, and so counts as too old.
        .env("ETD_VERSION", env!("CARGO_PKG_VERSION"))
        // This etd's own program, for a script that needs the CLI on a machine
        // where it is not on the PATH (E.T. for Mac has it inside the app).
        .envs(std::env::current_exe().ok().map(|exe| ("ETD_EXE", exe)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Ok(home) = home(env) {
        cmd.current_dir(home);
    }
    let mut group = match Group::spawn(&mut cmd) {
        Ok(group) => group,
        Err(e) => return Response::Error(format!("start /bin/sh: {e}")),
    };
    let mut stdout = group.child().stdout.take().expect("piped");
    let mut output = Vec::new();
    let mut truncated = false;
    let run = async {
        let mut buf = vec![0u8; 64 * 1024];
        // Read to the end, also past the cap: a script whose output nobody
        // reads blocks, and one whose pipe is closed dies half done.
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = MAX_EXEC_OUTPUT - output.len();
                    if n > room {
                        truncated = true;
                    }
                    output.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        group.wait().await
    };
    match tokio::time::timeout(limit, run).await {
        Ok(Ok(status)) => Response::ExecResult { output, exit_code: status.code(), truncated },
        Ok(Err(e)) => Response::Error(format!("wait: {e}")),
        // Stopped with all it started: a git left running would hold
        // `.git/index.lock` (Board #263).
        Err(_) => {
            group.stop(EXEC_GRACE).await;
            let notice = format!("\netd: killed after {limit:?}\n");
            // The notice counts toward the cap: cut the output to make room.
            let keep = MAX_EXEC_OUTPUT - notice.len();
            if output.len() > keep {
                output.truncate(keep);
                truncated = true;
            }
            output.extend_from_slice(notice.as_bytes());
            Response::ExecResult { output, exit_code: None, truncated }
        }
    }
}

/// `path` as an absolute path inside `home`: absolute or `~/`, no `..`.
pub fn resolve(home: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let full = if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        bail!("path must be absolute or start with ~/");
    };
    if full.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("path must not contain ..");
    }
    if !full.starts_with(home) || full == home || full.file_name().is_none() {
        bail!("path must be a file inside {}", home.display());
    }
    Ok(full)
}

/// Reads `len` bytes from `recv` into `path`, through a temporary file.
pub async fn upload(env: &Env, path: &str, len: u64, recv: &mut RecvStream) -> Response {
    match try_upload(env, path, len, recv, UPLOAD_IDLE).await {
        Ok(path) => Response::Uploaded { path: path.display().to_string() },
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

async fn try_upload<R: AsyncRead + Unpin>(env: &Env, path: &str, len: u64, recv: &mut R, idle: Duration) -> anyhow::Result<PathBuf> {
    if len > MAX_UPLOAD {
        bail!("upload too large: {len} bytes (max {MAX_UPLOAD})");
    }
    let home = home(env)?;
    let target = resolve(&home, path)?;
    let parent = target.parent().context("no parent directory")?;
    let name = target.file_name().context("no file name")?.to_owned();
    // From here on, the checked directory with no symlinks in its path
    // (the answer keeps the path as asked).
    let parent = make_parent(&home, parent).await?;
    let real_target = parent.join(&name);
    // A new file (O_EXCL never follows a symlink), with a name no other
    // upload uses at the same time.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Without the target's name: that one may be as long as names can be.
    let tmp = parent.join(format!(".{}-{n}.etd-upload", std::process::id()));
    // A file that is replaced keeps its mode, and the new one is never wider.
    let mode = tokio::fs::symlink_metadata(&real_target).await.ok().filter(|m| m.is_file()).map(|m| m.permissions().mode() & 0o777);
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(mode.unwrap_or(0o666));
    let mut file = options.open(&tmp).await.with_context(|| format!("create {}", tmp.display()))?;
    let written = async {
        let mut left = len;
        let mut buf = vec![0u8; 64 * 1024];
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = match tokio::time::timeout(idle, recv.read(&mut buf[..want])).await {
                Ok(Ok(n)) if n > 0 => n,
                Ok(_) => bail!("stream ended after {} of {len} bytes", len - left),
                Err(_) => bail!("nothing sent for {idle:?} after {} of {len} bytes", len - left),
            };
            file.write_all(&buf[..n]).await?;
            left -= n as u64;
        }
        file.flush().await?;
        if let Some(mode) = mode {
            file.set_permissions(std::fs::Permissions::from_mode(mode)).await?;
        }
        drop(file);
        // Replaces a symlink at `target` itself, never what it points to.
        tokio::fs::rename(&tmp, &real_target).await?;
        anyhow::Ok(())
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    written.map(|()| target)
}

/// Creates `parent` (a directory inside `home`) and returns it with symlinks
/// resolved. A symlink in the path could point out of home: the part that
/// exists is checked before anything is created (`create_dir_all` follows
/// symlinks), and the whole path again after.
async fn make_parent(home: &Path, parent: &Path) -> anyhow::Result<PathBuf> {
    let real_home = tokio::fs::canonicalize(home).await?;
    let mut existing = parent;
    while tokio::fs::symlink_metadata(existing).await.is_err() {
        existing = existing.parent().context("no existing parent directory")?;
    }
    if !tokio::fs::canonicalize(existing).await?.starts_with(&real_home) {
        bail!("{} is outside {}", parent.display(), home.display());
    }
    tokio::fs::create_dir_all(parent).await.with_context(|| format!("create {}", parent.display()))?;
    let real = tokio::fs::canonicalize(parent).await?;
    if !real.starts_with(&real_home) {
        bail!("{} is outside {}", parent.display(), home.display());
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A symlink out of home is refused before any directory is made.
    #[tokio::test]
    async fn make_parent_creates_nothing_outside_home() {
        let dir = tempfile::tempdir().unwrap();
        let (home, outside) = (dir.path().join("home"), dir.path().join("outside"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, home.join("link")).unwrap();
        assert!(make_parent(&home, &home.join("link/new")).await.is_err());
        assert!(!outside.join("new").exists(), "a directory was made outside home");
        let made = make_parent(&home, &home.join("a/b")).await.unwrap();
        assert_eq!(made, home.canonicalize().unwrap().join("a/b"));
        assert!(made.is_dir());
    }

    #[tokio::test]
    async fn upload_keeps_the_mode_of_the_file_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::from([("HOME".to_string(), dir.path().display().to_string())]);
        let file = dir.path().join(".env");
        for mode in [0o600, 0o755, 0o400] {
            let _ = std::fs::remove_file(&file);
            std::fs::write(&file, "old").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            try_upload(&env, "~/.env", 3, &mut &b"new"[..], UPLOAD_IDLE).await.unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), b"new");
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, mode);
        }
        // Cut short: the old file stays, and nothing else.
        assert!(try_upload(&env, "~/.env", 9, &mut &b"cut"[..], UPLOAD_IDLE).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        // A sender that stops: the same, in time (Board #263).
        let (mut sender, mut recv) = tokio::io::duplex(64);
        sender.write_all(b"cut").await.unwrap();
        let e = try_upload(&env, "~/.env", 9, &mut recv, Duration::from_millis(200)).await.unwrap_err();
        assert!(e.to_string().starts_with("nothing sent"), "{e}");
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A script that runs too long is stopped with all it started: a git
    /// left behind would hold `.git/index.lock` (Board #263).
    #[tokio::test]
    async fn a_script_that_runs_too_long_leaves_nothing_running() {
        // A home of its own: the one of a Nix build does not exist.
        let home = tempfile::tempdir().unwrap();
        let env =
            Env::from([("PATH".to_string(), std::env::var("PATH").unwrap()), ("HOME".to_string(), home.path().display().to_string())]);
        let Response::ExecResult { output, exit_code, .. } =
            exec_within(&env, "sleep 60 & echo $!; wait", Duration::from_millis(300)).await
        else {
            panic!("no result");
        };
        let output = String::from_utf8_lossy(&output);
        assert_eq!(exit_code, None, "{output}");
        let pid: i32 = output.lines().next().unwrap().parse().unwrap();
        assert!(crate::group::testing::ends(pid).await, "sleep {pid} still runs");
    }

    #[test]
    fn resolve_keeps_paths_inside_home() {
        let home = Path::new("/home/u");
        assert_eq!(resolve(home, "~/a/b.png").unwrap(), Path::new("/home/u/a/b.png"));
        assert_eq!(resolve(home, "/home/u/x").unwrap(), Path::new("/home/u/x"));
        assert!(resolve(home, "/etc/passwd").is_err());
        assert!(resolve(home, "~/../v/x").is_err());
        assert!(resolve(home, "/home/u/../v/x").is_err());
        assert!(resolve(home, "/home/uv/x").is_err());
        assert!(resolve(home, "a/b").is_err());
        assert!(resolve(home, "~/").is_err());
    }
}
