//! The commit etd was built from (Board #394). Two builds of one version, such
//! as 880204c and 4e5f61d (both 0.0.51), differ here: `etd version --json`
//! says it for this program, `etd status --json` for the running daemon
//! (docs/ARCHITECTURE.md, "Build identity"). It names a build, not what the
//! build can do.
//!
//! `build.rs` includes this file, so it uses std only.
use std::path::{Path, PathBuf};
use std::process::Command;

/// Appended to the commit when the files that cargo builds differ from it,
/// as Nix writes `self.dirtyRev`.
pub const DIRTY: &str = "-dirty";

/// What cargo builds: the same files as the flake's `src`. Changes elsewhere
/// (docs, the app) do not make a build dirty.
pub const SOURCES: [&str; 4] = ["Cargo.toml", "Cargo.lock", "crates", "install.sh"];

/// This program's revision, set by build.rs. None: built without git and
/// without `$ETD_REVISION` (a source archive), or by an etd before #394.
pub fn this() -> Option<&'static str> {
    option_env!("ETD_BUILD_REVISION").filter(|r| !r.is_empty())
}

/// `$ETD_REVISION` if it is set (Nix, or a build from a folder without
/// .git), else the commit of the git checkout whose top is `root`, with
/// `DIRTY` when `SOURCES` have changes. None: neither. The same tree gives
/// the same answer: no time and no machine goes into it.
pub fn find(root: &Path, env: Option<&str>) -> Option<String> {
    if let Some(given) = env.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(given.to_string());
    }
    // Only a checkout of etd itself: a source archive unpacked inside
    // another repository would take that one's commit.
    let top = git(root, &["rev-parse", "--show-toplevel"])?;
    if Path::new(&top).canonicalize().ok()? != root.canonicalize().ok()? {
        return None;
    }
    let commit = git(root, &["rev-parse", "--verify", "HEAD"])?;
    let mut status = vec!["status", "--porcelain", "--untracked-files=no", "--"];
    status.extend(SOURCES);
    let dirty = !git(root, &status)?.is_empty();
    Some(if dirty { format!("{commit}{DIRTY}") } else { commit })
}

/// The files whose change can change `find`'s answer, for build.rs's
/// `rerun-if-changed`: HEAD, the branch it is on, the index, and `SOURCES`.
/// Empty when `root` is no git checkout.
pub fn inputs(root: &Path) -> Vec<PathBuf> {
    let Some(head) = git(root, &["rev-parse", "--git-path", "HEAD"]) else {
        return Vec::new();
    };
    let mut paths = vec![head];
    paths.extend(git(root, &["rev-parse", "--git-path", "index"]));
    paths.extend(git(root, &["rev-parse", "--git-path", "packed-refs"]));
    if let Some(branch) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
        paths.extend(git(root, &["rev-parse", "--git-path", &branch]));
    }
    // `--git-path` answers relative to `root` when the .git folder is there.
    let mut paths: Vec<PathBuf> = paths.into_iter().map(|p| root.join(p)).collect();
    paths.extend(SOURCES.iter().map(|s| root.join(s)));
    // Cargo runs the build script each time for a file that does not exist
    // (no packed-refs yet; a branch only in packed-refs).
    paths.retain(|p| p.exists());
    paths
}

