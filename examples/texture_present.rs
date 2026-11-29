//! Offline probe for compositing MapLibre textures on GPUI's own GPU queue.

#[cfg(target_os = "linux")]
#[path = "texture_present/linux.rs"]
mod linux;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("The standalone shared-texture probe requires Linux")
}
