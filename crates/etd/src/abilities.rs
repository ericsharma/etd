//! Probes what this machine can do (Board #118): OS, CPU, cores, memory,
//! Xcode (version), iOS simulator, GPU (name and memory), Docker or Podman,
//! and Nix. Every external check has a time limit; `capacity.rs` calls this
//! once an hour and sends the result to the Board.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use et_proto::abilities::{Abilities, Gpu};
use tokio::process::Command;

use crate::group::{run_with_group_timeout, GRACE};
use crate::tmux::Env;

/// Maximum time any single external check may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Checks what this machine can do right now.
pub async fn probe(env: &Env) -> Abilities {
    probe_with(env, PROBE_TIMEOUT).await
}

/// `probe` with a caller-chosen per-check timeout (for tests).
pub async fn probe_with(env: &Env, limit: Duration) -> Abilities {
    let os = std::env::consts::OS.to_string();
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
    .to_string();
    let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(0);

    let (memory_mb, xcode, ios_simulator, gpu, docker, podman, nix) = tokio::join!(
        probe_memory_mb(env, limit),
        probe_xcode(env, limit),
        probe_ios_simulator(env, limit),
        probe_gpu(env, limit),
        probe_docker(env, limit),
        probe_podman(env, limit),
        probe_nix(env, limit),
    );

    Abilities { os, cpu, cores, memory_mb, xcode, ios_simulator, gpu, docker, podman, nix, checked: crate::config::now_secs() }
}

/// `program` in the login `PATH`.
pub(crate) fn find(program: &str, env: &Env) -> Option<PathBuf> {
    let path = env.get("PATH")?;
    std::env::split_paths(path).map(|dir| dir.join(program)).find(|p| executable(p))
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Runs `program` with `args` in `env` up to `limit`; stdout on exit 0.
async fn run(program: &str, args: &[&str], env: &Env, limit: Duration) -> Option<String> {
    let path = find(program, env)?;
    let mut cmd = Command::new(path);
    cmd.args(args).env_clear().envs(env).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let out = run_with_group_timeout(&mut cmd, limit, GRACE).await.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn probe_memory_mb(env: &Env, limit: Duration) -> u64 {
    #[cfg(target_os = "linux")]
    {
        let _ = (env, limit);
        std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| parse_meminfo(&s)).unwrap_or(0)
    }
    #[cfg(target_os = "macos")]
    {
        run("sysctl", &["-n", "hw.memsize"], env, limit).await.and_then(|s| parse_sysctl_bytes(&s)).unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (env, limit);
        0
    }
}

async fn probe_xcode(env: &Env, limit: Duration) -> Option<String> {
    let out = run("xcodebuild", &["-version"], env, limit).await?;
    parse_xcode_version(&out)
}

async fn probe_ios_simulator(env: &Env, limit: Duration) -> bool {
    let Some(out) = run("xcrun", &["simctl", "list", "runtimes", "-j"], env, limit).await else {
        return false;
    };
    parse_simctl_runtimes(&out)
}

async fn probe_gpu(env: &Env, limit: Duration) -> Vec<Gpu> {
    if let Some(out) = run("nvidia-smi", &["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"], env, limit).await {
        let gpus = parse_nvidia_smi(&out);
        if !gpus.is_empty() {
            return gpus;
        }
    }
    if let Some(out) = run("system_profiler", &["SPDisplaysDataType", "-json"], env, limit).await {
        let gpus = parse_system_profiler_gpu(&out);
        if !gpus.is_empty() {
            return gpus;
        }
    }
    if let Some(out) = run("rocm-smi", &["--showproductname", "--showmeminfo", "vram", "--json"], env, limit).await {
        let gpus = parse_rocm_smi(&out);
        if !gpus.is_empty() {
            return gpus;
        }
    }
    #[cfg(target_os = "linux")]
    {
        probe_drm_gpus(Path::new("/sys/class/drm"), env, limit).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        vec![]
    }
}

async fn probe_docker(env: &Env, limit: Duration) -> bool {
    let Some(ver) = run("docker", &["--version"], env, limit).await else {
        return false;
    };
    // NixOS dockerCompat wraps podman as `docker`: report it as podman, not both.
    if ver.to_ascii_lowercase().contains("podman") {
        return false;
    }
    run("docker", &["info", "--format", "{{.ServerVersion}}"], env, limit).await.is_some()
}

async fn probe_podman(env: &Env, limit: Duration) -> bool {
    run("podman", &["--version"], env, limit).await.is_some()
}

async fn probe_nix(env: &Env, limit: Duration) -> bool {
    run("nix", &["--version"], env, limit).await.is_some()
}

/// Parses Linux `/proc/meminfo` (`MemTotal: 29669452 kB`) into MiB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

/// Parses macOS `sysctl -n hw.memsize` (bytes) into MiB.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_sysctl_bytes(text: &str) -> Option<u64> {
    let bytes: u64 = text.trim().parse().ok()?;
    Some(bytes / (1024 * 1024))
}

