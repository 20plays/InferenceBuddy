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

#[cfg(target_os = "macos")]
fn read() -> Specs {
    crate::platform_mac::specs()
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
            .or_else(|| amdgpu_ids_name(&dev))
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

#[cfg(target_os = "linux")]
/// The marketing name from libdrm's amdgpu.ids, which lists every AMD card by PCI device id and
/// revision (how fastfetch names it): "7550, C0, AMD Radeon RX 9070 XT".
fn amdgpu_ids_name(dev: &std::path::Path) -> Option<String> {
    let hex = |f: &str| {
        let v = std::fs::read_to_string(dev.join(f)).ok()?;
        u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
    };
    let (device, rev) = (hex("device")?, hex("revision")?);
    let ids = ["/usr/share/libdrm/amdgpu.ids", "/usr/local/share/libdrm/amdgpu.ids", "/usr/share/hwdata/amdgpu.ids"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    ids.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let mut f = l.splitn(3, ',').map(str::trim);
        let (d, r, name) = (f.next()?, f.next()?, f.next()?);
        (u32::from_str_radix(d, 16).ok()? == device && u32::from_str_radix(r, 16).ok()? == rev && !name.is_empty()).then(|| name.to_string())
    })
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
    // One PCI id covers several models ("Radeon RX 9060 XT/9060/9050"): work out which one
    // this card is from its memory and power limit, rather than guessing the first.
    let short = if short.contains('/') {
        let vram = std::fs::read_to_string(dev.join("mem_info_vram_total"))
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|b| b / 1073741824.0);
        resolve_variant(&short, vram, power_cap_default_w(dev))
    } else {
        short
    };
    Some(format!("{brand}{short}"))
}

#[cfg(target_os = "linux")]
/// The card's stock power limit in watts (amdgpu), which tells apart models that share
/// a chip and memory size.
fn power_cap_default_w(dev: &std::path::Path) -> Option<f64> {
    std::fs::read_dir(dev.join("hwmon")).ok()?.flatten().find_map(|h| {
        let v = std::fs::read_to_string(h.path().join("power1_cap_default")).ok()?;
        v.trim().parse::<f64>().ok().map(|uw| uw / 1e6)
    })
}

#[cfg(target_os = "linux")]
/// What is known about the models that share a PCI id: (name, memory options in GiB, stock watts).
const KNOWN: &[(&str, &[f64], f64)] = &[
    ("Radeon RX 9070 XT", &[16.0], 304.0),
    ("Radeon RX 9070 GRE", &[12.0, 16.0], 220.0),
    ("Radeon RX 9070", &[16.0], 220.0),
    ("Radeon RX 9060 XT", &[8.0, 16.0], 160.0),
    ("Radeon RX 9060", &[8.0], 132.0),
];

#[cfg(target_os = "linux")]
/// "Radeon RX 9060 XT/9060/9050" -> the one that fits `vram` and `watts`, or all of them
/// with " or " when the card can't be told apart (never the wrong one).
fn resolve_variant(list: &str, vram: Option<f64>, watts: Option<f64>) -> String {
    let mut parts = list.split('/').map(str::trim);
    let Some(first) = parts.next() else { return list.into() };
    let prefix = &first[..first.find(|c: char| c.is_ascii_digit()).unwrap_or(0)];
    let mut names = vec![first.to_string()];
    names.extend(parts.map(|p| if p.starts_with(|c: char| c.is_ascii_digit()) { format!("{prefix}{p}") } else { p.to_string() }));
    let mut left: Vec<String> = names;
    if let Some(v) = vram {
        // Reported memory is a little under the nominal size.
        let known_fit = |n: &String| KNOWN.iter().find(|k| k.0 == n).is_some_and(|k| k.1.iter().any(|g| (v - g).abs() < g * 0.12));
        let known_miss = |n: &String| KNOWN.iter().any(|k| k.0 == n) && !known_fit(n);
        // A name we know fits beats names we know nothing about; known misses go.
        let sure: Vec<String> = left.iter().filter(|n| known_fit(n)).cloned().collect();
        let by_mem: Vec<String> = if sure.is_empty() { left.iter().filter(|n| !known_miss(n)).cloned().collect() } else { sure };
        if !by_mem.is_empty() {
            left = by_mem;
        }
    }
    if left.len() > 1
        && let Some(w) = watts
    {
        let near = |n: &String| KNOWN.iter().find(|k| k.0 == n).is_some_and(|k| (w - k.2).abs() <= k.2 * 0.12);
        let by_power: Vec<String> = left.iter().filter(|n| near(n)).cloned().collect();
        if !by_power.is_empty() {
            left = by_power;
        }
    }
    left.join(" or ")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn tells_models_on_one_chip_apart() {
        use super::resolve_variant as r;
        // The 16 GB card on the 9060 XT's chip is the 9060 XT, not the "9050".
        assert_eq!(r("Radeon RX 9060 XT/9060/9050", Some(15.9), None), "Radeon RX 9060 XT");
        assert_eq!(r("Radeon RX 9070/9070 XT/9070 GRE", Some(15.9), Some(304.0)), "Radeon RX 9070 XT");
        assert_eq!(r("Radeon RX 9070/9070 XT/9070 GRE", Some(11.9), None), "Radeon RX 9070 GRE");
        // Can't tell: say so instead of picking one.
        assert!(r("Radeon RX 9070/9070 XT/9070 GRE", Some(15.9), None).contains(" or "));
    }

    #[test]
    fn reads_something() {
        let s = super::get();
        assert!(s.threads > 0 && s.ram_gib > 0.0, "{s:?}");
    }
}
