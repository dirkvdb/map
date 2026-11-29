//! Offline probe for compositing MapLibre textures on GPUI's own GPU queue.

#[cfg(all(target_os = "linux", gpui_texture_probe))]
#[path = "texture_present/linux.rs"]
mod linux;

#[cfg(all(target_os = "linux", gpui_texture_probe))]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(all(target_os = "linux", gpui_texture_probe)))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("On Linux, use python3 scripts/run_texture_probe.py to build with the GPUI patch")
}