/// Parses `xcodebuild -version` (`Xcode 26.6\nBuild version ...`).
pub(crate) fn parse_xcode_version(text: &str) -> Option<String> {
    let line = text.lines().find(|l| l.trim_start().starts_with("Xcode "))?;
    let ver = line.trim_start().strip_prefix("Xcode ")?.split_whitespace().next()?;
    (!ver.is_empty()).then(|| ver.to_string())
}

/// Parses `xcrun simctl list runtimes -j`: true when an available iOS runtime exists.
pub(crate) fn parse_simctl_runtimes(json: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return false };
    let Some(runtimes) = v.get("runtimes").and_then(|r| r.as_array()) else { return false };
    runtimes.iter().any(|r| {
        let available = r
            .get("isAvailable")
            .and_then(|b| b.as_bool())
            .unwrap_or_else(|| r.get("availability").and_then(|a| a.as_str()) == Some("(available)"));
        if !available {
            return false;
        }
        let platform = r.get("platform").and_then(|p| p.as_str()).unwrap_or("");
        let name = r.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let id = r.get("identifier").and_then(|i| i.as_str()).unwrap_or("");
        platform.eq_ignore_ascii_case("iOS") || name.starts_with("iOS ") || id.contains(".iOS-")
    })
}

/// Parses `nvidia-smi --query-gpu=name,memory.total --format=csv,noheader,nounits`.
pub(crate) fn parse_nvidia_smi(text: &str) -> Vec<Gpu> {
    text.lines()
        .filter_map(|line| {
            let (name, mem) = line.split_once(',')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            let memory_mb = mem.trim().parse::<f64>().ok().map(|m| m.round() as u32).unwrap_or(0);
            Some(Gpu { name: name.to_string(), memory_mb })
        })
        .collect()
}

/// Parses macOS `system_profiler SPDisplaysDataType -json`.
pub(crate) fn parse_system_profiler_gpu(json: &str) -> Vec<Gpu> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return vec![] };
    let Some(items) = v.get("SPDisplaysDataType").and_then(|d| d.as_array()) else { return vec![] };
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("sppci_model").or_else(|| item.get("_name")).and_then(|s| s.as_str())?.trim();
            if name.is_empty() || name.to_ascii_lowercase().contains("paravirtual") {
                return None;
            }
            let memory_mb = item
                .get("spdisplays_vram")
                .or_else(|| item.get("spdisplays_vram_shared"))
                .and_then(|s| s.as_str())
                .and_then(parse_vram_str)
                .unwrap_or(0);
            Some(Gpu { name: name.to_string(), memory_mb })
        })
        .collect()
}

/// Parses strings like `"8 GB"`, `"1536 MB"`, `"24576 MiB"` into MiB.
fn parse_vram_str(s: &str) -> Option<u32> {
    let mut parts = s.split_whitespace();
    let num: f64 = parts.next()?.parse().ok()?;
    let unit = parts.next().unwrap_or("MB").to_ascii_uppercase();
    let mb = match unit.as_str() {
        "GB" | "GIB" => num * 1024.0,
        "MB" | "MIB" => num,
        _ => return None,
    };
    Some(mb.round() as u32)
}

