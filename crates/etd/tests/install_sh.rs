//! `install.sh`, and `etd update`, which runs it: with a `curl` that serves
//! files from a folder and a `uname` that is always Linux on x86_64.
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

#[path = "../src/testing.rs"]
mod testing;
#[path = "support/wait.rs"]
mod wait;

const TAR: &str = "etd-v9.9.9-x86_64-unknown-linux-gnu.tar.gz";
/// All that install.sh may use besides `curl`, `uname`, `ldd` and `sha256sum`.
const TOOLS: [&str; 12] = ["sh", "sed", "head", "cut", "grep", "mktemp", "mkdir", "tar", "gzip", "mv", "rm", "cat"];

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    /// With the release v9.9.9 to download.
    fn new() -> Self {
        let m = Self { dir: tempfile::tempdir().unwrap() };
        for name in ["bin", "www", "pack", "home/.local/bin"] {
            std::fs::create_dir_all(m.at(name)).unwrap();
        }
        let path = std::env::var_os("PATH").unwrap();
        let find = |tool: &str| std::env::split_paths(&path).map(|d| d.join(tool)).find(|p| p.is_file());
        for tool in TOOLS {
            std::os::unix::fs::symlink(find(tool).unwrap_or_else(|| panic!("no {tool}")), m.at("bin").join(tool)).unwrap();
        }
        // One of them is on every machine that runs the tests.
        for tool in ["sha256sum", "shasum"] {
            if let Some(real) = find(tool) {
                testing::script(&m.at("bin"), tool, &format!("exec '{}' \"$@\"", real.display()));
            }
        }
        m.stub("uname", r#"[ "$1" = -s ] && echo Linux || echo x86_64"#);
        m.stub("ldd", "echo 'ldd (GNU libc) 2.40'");
        m.stub(
            "curl",
            r#"echo "$*" >> "$DIR/curl.log"
out=; url=
while [ $# -gt 0 ]; do
  case $1 in -o) out=$2; shift ;; https://*) url=$1 ;; esac
  shift
done
[ -f "$DIR/www/${url##*/}" ] || exit 22
if [ -n "$out" ]; then cat "$DIR/www/${url##*/}" > "$out"; else cat "$DIR/www/${url##*/}"; fi"#,
        );
        m.release(r#"[ "$1" = --help ] || echo "etd $*" >> "$DIR/etd.log""#);
        m
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn stub(&self, name: &str, body: &str) {
        testing::script(&self.at("bin"), name, body);
    }

    /// Serves a release with this `etd`.
    fn release(&self, etd: &str) {
        testing::script(&self.at("pack"), "etd", etd);
        testing::script(&self.at("pack"), "etd-ssh", "echo new");
        let mut tar = Command::new("tar");
        tar.arg("-czf").arg(self.at("www").join(TAR)).arg("-C").arg(self.at("pack")).args(["etd", "etd-ssh"]);
        assert!(tar.status().unwrap().success());
        let sum = data_encoding::HEXLOWER.encode(&Sha256::digest(std::fs::read(self.at("www").join(TAR)).unwrap()));
        self.serve(&format!("{TAR}.sha256"), &format!("{sum}  {TAR}\n"));
        self.newest(&[("v9.9.9", "x86_64-unknown-linux-gnu")]);
    }

    /// GitHub's list of releases, the newest first: each a tag and the one
    /// platform that it has a file for.
    fn newest(&self, releases: &[(&str, &str)]) {
        let list = releases.iter().map(|(tag, target)| {
            let url = format!("https://github.com/ericsharma/etd/releases/download/{tag}/etd-{tag}-{target}.tar.gz");
            format!("  \"tag_name\": \"{tag}\",\n  \"browser_download_url\": \"{url}\"\n  \"browser_download_url\": \"{url}.sha256\"\n")
        });
        self.serve("releases?per_page=10", &list.collect::<String>());
    }

    fn serve(&self, name: &str, text: &str) {
        std::fs::write(self.at("www").join(name), text).unwrap();
    }

    fn install(&self, version: Option<&str>) -> Output {
        self.install_with(version, &[])
    }

    fn install_with(&self, version: Option<&str>, env: &[(&str, &str)]) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
        let mut cmd = Command::new(self.at("bin/sh"));
        cmd.arg(script).env_clear().env("PATH", self.at("bin")).env("HOME", self.at("home")).env("DIR", self.dir.path());
        cmd.env("TMPDIR", self.dir.path()).envs(version.map(|v| ("ETD_VERSION", v))).envs(env.iter().copied()).output().unwrap()
    }

    /// It fails with a text that has `why`, and the old etd stays.
    fn refuses(&self, version: Option<&str>, why: &str) {
        let old = self.at("home/.local/bin/etd");
        std::fs::write(&old, "old").unwrap();
        let out = self.install(version);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success() && err.contains(why), "expected {why:?}: {err}");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
        self.nothing_left();
    }

    /// No temporary folder, in `$TMPDIR` or beside etd.
    fn nothing_left(&self) {
        for (dir, prefix) in [(self.at("home/.local/bin"), None), (self.dir.path().to_path_buf(), Some("tmp."))] {
            for entry in std::fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                assert!(!name.starts_with(".etd-new") && prefix.is_none_or(|p| !name.starts_with(p)), "left behind: {name}");
            }
        }
    }
}

