# Map

A GPUI desktop geospatial viewer with a vector basemap rendered by `mln-rs` (MapLibre in Rust).

- Open raster or vector files as command-line arguments, with the file picker, or by dropping them onto the map; press `?` for keyboard shortcuts.
- Command-line arguments can also be directories, mixed with files. Each directory adds its supported raster and vector files in filename order as selectable source datasets. Subdirectories, unsupported files, and sidecars are skipped; directory scanning is non-recursive.

# Development
- Test: `devenv shell -- cargo test --locked` (debug) and `devenv shell -- just test` (release-mode Nextest, also used by CI).
- Package: `just exe` (Windows), `just appimage` (Linux), or `just dmg` (macOS).

## Build and run

To run the main Map app with the same shared-texture support as the packaged
builds, run this from the repository root inside the development shell (requires
Python and Git; the dataset is optional):

```sh
python3 scripts/run_texture_probe.py --map --release path/to/data.tif
```

`just run` uses the same patched build. On Windows, use `py -3` if `python3`
is not on your `PATH`. Plain Cargo builds are also supported, but build against
unpatched GPUI and use native GPU surfaces:

```sh
cargo build --locked --release
cargo run --locked --release --bin map -- path/to/data.tif
```

The development shell includes the host `sqlite3` executable needed if `proj-sys` builds its bundled PROJ 9.9. Use the checked-in lockfile: `gpui-base` 0.9.1 is incompatible with newer `gpui-fast` releases that provide a blanket `IntoElement` implementation.

Palette and range edits reuse cached raw GPU tiles without regenerating PNGs. Tile boundary debugging is available for numeric raster tiles only.

## Main map presentation

Packaged Linux, macOS, and Windows builds and patched development builds prefer
shared GPU textures. MapLibre renders into a texture ring that GPUI composites
in the same paint. The platforms share the buffer ring and paint loop: Linux
uses GPUI's wgpu device and queue on Wayland or X11, macOS uses GPUI's Metal
device and queue, and Windows uses shared textures and GPU-side fences between
Direct3D 12 and Direct3D 11. The map worker still handles local sources and data
requests. Map controls and dialogs remain GPUI overlays, and extent previews
still use readback.

| `MAP_GPU_PRESENT` | Main viewport |
| --- | --- |
| Unset or `texture` | Prefer shared GPU textures. If unavailable, try a native GPU composition surface. Report an error if neither works; no CPU readback. Plain Cargo builds start with the native GPU surface. |
| `1` | Use a native GPU composition surface, with CPU readback on failure. |
| `0` | Force CPU readback. |

On Linux or macOS:

```sh
MAP_GPU_PRESENT=0 python3 scripts/run_texture_probe.py --map --release path/to/data.tif
```

On Windows (PowerShell):

```powershell
$env:MAP_GPU_PRESENT = '0'
py -3 scripts/run_texture_probe.py --map --release path/to/data.tif
```

When using a native surface, compositors that configure the swapchain as opaque
can render transparent map areas black (for example, with the `None` basemap).

To compare, run the same dataset and window size with `MAP_GPU_PRESENT` unset
and with `MAP_GPU_PRESENT=0`.
Set `RUST_LOG=map=info,map::frame_timing=debug` to log `render_us` (frame demand to
renderer completion) and `readback_us` (readback plus conversion to a GPUI image;
zero for direct presentation). These timings do not include GPUI image upload or
compositor latency. Look for `output=texture` for shared textures,
`output=surface` for native GPU surfaces, or `output=image` for CPU readback.
Both GPU paths should report `readback_us=0`.

Linux has been exercised on Wayland and XWayland. The Windows and macOS
adapters still need native GPU runtime testing.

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

### Standalone shared-texture probe

```sh
python3 scripts/run_texture_probe.py
python3 scripts/run_texture_probe.py --smoke
# Select GPUI's X11 backend on a session that also offers X11 or XWayland:
env -u WAYLAND_DISPLAY python3 scripts/run_texture_probe.py --smoke
```

This standalone probe renders an offline, partially transparent GeoJSON layer
into a ring of GPUI-owned wgpu textures. GPUI composites them beneath its zoom
button. There is no CPU pixel readback, GPU transfer copy, or native child
surface. MapLibre keeps its background runtime, but GPUI services its graphics
work during paint, before GPUI submits its own draw on the shared queue. The
probe does not wait for GPU completion in paint.

Click **Zoom in** or resize the window to exercise it. The probe retains the
last texture until the resized session delivers a frame. The smoke run changes
the viewport size and checks for two frames at alternating zoom levels on each
side of the resize. It logs the backend, texture slot, frame size, and scale.

The runner and packagers apply a common hook and one backend patch to copies
of the pinned `gpui-fast` crates under `target/gpui-texture-probe/`. They leave
Cargo's cache and the lockfile unchanged. The standalone probe remains Linux-only. Color and alpha
parity with readback have not been verified.

## Offline renderer tests

These tests use local fixtures and require a working graphics device:

```sh
cargo test --locked --release --bin map map_renderer:: -- --ignored --test-threads=1
```
