//! Offline probe: present directly to a GPUI Fast child surface, not an image.

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("This example requires Linux and Wayland")
}

#[cfg(target_os = "linux")]
fn main() {
    wayland::run();
}

#[cfg(target_os = "linux")]
#[path = "wayland_present/linux.rs"]
mod wayland;
