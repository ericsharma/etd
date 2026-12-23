//! Machine abilities (Board #118): what each machine can do (OS, hardware,
//! installed tools), so agents (`etd machines`) and Autopilot (`--needs`) can
//! choose a machine by what it can do instead of by name.
use serde::{Deserialize, Serialize};

/// Canonical ability names accepted by `--needs`.
pub const KNOWN_NEEDS: [&str; 10] = ["macos", "linux", "arm64", "x86_64", "xcode", "ios-simulator", "gpu", "docker", "podman", "nix"];

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One GPU on a machine: name and memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    /// GPU memory in MiB (0 when unified or unknown).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub memory_mb: u32,
}

/// What a machine can do (Board #118): OS, CPU, cores, memory, and tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Abilities {
    /// `linux`, `macos`, …
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub os: String,
    /// `arm64`, `x86_64`, …
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cpu: String,
    /// Logical CPU cores.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cores: u32,
    /// Total RAM in MiB.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub memory_mb: u64,
    /// Xcode version (e.g. `"26.6"`), when installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xcode: Option<String>,
    /// True when at least one iOS simulator runtime is available.
    #[serde(default, skip_serializing_if = "is_false")]
    pub ios_simulator: bool,
    /// GPUs found (name and memory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu: Vec<Gpu>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub docker: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub podman: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub nix: bool,
    /// When this machine last checked its abilities (Unix seconds).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub checked: u64,
}

/// Normalizes a `--needs` token to its canonical name, or explains what is valid.
pub fn normalize_need(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "macos" | "darwin" => "macos",
        "linux" => "linux",
        "arm64" | "aarch64" => "arm64",
        "x86_64" | "amd64" => "x86_64",
        "xcode" => "xcode",
        "ios-simulator" | "ios_simulator" | "simulator" => "ios-simulator",
        "gpu" => "gpu",
        "docker" => "docker",
        "podman" => "podman",
        "nix" => "nix",
        _ => {
            return Err(format!("{}: unknown ability (expected one of: {})", raw.trim(), KNOWN_NEEDS.join(", ")));
        }
    };
    Ok(canonical.to_string())
}

/// Formats MiB as `"16 GB"` (>= 1024 MiB, rounded) or `"512 MB"`.
fn fmt_memory_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{} GB", (mb + 512) / 1024)
    } else {
        format!("{mb} MB")
    }
}

impl Abilities {
    /// Whether this machine satisfies one required ability.
    pub fn has(&self, need: &str) -> bool {
        match need.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" => self.os.eq_ignore_ascii_case("macos"),
            "linux" => self.os.eq_ignore_ascii_case("linux"),
            "arm64" | "aarch64" => matches!(self.cpu.to_ascii_lowercase().as_str(), "arm64" | "aarch64"),
            "x86_64" | "amd64" => matches!(self.cpu.to_ascii_lowercase().as_str(), "x86_64" | "amd64"),
            "xcode" => self.xcode.is_some(),
            "ios-simulator" | "ios_simulator" | "simulator" => self.ios_simulator,
            "gpu" => !self.gpu.is_empty(),
            "docker" => self.docker,
            "podman" => self.podman,
            "nix" => self.nix,
            _ => false,
        }
    }

    /// Whether this machine satisfies every required ability.
    pub fn has_all(&self, needs: &[String]) -> bool {
        needs.iter().all(|n| self.has(n))
    }

    /// One-line summary, shared by `etd machines`, `etd autopilot`, and the app.
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        let platform = match (self.os.is_empty(), self.cpu.is_empty()) {
            (false, false) => format!("{} {}", self.os, self.cpu),
            (false, true) => self.os.clone(),
            (true, false) => self.cpu.clone(),
            (true, true) => String::new(),
        };
        if !platform.is_empty() {
            parts.push(platform);
        }
        if self.cores > 0 {
            let word = if self.cores == 1 { "core" } else { "cores" };
            parts.push(format!("{} {word}", self.cores));
        }
        if self.memory_mb > 0 {
            parts.push(fmt_memory_mb(self.memory_mb));
        }
        if let Some(version) = &self.xcode {
            if version.is_empty() {
                parts.push("xcode".into());
            } else {
                parts.push(format!("xcode {version}"));
            }
        }
        if self.ios_simulator {
            parts.push("ios-simulator".into());
        }
        for gpu in &self.gpu {
            if gpu.name.is_empty() {
                continue;
            }
            if gpu.memory_mb > 0 {
                parts.push(format!("gpu {} ({})", gpu.name, fmt_memory_mb(u64::from(gpu.memory_mb))));
            } else {
                parts.push(format!("gpu {}", gpu.name));
            }
        }
        if self.docker {
            parts.push("docker".into());
        }
        if self.podman {
            parts.push("podman".into());
        }
        if self.nix {
            parts.push("nix".into());
        }
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_normalize_and_match() {
        assert_eq!(normalize_need("Darwin").unwrap(), "macos");
        assert_eq!(normalize_need(" aarch64 ").unwrap(), "arm64");
        assert_eq!(normalize_need("AMD64").unwrap(), "x86_64");
        assert_eq!(normalize_need("ios_simulator").unwrap(), "ios-simulator");
        assert!(normalize_need("cuda").is_err());

        let mac = Abilities {
            os: "macos".into(),
            cpu: "arm64".into(),
            cores: 8,
            memory_mb: 16384,
            xcode: Some("26.6".into()),
            ios_simulator: true,
            gpu: vec![Gpu { name: "Apple M1".into(), memory_mb: 0 }],
            docker: false,
            podman: false,
            nix: true,
            checked: 1_800_000_000,
        };
        assert!(mac.has("macos"));
        assert!(mac.has("arm64"));
        assert!(mac.has("xcode"));
        assert!(mac.has("ios-simulator"));
        assert!(mac.has("gpu"));
        assert!(mac.has("nix"));
        assert!(!mac.has("linux"));
        assert!(!mac.has("docker"));
        assert!(!mac.has("podman"));
        assert!(mac.has_all(&["macos".into(), "xcode".into(), "ios-simulator".into()]));
        assert!(!mac.has_all(&["macos".into(), "docker".into()]));
        assert_eq!(mac.line(), "macos arm64 · 8 cores · 16 GB · xcode 26.6 · ios-simulator · gpu Apple M1 · nix");
    }

    #[test]
    fn linux_gpu_and_memory_format() {
        let box_ = Abilities {
            os: "linux".into(),
            cpu: "x86_64".into(),
            cores: 16,
            memory_mb: 28974,
            xcode: None,
            ios_simulator: false,
            gpu: vec![Gpu { name: "RTX 4090".into(), memory_mb: 24576 }],
            docker: true,
            podman: false,
            nix: true,
            checked: 0,
        };
        assert_eq!(box_.line(), "linux x86_64 · 16 cores · 28 GB · gpu RTX 4090 (24 GB) · docker · nix");
        let small = Abilities {
            os: "linux".into(),
            cpu: "x86_64".into(),
            cores: 1,
            memory_mb: 512,
            gpu: vec![Gpu { name: "Radeon".into(), memory_mb: 512 }],
            ..Default::default()
        };
        assert_eq!(small.line(), "linux x86_64 · 1 core · 512 MB · gpu Radeon (512 MB)");
        let json = serde_json::to_string(&small).unwrap();
        assert_eq!(serde_json::from_str::<Abilities>(&json).unwrap(), small);
        // Empty JSON decodes cleanly for forward/backward compatibility.
        assert_eq!(serde_json::from_str::<Abilities>("{}").unwrap(), Abilities::default());
    }
}
