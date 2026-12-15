//! Windows hardware, memory and process helpers.
//!
//! Filled in by the Windows port in stages. Every function returns `None`/`false` when it
//! cannot answer, which makes the privacy checks fail closed rather than claim a guarantee
//! the machine does not provide.

use std::time::Duration;

use crate::specs::Specs;

/// Free video memory in MiB, from the adapter with the most free memory.
pub fn vram_free_mib() -> Option<u64> {
    None
}

/// Highest GPU utilisation across adapters, 0–100.
pub fn gpu_busy_percent() -> Option<u8> {
    None
}

/// Total GPU power in watts, when a vendor library reports it.
pub fn gpu_watts() -> Option<f64> {
    None
}

/// This machine's CPU, memory and GPUs.
pub fn specs() -> Specs {
    Specs::default()
}

/// How long the desktop has been idle (no keyboard or mouse input).
pub fn idle_for() -> Option<Duration> {
    None
}

/// Is something keeping the screen awake (a game, video, presentation)?
pub fn user_notification_busy() -> bool {
    false
}

/// Is the pagefile turned off on every volume?
pub fn pagefile_off() -> bool {
    false
}

/// Is hibernation turned off (so `hiberfil.sys` can't capture RAM)?
pub fn hibernation_off() -> bool {
    false
}

/// Is the pagefile encrypted?
pub fn pagefile_encrypted() -> bool {
    false
}

/// Is the system volume BitLocker-protected?
pub fn system_volume_encrypted() -> bool {
    false
}

/// (model pid, other pid) for debuggers or processes holding a memory-read handle.
pub fn traced_processes(_pid: u32) -> Vec<(i32, i32)> {
    Vec::new()
}

/// Does the process DACL deny the owner memory read/write and handle duplication?
pub fn process_dacl_hardened(_pid: u32) -> bool {
    false
}
