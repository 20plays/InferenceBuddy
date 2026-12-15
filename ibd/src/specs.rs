//! What this machine is: CPU, memory and GPUs, read once at start and shown to friends
//! (so they know what a machine can run) and to your own machines.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Gpu {
    pub name: String,
    /// Video memory in GiB, when the driver says.
    #[serde(default)]
    pub vram_gib: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Specs {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub cpu: String,
    #[serde(default)]
    pub threads: u32,
    /// Memory in GiB.
    #[serde(default)]
    pub ram_gib: f64,
    #[serde(default)]
    pub gpus: Vec<Gpu>,
}

/// This machine's specs (read once).
pub fn get() -> Specs {
    static S: OnceLock<Specs> = OnceLock::new();
    S.get_or_init(read).clone()
}

#[cfg(target_os = "linux")]
fn read() -> Specs {
    let file = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let os = file("/etc/os-release")
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_else(|| "Linux".into());
    let cpuinfo = file("/proc/cpuinfo");
    let cpu = cpuinfo
        .lines()
        .find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_default();
    let threads = cpuinfo.lines().filter(|l| l.starts_with("processor")).count() as u32;
    let ram_gib = file("/proc/meminfo")
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok())
        .map(|kb| kb / 1048576.0)
        .unwrap_or(0.0);
    Specs { os, cpu, threads, ram_gib, gpus: gpus() }
}

#[cfg(windows)]
fn read() -> Specs {
    crate::platform_win::specs()
}

#[cfg(target_os = "linux")]
fn gpus() -> Vec<Gpu> {
    let mut out = Vec::new();
    // NVIDIA: the driver's tool knows the name and memory.
    if let Ok(o) = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"])
        .output()
        && o.status.success()
    {
        for l in String::from_utf8_lossy(&o.stdout).lines() {
            let mut it = l.split(',').map(str::trim);
            if let Some(name) = it.next().filter(|n| !n.is_empty()) {
                out.push(Gpu { name: name.into(), vram_gib: it.next().and_then(|m| m.parse::<f64>().ok()).map(|m| m / 1024.0) });
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/drm") else { return out };
    let mut cards: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    cards.sort();
    for card in cards {
        let Ok(dev) = std::fs::canonicalize(card.join("device")) else { continue };
        let vendor = std::fs::read_to_string(dev.join("vendor")).unwrap_or_default();
        let vendor = vendor.trim();
        // Display-class PCI devices only, each once; NVIDIA was listed above.
        let class = std::fs::read_to_string(dev.join("class")).unwrap_or_default();
        if !class.trim().starts_with("0x03") || !seen.insert(dev.clone()) || (vendor == "0x10de" && !out.is_empty()) {
            continue;
        }
        let vram_gib = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|b| b / 1073741824.0);
        let name = std::fs::read_to_string(dev.join("product_name"))
            .ok()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .or_else(|| lspci_name(&dev))
            .unwrap_or_else(|| match vendor {
                "0x1002" => "AMD GPU".into(),
                "0x10de" => "NVIDIA GPU".into(),
                "0x8086" => "Intel GPU".into(),
                _ => "GPU".into(),
            });
        out.push(Gpu { name, vram_gib });
    }
    out
}

/// The marketing name from lspci, e.g. "Navi 48 [Radeon RX 9070 XT]" -> "Radeon RX 9070 XT".
#[cfg(target_os = "linux")]
fn lspci_name(dev: &std::path::Path) -> Option<String> {
    let slot = dev.file_name()?.to_string_lossy().to_string();
    let o = std::process::Command::new("lspci").args(["-mm", "-s", &slot]).output().ok()?;
    let line = String::from_utf8_lossy(&o.stdout).to_string();
    // -mm: slot "class" "vendor" "device" ...
    let fields: Vec<&str> = line.split('"').filter(|f| !f.trim().is_empty()).collect();
    let device = fields.get(3)?.trim();
    let vendor = fields.get(2).map(|v| v.trim()).unwrap_or("");
    let short = match (device.find('['), device.rfind(']')) {
        (Some(a), Some(b)) if b > a => device[a + 1..b].to_string(),
        _ => device.to_string(),
    };
    let brand = if vendor.contains("AMD") || vendor.contains("ATI") {
        "AMD "
    } else if vendor.contains("NVIDIA") {
        "NVIDIA "
    } else if vendor.contains("Intel") {
        "Intel "
    } else {
        ""
    };
    // One PCI id covers several models ("Radeon RX 9070/9070 XT/9070 GRE"): say the series.
    let short = match short.split_once('/') {
        Some((first, _)) => format!("{first} series"),
        None => short,
    };
    Some(format!("{brand}{short}"))
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn reads_something() {
        let s = super::get();
        assert!(s.threads > 0 && s.ram_gib > 0.0, "{s:?}");
    }
}