#[test]
fn installs_the_newest_release_over_the_old_one() {
    let m = Machine::new();
    let etd = m.at("home/.local/bin/etd");
    std::fs::write(&etd, "old").unwrap();
    let old = std::fs::metadata(&etd).unwrap().ino();
    let _running = std::fs::File::open(&etd).unwrap();
    let out = m.install(None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_ne!(std::fs::metadata(&etd).unwrap().ino(), old, "a new file, not new bytes in the one that runs");
    assert!(std::fs::read_to_string(m.at("home/.local/bin/etd-ssh")).unwrap().contains("echo new"));
    assert_eq!(std::fs::read_to_string(m.at("etd.log")).unwrap(), "etd install\n");
    let calls = std::fs::read_to_string(m.at("curl.log")).unwrap();
    assert!(calls.lines().count() == 3 && calls.lines().all(|l| l.starts_with("--proto =https --tlsv1.2 ")), "{calls}");
    m.nothing_left();
}

/// The release smoke test (scripts/release-smoke) puts the files in place
/// and starts etd by itself, in its own folders.
#[test]
fn files_only_does_not_run_etd_install() {
    let m = Machine::new();
    let out = m.install_with(None, &[("ETD_FILES_ONLY", "1")]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("installed v9.9.9 to"));
    assert!(std::fs::read_to_string(m.at("home/.local/bin/etd-ssh")).unwrap().contains("echo new"));
    assert!(!m.at("etd.log").exists(), "it ran etd install");
    m.nothing_left();
}

#[test]
fn a_version_is_only_a_version() {
    let m = Machine::new();
    for bad in ["../../evil/v1", "v1/../x", "v1 -o /x", "v1\nx", "latest", "9.9.9", "v", "-K/x"] {
        m.refuses(Some(bad), "not a version");
    }
    assert!(!m.at("curl.log").exists(), "nothing is downloaded for it");
    for bad in ["latest", "v1 -o x", "v1;x"] {
        m.newest(&[(bad, "x86_64-unknown-linux-gnu")]);
        m.refuses(None, "not a version");
    }
    m.newest(&[("v1/../../x", "x86_64-unknown-linux-gnu")]);
    m.refuses(None, "cannot find the newest release");
    m.serve("releases?per_page=10", "{}\n");
    m.refuses(None, "cannot find the newest release");
}

/// A release's files come one by one (release.yml).
#[test]
fn a_release_without_a_file_for_this_machine_is_skipped() {
    let m = Machine::new();
    let older = ("v9.9.9", "x86_64-unknown-linux-gnu");
    m.newest(&[("v9.9.11", "aarch64-apple-darwin"), ("v9.9.10", "aarch64-unknown-linux-gnu"), older, ("v9.9.8", older.1)]);
    let out = m.install(None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("installed v9.9.9 to"));
    m.newest(&[("v9.9.11", "aarch64-apple-darwin")]);
    m.refuses(None, "cannot find the newest release");
}

#[test]
fn only_the_file_that_was_released_is_installed() {
    let m = Machine::new();
    let sum = std::fs::read_to_string(m.at("www").join(format!("{TAR}.sha256"))).unwrap();
    m.serve(&format!("{TAR}.sha256"), &sum.replace("v9.9.9", "v9.9.8"));
    m.refuses(Some("v9.9.9"), "is for another file");
    m.serve(&format!("{TAR}.sha256"), &format!("{}  {TAR}\n", "0".repeat(64)));
    m.refuses(Some("v9.9.9"), "checksum mismatch");
    m.serve(&format!("{TAR}.sha256"), "");
    m.refuses(Some("v9.9.9"), "is empty");
    m.refuses(Some("v9.9.8"), "cannot download");
    // The right file, but it does not start here.
    m.release("exit 1");
    m.refuses(Some("v9.9.9"), "does not run on this machine");
    assert!(!m.at("etd.log").exists());
}

#[test]
fn says_what_the_machine_lacks() {
    let m = Machine::new();
    for tool in ["sha256sum", "shasum"] {
        let _ = std::fs::remove_file(m.at("bin").join(tool));
    }
    m.refuses(Some("v9.9.9"), "neither sha256sum nor shasum");
    m.stub("ldd", "echo 'musl libc (x86_64)' >&2; exit 1");
    m.refuses(Some("v9.9.9"), "musl");
}

/// A machine whose etd is this build, for `etd update`.
impl Machine {
    /// Puts this build's etd at `path`. A child writes it, as `testing::script` says.
    fn own_etd(&self, path: &str) -> PathBuf {
        let etd = self.dir.path().canonicalize().unwrap().join(path);
        std::fs::create_dir_all(etd.parent().unwrap()).unwrap();
        assert!(Command::new("cp").arg(env!("CARGO_BIN_EXE_etd")).arg(&etd).status().unwrap().success());
        etd
    }

    /// The service that `etd install` would have written for `etd`.
    fn service(&self, etd: &Path) {
        let agents = self.at("home/Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        let program = etd.display();
        let plist = format!("<!-- Installed by etd install --><key>ProgramArguments</key><array><string>{program}</string></array>");
        std::fs::write(agents.join("xyz.ericsharma.etd.plist"), plist).unwrap();
    }

    /// An etd of version 0.0.1 runs here: this test's process stands for it.
    fn running(&self) {
        let key = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let status = serde_json::json!({
            "pid": std::process::id(), "version": "0.0.1", "host_name": "m", "addr": iroh::EndpointAddr::new(key),
            "tmux": "", "connected": [], "updated": 0,
        });
        let paths = etd::config::Paths::at(self.at("etd-home"));
        std::fs::create_dir_all(&paths.state).unwrap();
        std::fs::write(paths.status(), status.to_string()).unwrap();
    }

    fn update_command(&self, etd: &Path) -> Command {
        let mut cmd = Command::new(etd);
        cmd.arg("update").env_clear().env("PATH", self.at("bin")).env("HOME", self.at("home")).env("DIR", self.dir.path());
        // An etd that runs this command sets its own version (`ops::exec`).
        cmd.env("TMPDIR", self.dir.path()).env("ETD_HOME", self.at("etd-home")).env("ETD_VERSION", OWN);
        cmd
    }

    /// `etd update`: whether it worked, and all it said.
    fn update(&self, etd: &Path) -> (bool, String) {
        let out = self.update_command(etd).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
    }

    fn calls(&self) -> usize {
        std::fs::read_to_string(self.at("curl.log")).unwrap_or_default().lines().count()
    }
}

const OWN: &str = env!("CARGO_PKG_VERSION");

#[test]
fn update_installs_the_newest_release_and_starts_the_service_again() {
    let m = Machine::new();
    m.release(r#"[ "$1" = --help ] || { echo "etd $*" >> "$DIR/etd.log"; echo "the new etd: $*"; }"#);
    let etd = m.own_etd("home/.local/bin/etd");
    m.service(&etd);
    let (ok, said) = m.update(&etd);
    assert!(ok, "{said}");
    for line in [&format!("etd {OWN} is here, 9.9.9 is the newest release"), "the new etd: install", "etd 9.9.9 runs now"] {
        assert!(said.contains(line), "no {line:?}: {said}");
    }
    assert!(std::fs::read_to_string(&etd).unwrap().contains("the new etd"), "a script now, not this build");
    assert!(std::fs::read_to_string(m.at("home/.local/bin/etd-ssh")).unwrap().contains("echo new"));
    assert_eq!(std::fs::read_to_string(m.at("etd.log")).unwrap(), "etd install\n");
    m.nothing_left();
}

/// Without the service of `etd install`, nobody asked etd for one.
#[test]
fn update_starts_no_service_where_there_is_none() {
    let m = Machine::new();
    let etd = m.own_etd("tools/etd");
    m.running();
    let (ok, said) = m.update(&etd);
    assert!(ok && said.contains("installed v9.9.9 to"), "{said}");
    assert!(said.contains("the etd that runs here is 0.0.1; stop it and start it again to run 9.9.9"), "{said}");
    assert!(std::fs::metadata(&etd).unwrap().len() < 1000, "replaced where it was");
    assert!(!m.at("etd.log").exists(), "it ran etd install");
}

#[test]
fn update_never_goes_back_and_does_nothing_twice() {
    let m = Machine::new();
    let etd = m.own_etd("home/.local/bin/etd");
    m.service(&etd);
    let size = std::fs::metadata(&etd).unwrap().len();
    for (tag, why) in [(format!("v{OWN}"), "is the newest release"), ("v0.0.1".into(), "is newer than the newest release")] {
        m.newest(&[(&tag, "x86_64-unknown-linux-gnu")]);
        let before = m.calls();
        let (ok, said) = m.update(&etd);
        assert!(ok && said.contains(why), "{said}");
        assert_eq!(m.calls(), before + 1, "only the list of releases");
    }
    assert_eq!(std::fs::metadata(&etd).unwrap().len(), size);

    // The files are new, but the etd that runs is not: an update that stopped
    // between the two. This build's `etd install` stops at once without etd-ssh.
    m.running();
    let (ok, said) = m.update(&etd);
    assert!(!ok && said.contains("etd-ssh is missing") && said.contains("its service is not"), "{said}");
}

#[test]
fn a_failed_update_leaves_the_old_etd() {
    let m = Machine::new();
    let etd = m.own_etd("home/.local/bin/etd");
    m.service(&etd);
    let size = std::fs::metadata(&etd).unwrap().len();
    m.serve(&format!("{TAR}.sha256"), &format!("{}  {TAR}\n", "0".repeat(64)));
    let (ok, said) = m.update(&etd);
    assert!(!ok && said.contains("checksum mismatch") && said.contains(&format!("it is still {OWN}")), "{said}");
    m.serve("releases?per_page=10", "{}\n");
    let (ok, said) = m.update(&etd);
    assert!(!ok && said.contains("cannot find the newest release") && said.contains("is not updated"), "{said}");
    assert_eq!(std::fs::metadata(&etd).unwrap().len(), size);
    assert!(!m.at("etd.log").exists());
    m.nothing_left();
}

#[test]
fn update_leaves_the_etd_of_the_app_alone() {
    let m = Machine::new();
    let etd = m.own_etd("E.T..app/Contents/MacOS/etd");
    let (ok, said) = m.update(&etd);
    assert!(!ok && said.contains("update the app"), "{said}");
    assert_eq!(m.calls(), 0);
}

/// `etd update` through `etd-ssh` or the app is a child of the etd that it
/// stops, and that etd kills the command's group. The restart must go on: on
/// macOS it stops the service first, and nobody else starts it again.
#[tokio::test]
async fn the_restart_outlives_the_connection_that_asked() {
    let m = Machine::new();
    let body = r#"[ "$1" = --help ] && exit
echo started > "$DIR/started"
read -r _ < "$DIR/gone"
echo "still here"
echo done > "$DIR/done""#;
    m.release(body);
    // The new `etd install` waits until somebody writes there.
    assert!(Command::new("mkfifo").arg(m.at("gone")).status().unwrap().success());
    let etd = m.own_etd("home/.local/bin/etd");
    m.service(&etd);
    let mut update = m.update_command(&etd).process_group(0).stdout(std::process::Stdio::piped()).spawn().unwrap();
    wait::until("the restart began", async || m.at("started").exists()).await;
    // SAFETY: a plain system call, on the group made above, not yet reaped.
    assert_eq!(unsafe { libc::killpg(update.id() as libc::pid_t, libc::SIGKILL) }, 0);
    assert!(!update.wait().unwrap().success());
    // Read too, and open to the end: so this waits for no reader.
    let mut gone = std::fs::File::options().read(true).write(true).open(m.at("gone")).unwrap();
    gone.write_all(b"\n").unwrap();
    wait::until("the restart ended", async || m.at("done").exists()).await;
}
