//! This user's running processes of one program, where each runs, and the
//! files it has open: for the agents that write no pid file (reader.rs).
//! Linux: `/proc`; macOS: libproc.
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Process {
    pub pid: u32,
    pub parent: u32,
    /// Unix seconds.
    pub started: u64,
    pub cwd: PathBuf,
}

/// The processes of `program`. One that started itself again (Gemini CLI,
/// Codex's npm package) is there once: the last of them does the work.
pub(crate) fn running(program: &str) -> Vec<Process> {
    without_starters(os::processes(|args| runs(args, program)))
}

/// Every process of this user, with its parent and folder.
pub(crate) fn all() -> Vec<Process> {
    os::processes(|_| true)
}

/// Process `pid`, if it runs `program`, also when it started another one.
pub(crate) fn one(pid: u32, program: &str) -> Option<Process> {
    os::processes(|args| runs(args, program)).into_iter().find(|p| p.pid == pid)
}

/// Whether process `pid` runs `program`.
pub(crate) fn is(pid: u32, program: &str) -> bool {
    super::capture::args(pid).is_some_and(|args| runs(&args, program))
}

fn without_starters(all: Vec<Process>) -> Vec<Process> {
    let starters: Vec<u32> = all.iter().map(|p| p.parent).collect();
    all.into_iter().filter(|p| !starters.contains(&p.pid)).collect()
}

/// Scripts that are known by their package: the file has another name.
/// Pi's is `…/node_modules/@earendil-works/pi-coding-agent/dist/cli.js`
/// (Nix's package starts that one), until Pi names its process `pi`.
const PACKAGES: [(&str, &str); 1] = [("pi", "/node_modules/@earendil-works/pi-coding-agent/")];

/// Whether a process with these arguments runs `program`: itself, or as a
/// script (`node …/bin/gemini`), by the file's name only: `pipeline` and
/// `copilot` are not `pi`. Not a server of it (`codex app-server`): that one
/// has everybody's conversations.
fn runs(args: &[String], program: &str) -> bool {
    let name = |arg: &String| Path::new(arg).file_name().map(|n| n.to_string_lossy().trim_end_matches(".js").to_string());
    let Some(first) = args.first().and_then(name) else { return false };
    let at = if first == program {
        0
    } else if ["node", "bun", "deno"].contains(&first.as_str()) {
        match args.iter().skip(1).position(|arg| !arg.starts_with('-')) {
            Some(script) if name(&args[script + 1]).is_some_and(|n| n == program) => script + 1,
            Some(script) if PACKAGES.iter().any(|(of, dir)| *of == program && args[script + 1].contains(dir)) => script + 1,
            _ => return false,
        }
    } else {
        return false;
    };
    !args.get(at + 1).is_some_and(|arg| arg.ends_with("-server"))
}

/// The files that process `pid` has open.
pub(super) fn open_files(pid: u32) -> Vec<PathBuf> {
    os::open_files(pid)
}

#[cfg(not(target_os = "macos"))]
mod os {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    use super::Process;
    use crate::logbook::capture::args;