/// Parses `rocm-smi --showproductname --showmeminfo vram --json`.
pub(crate) fn parse_rocm_smi(json: &str) -> Vec<Gpu> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(json) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (key, card) in map {
        if !key.starts_with("card") {
            continue;
        }
        let Some(obj) = card.as_object() else { continue };
        let name = obj
            .get("Card Series")
            .or_else(|| obj.get("Card model"))
            .or_else(|| obj.get("Product Name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("AMD GPU");
        let bytes = obj
            .get("VRAM Total Memory (B)")
            .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()))
            .unwrap_or(0);
        let memory_mb = (bytes / (1024 * 1024)) as u32;
        out.push(Gpu { name: name.to_string(), memory_mb });
    }
    out
}

/// Parses `lspci -s <slot> -mm` (quoted fields: slot, class, vendor, device, ...).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_lspci_mm(line: &str) -> Option<String> {
    let mut fields = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('"') {
            let end = after.find('"')?;
            fields.push(&after[..end]);
            rest = after[end + 1..].trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            fields.push(&rest[..end]);
            rest = rest[end..].trim_start();
        }
    }
    let device = fields.get(3)?.trim();
    (!device.is_empty()).then(|| device.to_string())
}

/// Reads Linux `/sys/class/drm/card*/device` for real GPU vendors (NVIDIA, AMD, Intel).
/// Virtual adapters (QEMU/Bochs, Virtio, VMware, ASPEED, Matrox) are skipped.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) async fn probe_drm_gpus(drm_dir: &Path, env: &Env, limit: Duration) -> Vec<Gpu> {
    let Ok(entries) = std::fs::read_dir(drm_dir) else { return vec![] };
    let mut cards: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        })
        .map(|e| e.path().join("device"))
        .collect();
    cards.sort();
    let mut gpus = Vec::new();
    for dev in cards {
        let vendor = std::fs::read_to_string(dev.join("vendor")).ok().map(|s| s.trim().to_ascii_lowercase());
        let fallback_name = match vendor.as_deref() {
            Some("0x10de") => "NVIDIA GPU",
            Some("0x1002") => "AMD GPU",
            Some("0x8086") => "Intel GPU",
            _ => continue,
        };
        let memory_mb = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|b| (b / (1024 * 1024)) as u32)
            .unwrap_or(0);
        let slot = std::fs::read_to_string(dev.join("uevent"))
            .ok()
            .and_then(|u| u.lines().find_map(|l| l.strip_prefix("PCI_SLOT_NAME=")).map(|s| s.trim().to_string()));
        let lspci_name = match slot.as_deref() {
            Some(slot) => run("lspci", &["-s", slot, "-mm"], env, limit).await.and_then(|out| parse_lspci_mm(&out)),
            None => None,
        };
        let name = lspci_name
            .or_else(|| std::fs::read_to_string(dev.join("product_name")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| fallback_name.to_string());
        gpus.push(Gpu { name, memory_mb });
    }
    gpus
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::script;

    #[test]
    fn parsers_read_tool_outputs() {
        assert_eq!(parse_meminfo("MemTotal:       29669452 kB\nMemFree: 1 kB\n"), Some(28974));
        assert_eq!(parse_sysctl_bytes("17179869184\n"), Some(16384));
        assert_eq!(parse_xcode_version("Xcode 26.6\nBuild version 17A123\n"), Some("26.6".into()));
        assert_eq!(parse_xcode_version("xcode-select: error: tool 'xcodebuild' requires Xcode"), None);

        let sims = r#"{"runtimes":[
            {"isAvailable":false,"platform":"iOS","name":"iOS 17.0","identifier":"com.apple.CoreSimulator.SimRuntime.iOS-17-0"},
            {"isAvailable":true,"platform":"watchOS","name":"watchOS 11.0","identifier":"com.apple.CoreSimulator.SimRuntime.watchOS-11-0"}
        ]}"#;
        assert!(!parse_simctl_runtimes(sims));
        let sims_ok = r#"{"runtimes":[
            {"isAvailable":true,"platform":"iOS","name":"iOS 26.2","identifier":"com.apple.CoreSimulator.SimRuntime.iOS-26-2"}
        ]}"#;
        assert!(parse_simctl_runtimes(sims_ok));

        assert_eq!(
            parse_nvidia_smi("NVIDIA GeForce RTX 4090, 24564\n"),
            vec![Gpu { name: "NVIDIA GeForce RTX 4090".into(), memory_mb: 24564 }]
        );
        let mac_gpu = r#"{"SPDisplaysDataType":[
            {"sppci_model":"Apple M1"},
            {"sppci_model":"Apple Paravirtual device"},
            {"sppci_model":"AMD Radeon Pro","spdisplays_vram":"8 GB"}
        ]}"#;
        assert_eq!(
            parse_system_profiler_gpu(mac_gpu),
            vec![Gpu { name: "Apple M1".into(), memory_mb: 0 }, Gpu { name: "AMD Radeon Pro".into(), memory_mb: 8192 }]
        );
        let rocm = r#"{"card0":{"Card Series":"Radeon RX 7900 XTX","VRAM Total Memory (B)":"25753026560"}}"#;
        assert_eq!(parse_rocm_smi(rocm), vec![Gpu { name: "Radeon RX 7900 XTX".into(), memory_mb: 24560 }]);
        assert_eq!(parse_lspci_mm(r#"04:00.0 "VGA compatible controller" "AMD" "Lucienne" -rc1 "Vendor" "Sub""#), Some("Lucienne".into()));
    }

    #[tokio::test]
    async fn probe_reads_tools_and_distinguishes_docker_from_podman() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "xcodebuild", "echo 'Xcode 26.6'; echo 'Build version 17A1'");
        script(bin.path(), "xcrun", r#"echo '{"runtimes":[{"isAvailable":true,"platform":"iOS","name":"iOS 26.2"}]}'"#);
        script(bin.path(), "nvidia-smi", "echo 'RTX 4090, 24564'");
        // Docker shim backed by podman must not set docker=true.
        script(bin.path(), "docker", "echo 'podman version 6.2.1'");
        script(bin.path(), "podman", "echo 'podman version 6.2.1'");
        script(bin.path(), "nix", "exit 1");

        let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default());
        let env: Env = [("PATH".to_string(), path)].into();
        let a = probe_with(&env, PROBE_TIMEOUT).await;
        assert_eq!(a.xcode.as_deref(), Some("26.6"));
        assert!(a.ios_simulator);
        assert_eq!(a.gpu, vec![Gpu { name: "RTX 4090".into(), memory_mb: 24564 }]);
        assert!(!a.docker, "podman shim is not docker");
        assert!(a.podman);
        assert!(!a.nix);
        assert!(a.cores > 0);
        assert!(a.checked > 0);

        // Real docker with responsive daemon sets docker=true.
        script(bin.path(), "docker", "if [ \"$1\" = --version ]; then echo 'Docker version 27.0.0'; else echo '27.0.0'; fi");
        script(bin.path(), "nix", "echo 'nix (Nix) 2.35.6'");
        let b = probe_with(&env, PROBE_TIMEOUT).await;
        assert!(b.docker);
        assert!(b.nix);
    }

    #[tokio::test]
    async fn a_hung_probe_times_out() {
        let bin = tempfile::tempdir().unwrap();
        script(bin.path(), "nix", "exec sleep 20");
        let path = format!("{}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default());
        let env: Env = [("PATH".to_string(), path)].into();
        assert_eq!(run("nix", &["--version"], &env, Duration::from_millis(250)).await, None);
    }

    #[tokio::test]
    async fn drm_probe_keeps_real_gpus_and_skips_virtual_displays() {
        let dir = tempfile::tempdir().unwrap();
        let amd = dir.path().join("card0/device");
        std::fs::create_dir_all(&amd).unwrap();
        std::fs::write(amd.join("vendor"), "0x1002\n").unwrap();
        std::fs::write(amd.join("mem_info_vram_total"), "3221225472\n").unwrap();
        // Virtual QEMU display must be ignored.
        let virt = dir.path().join("card1/device");
        std::fs::create_dir_all(&virt).unwrap();
        std::fs::write(virt.join("vendor"), "0x1234\n").unwrap();
        // Connector entry must be ignored.
        let conn = dir.path().join("card0-DP-1/device");
        std::fs::create_dir_all(&conn).unwrap();
        std::fs::write(conn.join("vendor"), "0x1002\n").unwrap();

        let env: Env = [("PATH".to_string(), String::new())].into();
        let gpus = probe_drm_gpus(dir.path(), &env, Duration::from_secs(1)).await;
        assert_eq!(gpus, vec![Gpu { name: "AMD GPU".into(), memory_mb: 3072 }]);
    }
}