/// `git -C root <args>`: its output, trimmed, on success. Not the variables
/// of a git hook that runs cargo: they point at another index. No optional
/// locks: `git status` would else rewrite the index, which build.rs watches.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn head(dir: &Path) -> String {
        git(dir, &["rev-parse", "HEAD"]).unwrap()
    }

    /// A checkout of version 0.0.51 with one commit.
    fn checkout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/etd/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace.package]\nversion = \"0.0.51\"\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();
        std::fs::write(root.join("crates/etd/src/lib.rs"), "// 880204c\n").unwrap();
        run(root, &["init", "-q"]);
        run(root, &["add", "-A"]);
        run(root, &["commit", "-q", "-m", "first"]);
        dir
    }

    #[test]
    fn two_commits_of_one_version_differ_and_the_same_tree_says_the_same() {
        let dir = checkout();
        let root = dir.path();
        let first = find(root, None).expect("a revision");
        assert_eq!(first, head(root));
        assert_eq!(find(root, None).as_deref(), Some(first.as_str()), "built again unchanged");

        std::fs::write(root.join("crates/etd/src/lib.rs"), "// 4e5f61d: managed Pi\n").unwrap();
        run(root, &["commit", "-q", "-am", "second"]);
        let second = find(root, None).unwrap();
        assert!(std::fs::read_to_string(root.join("Cargo.toml")).unwrap().contains("0.0.51"), "the same version");
        assert_ne!(first, second);
        assert_eq!(second, head(root));

        // Back to the first commit: the first answer again.
        run(root, &["checkout", "-q", "--detach", &first]);
        assert_eq!(find(root, None), Some(first));
    }

    #[test]
    fn changes_to_what_cargo_builds_are_dirty_others_are_not() {
        let dir = checkout();
        let root = dir.path();
        let commit = head(root);
        std::fs::write(root.join("README.md"), "not built\n").unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/x.md"), "untracked\n").unwrap();
        assert_eq!(find(root, None), Some(commit.clone()), "untracked and outside the sources");
        run(root, &["add", "README.md"]);
        assert_eq!(find(root, None), Some(commit.clone()), "staged outside the sources");

        std::fs::write(root.join("crates/etd/src/new.rs"), "").unwrap();
        assert_eq!(find(root, None), Some(commit.clone()), "a new file nobody added");
        std::fs::write(root.join("crates/etd/src/lib.rs"), "// edited\n").unwrap();
        assert_eq!(find(root, None), Some(format!("{commit}-dirty")));
        run(root, &["checkout", "-q", "--", "crates"]);
        std::fs::write(root.join("Cargo.lock"), "# edited\n").unwrap();
        assert_eq!(find(root, None), Some(format!("{commit}-dirty")));
    }

    #[test]
    fn without_git_only_the_variable_names_a_revision() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(find(dir.path(), None), None, "a source archive");
        assert_eq!(find(dir.path(), Some("")), None, "set but empty");
        assert_eq!(find(dir.path(), Some(" 4e5f61d\n")).as_deref(), Some("4e5f61d"));
        assert!(inputs(dir.path()).is_empty());
    }

    #[test]
    fn the_variable_wins_over_git() {
        let dir = checkout();
        assert_eq!(find(dir.path(), Some("abc-dirty")).as_deref(), Some("abc-dirty"));
    }

    #[test]
    fn a_folder_inside_another_checkout_has_none() {
        let dir = checkout();
        let unpacked = dir.path().join("vendor/etd-0.0.51");
        std::fs::create_dir_all(&unpacked).unwrap();
        assert_eq!(find(&unpacked, None), None);
    }

    /// E.T. builds etd in its submodule `Vendor/etd`
    /// (et-ios scripts/build-etd-mac.sh): the submodule's commit.
    #[test]
    fn a_submodule_has_its_own_commit() {
        let etd = checkout();
        let app = tempfile::tempdir().unwrap();
        run(app.path(), &["init", "-q"]);
        let url = etd.path().display().to_string();
        run(app.path(), &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "Vendor/etd"]);
        run(app.path(), &["commit", "-q", "-m", "vendor etd"]);
        let vendored = app.path().join("Vendor/etd");
        assert!(vendored.join(".git").is_file(), "a submodule's .git is a file");
        assert_eq!(find(&vendored, None), Some(head(etd.path())));
        assert!(inputs(&vendored).iter().any(|p| p.ends_with("HEAD")), "{:?}", inputs(&vendored));
    }

    #[test]
    fn the_inputs_are_the_files_git_changes_on_a_commit() {
        let dir = checkout();
        let root = dir.path().canonicalize().unwrap();
        let inputs: Vec<PathBuf> = inputs(&root).into_iter().map(|p| p.canonicalize().unwrap_or(p)).collect();
        let git_dir = root.join(".git");
        for path in [git_dir.join("HEAD"), git_dir.join("index"), root.join("Cargo.toml"), root.join("Cargo.lock"), root.join("crates")] {
            assert!(inputs.contains(&path), "{} in {inputs:?}", path.display());
        }
        let branch = git(&root, &["symbolic-ref", "HEAD"]).unwrap();
        assert!(inputs.contains(&git_dir.join(&branch)), "the branch {branch} in {inputs:?}");
    }
}