    pub fn processes(wanted: impl Fn(&[String]) -> bool) -> Vec<Process> {
        // SAFETY: both calls only read a number.
        let (me, ticks) = unsafe { (libc::geteuid(), libc::sysconf(libc::_SC_CLK_TCK).max(1) as u64) };
        let boot = boot_time().unwrap_or(0);
        let pids = fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            (entry.metadata().ok()?.uid() == me).then_some(pid)
        });
        pids.filter(|pid| args(*pid).is_some_and(|args| wanted(&args)))
            .filter_map(|pid| {
                let (parent, since_boot) = parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
                let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
                Some(Process { pid, parent, started: boot + since_boot / ticks, cwd })
            })
            .collect()
    }

    pub fn open_files(pid: u32) -> Vec<PathBuf> {
        let files = fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
        files.filter_map(|fd| fs::read_link(fd.path()).ok()).filter(|file| file.is_absolute()).collect()
    }

    fn boot_time() -> Option<u64> {
        fs::read_to_string("/proc/stat").ok()?.lines().find_map(|line| line.strip_prefix("btime "))?.trim().parse().ok()
    }

    /// The parent, and the start in clock ticks since boot. The name before
    /// them, in brackets, can have spaces and brackets of its own.
    pub fn parse_stat(stat: &str) -> Option<(u32, u64)> {
        let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
        Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::OsStr;
    use std::mem::{size_of, MaybeUninit};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    use super::Process;
    use crate::logbook::capture::args;

    /// `<sys/proc_info.h>`, what libc does not have.
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

    #[repr(C)]
    struct FileInfo {
        flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard: u32,
    }

    #[repr(C)]
    struct FilePath {
        file: FileInfo,
        path: libc::vnode_info_path,
    }

    /// `proc_pidinfo` for a struct of one size.
    fn info<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
        let mut out = MaybeUninit::<T>::zeroed();
        let size = size_of::<T>() as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes into `out`; all of
        // these C structs are valid as zeros.
        let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, flavor, 0, out.as_mut_ptr().cast(), size) };
        // SAFETY: as above.
        (got == size).then(|| unsafe { out.assume_init() })
    }

    fn path(info: &libc::vnode_info_path) -> Option<PathBuf> {
        // SAFETY: a `[[c_char; 32]; 32]` is 1024 bytes in a row.
        let bytes = unsafe { std::slice::from_raw_parts(info.vip_path.as_ptr().cast::<u8>(), size_of_val(&info.vip_path)) };
        let end = bytes.iter().position(|&b| b == 0)?;
        (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&bytes[..end])))
    }

    fn pids() -> Vec<libc::pid_t> {
        // SAFETY: no buffer: only the number of processes.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let mut pids: Vec<libc::pid_t> = vec![0; usize::try_from(count).unwrap_or(0) + 64];
        let size = (pids.len() * size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes into `pids`.
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        pids.truncate(usize::try_from(got).unwrap_or(0));
        pids
    }

    pub fn processes(wanted: impl Fn(&[String]) -> bool) -> Vec<Process> {
        // SAFETY: only reads a number.
        let me = unsafe { libc::geteuid() };
        let found = pids().into_iter().filter_map(|pid| {
            let pid = u32::try_from(pid).ok().filter(|pid| *pid > 0)?;
            let about: libc::proc_bsdinfo = info(pid, libc::PROC_PIDTBSDINFO)?;
            if about.pbi_uid != me || !args(pid).is_some_and(|args| wanted(&args)) {
                return None;
            }
            let folders: libc::proc_vnodepathinfo = info(pid, libc::PROC_PIDVNODEPATHINFO)?;
            Some(Process { pid, parent: about.pbi_ppid, started: about.pbi_start_tvsec, cwd: path(&folders.pvi_cdir)? })
        });
        found.collect()
    }

    pub fn open_files(pid: u32) -> Vec<PathBuf> {
        let pid = pid as libc::c_int;
        // SAFETY: no buffer: only the size that is needed.
        let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let count = usize::try_from(need).unwrap_or(0) / size_of::<libc::proc_fdinfo>() + 16;
        let mut files: Vec<libc::proc_fdinfo> = Vec::with_capacity(count);
        let size = (count * size_of::<libc::proc_fdinfo>()) as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes, whole structs, into
        // the capacity, and says how many bytes.
        unsafe {
            let got = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, files.as_mut_ptr().cast(), size);
            files.set_len(usize::try_from(got).unwrap_or(0) / size_of::<libc::proc_fdinfo>());
        }
        let vnodes = files.iter().filter(|file| file.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32);
        vnodes
            .filter_map(|file| {
                let mut out = MaybeUninit::<FilePath>::zeroed();
                let size = size_of::<FilePath>() as libc::c_int;
                // SAFETY: as in `info`.
                let got = unsafe { libc::proc_pidfdinfo(pid, file.proc_fd, PROC_PIDFDVNODEPATHINFO, out.as_mut_ptr().cast(), size) };
                // SAFETY: as in `info`.
                (got == size).then(|| unsafe { out.assume_init() }).and_then(|file| path(&file.path))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_by_its_name_or_as_a_script() {
        let runs = |line: &str, program: &str| runs(&line.split(' ').map(String::from).collect::<Vec<_>>(), program);
        assert!(runs("/x/bin/codex", "codex") && runs("codex resume", "codex") && runs("agy", "agy"));
        assert!(runs("node --max-old-space-size=8192 /x/bin/gemini -p hi", "gemini"));
        assert!(runs("/usr/bin/node /x/bundle/gemini.js", "gemini"));
        assert!(!runs("codex app-server", "codex") && !runs("node /x/codex.js mcp-server", "codex"));
        assert!(!runs("vim codex", "codex") && !runs("node server.js gemini", "gemini") && !runs("node", "gemini"));
    }

    #[test]
    fn pi_by_its_name_or_its_package_only() {
        let runs = |line: &str| runs(&line.split(' ').map(String::from).collect::<Vec<_>>(), "pi");
        // Pi 1.12.0 names its process `pi`; before that, `node <script>`.
        assert!(runs("pi") && runs("/usr/local/bin/pi --mode rpc") && runs("node /usr/local/bin/pi -c"));
        assert!(runs(
            "/nix/store/x-nodejs/bin/node /nix/store/y-pi-1.12.0/lib/pi/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
        ));
        for not in [
            "pipeline",
            "copilot",
            "/x/bin/copilot",
            "node /x/pipeline.js",
            "pip install pi",
            "node /x/node_modules/@github/copilot/index.js",
        ] {
            assert!(!runs(not), "{not}");
        }
        assert!(!runs("node /x/node_modules/@earendil-works/pi-coding-agent/dist/cli.js app-server"));
    }

    #[test]
    fn the_last_of_a_chain_does_the_work() {
        let process = |pid, parent| Process { pid, parent, started: 0, cwd: "/".into() };
        let left = without_starters(vec![process(10, 1), process(11, 10), process(20, 1)]);
        assert_eq!(left.iter().map(|p| p.pid).collect::<Vec<_>>(), [11, 20]);
    }

    /// Of this test's own process and a child of it, on this system.
    #[test]
    fn a_child_with_its_folder_start_and_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let before = crate::config::now_secs();
        let log = std::fs::File::create(folder.join("open.log")).unwrap();
        let mut child = std::process::Command::new("sleep").arg("61.5").current_dir(&folder).stdout(log).spawn().unwrap();
        let mine = |args: &[String]| args.len() == 2 && args[1] == "61.5";
        let started = std::time::Instant::now();
        let found = loop {
            match os::processes(mine).into_iter().find(|p| p.pid == child.id()) {
                Some(found) => break found,
                None if started.elapsed().as_secs() < 20 => std::thread::sleep(std::time::Duration::from_millis(20)),
                None => panic!("sleep is not found"),
            }
        };
        let files = open_files(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((found.parent, &found.cwd), (std::process::id(), &folder));
        assert!(found.started.abs_diff(before) <= 2, "{found:?}, now {before}");
        assert!(files.contains(&folder.join("open.log")), "{files:?}");
        assert!(open_files(child.id()).is_empty());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_process_name_with_brackets() {
        let rest = (4..=22).map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
        assert_eq!(os::parse_stat(&format!("7 (a b) (c)) S {rest}\n")), Some((4, 22)));
        assert_eq!(os::parse_stat("7 (a) S"), None);
    }
}
