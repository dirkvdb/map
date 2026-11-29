# Map

A GPUI desktop geospatial viewer with a vector basemap rendered by `mln-rs` (MapLibre in Rust).

- Open raster or vector files as command-line arguments, with the file picker, or by dropping them onto the map; press `?` for keyboard shortcuts.
- Command-line arguments can also be directories, mixed with files. Each directory adds its supported raster and vector files in filename order as selectable source datasets. Subdirectories, unsupported files, and sidecars are skipped; directory scanning is non-recursive.

# Development
- Test: `devenv shell -- cargo test --locked` (debug) and `devenv shell -- just test` (release-mode Nextest, also used by CI).
- Package: `just exe` (Windows), `just appimage` (Linux), or `just dmg` (macOS).

## Build and run

Run these commands inside the development shell. No renderer feature flag or environment variable is needed.

```sh
cargo build --locked --release
cargo run --locked --release --bin map -- path/to/data.tif
```

The development shell includes the host `sqlite3` executable needed if `proj-sys` builds its bundled PROJ 9.9. Use the checked-in lockfile: `gpui-base` 0.9.1 is incompatible with newer `gpui-fast` releases that provide a blanket `IntoElement` implementation.

Palette and range edits reuse cached raw GPU tiles without regenerating PNGs. Tile boundary debugging is available for numeric raster tiles only.

## Direct GPU presentation

By default, the main map bypasses CPU readback using a GPUI composition
surface: Vulkan on Linux (Wayland or X11), Direct3D 12 with DirectComposition
on Windows, or Metal on macOS. The map worker still handles local sources,
styling, extrusion, and playback. Map controls and dialogs remain GPUI overlays,
and extent previews still use readback. If the surface, compositor, or renderer
fails, the app falls back to readback. Leaving `MAP_GPU_PRESENT` unset is
equivalent to setting it to `1`. To force CPU readback, set `MAP_GPU_PRESENT=0`.

On Linux or macOS:

```sh
MAP_GPU_PRESENT=0 cargo run --locked --release --bin map -- path/to/data.tif
```

On Windows (PowerShell):

```powershell
$env:MAP_GPU_PRESENT = '0'
cargo run --locked --release --bin map -- path/to/data.tif
```

On compositors that configure the swapchain as opaque, transparent map areas
(for example, with the `None` basemap) can appear black. Use readback if you need
the GPUI theme background in those areas.

To compare, run the same dataset and window size with `MAP_GPU_PRESENT` unset
and with `MAP_GPU_PRESENT=0`.
Set `RUST_LOG=map=info,map::frame_timing=debug` to log `render_us` (frame demand to
renderer completion) and `readback_us` (readback plus conversion to a GPUI image;
zero for direct presentation). These timings do not include GPUI image upload or
compositor latency. Look for `output=surface` and `readback_us=0` to confirm
that direct presentation is active.

### Standalone probe

```sh
cargo run --locked --release --example wayland_present
```

This standalone example needs Linux, Wayland, and a Vulkan-capable GPU. It uses
an offline GeoJSON fixture and presents `mln-rs` frames directly to a GPUI Fast
child surface. Click the GPUI zoom control (or press `Z`) and resize the window
to exercise the GPU path. The probe checks that the session supports presentation
but not readback, and logs presented frames without accessing their pixels.

The standalone probe does not exercise the app’s raster layers or map tools.

## Experimental shared GPU texture probe (Linux)

```sh
python3 scripts/run_texture_probe.py
python3 scripts/run_texture_probe.py --smoke
# Select GPUI's X11 backend on a session that also offers X11 or XWayland:
env -u WAYLAND_DISPLAY python3 scripts/run_texture_probe.py --smoke
```

This standalone probe renders an offline, partially transparent GeoJSON layer
into a ring of GPUI-owned wgpu textures. GPUI composites them beneath its zoom
button. There is no CPU pixel readback, GPU transfer copy, or native child
surface. Click **Zoom in** or resize the window to exercise it. The smoke run
exits after painting four frames at alternating zoom levels and logs the active
display backend, frame generations, and texture slots.

The runner applies a small patch to copies of the pinned `gpui-fast` crates under
`target/gpui-texture-probe/`. It leaves Cargo's cache, the lockfile, and the main
app's rendering paths unchanged. The GPU path requires a working Linux wgpu
window; this probe does not add Windows or macOS support or verify color parity
with the app's readback renderer. The probe rebuilds its render session on
resize. On Wayland, GPUI occasionally reports a recoverable swapchain
configuration error during startup; the shared-queue interaction with
swapchain reconfiguration needs further testing before app integration.

## Offline renderer tests

These tests use local fixtures and require a working graphics device:

```sh
cargo test --locked --release --bin map map_renderer:: -- --ignored --test-threads=1
```
