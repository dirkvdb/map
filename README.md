# Map

A GPUI desktop geospatial viewer with a vector basemap rendered by `mln-rs` (MapLibre in Rust). Map uses [Terrio](https://github.com/opengeos/terrio) for raster and vector data rather than GDAL.

- Open raster or vector files as command-line arguments, with the file picker, or by dropping them onto the map; press `?` for keyboard shortcuts.
- Command-line arguments can also be directories, mixed with files. Each directory adds its supported raster and vector files in filename order as selectable source datasets. Subdirectories, unsupported files, and sidecars are skipped; directory scanning is non-recursive.
- **File → Raster diff…** lets you type, browse for, or drop two rasters. Drop a file on either field or both files together. Choose **Compare** to display the first raster minus the second.
- `map diff FIRST SECOND` opens one layer showing `FIRST - SECOND` at each pixel. Use the band slider or previous/next buttons to compare matching bands without playback. A single-band input stays fixed while you step through the other raster. Two multiband inputs must have equal band counts. Directory arguments are not expanded in this mode. To open a file or directory named `diff` normally, use `./diff`.

# Development
- Test: `devenv shell -- cargo test --locked` (debug) and `devenv shell -- just test` (release-mode Nextest, also used by CI).
- Package: `just exe` (Windows), `just appimage` (Linux), or `just dmg` (macOS).

## Build and run

Run these commands from the repository root inside the development shell.
`just run` uses the same Cargo build except on NixOS with the Aurora Vulkan driver.
There it builds a local copy of the pinned GPUI renderer under `target/` to allow
Borealis, which reports no Vulkan conformance version. Otherwise wgpu hides the GPU
and GPUI can fall back to CPU rendering. Use `WGPU_ALLOW_UNDERLYING_NONCOMPLIANT_ADAPTER=0 just run`
to opt out, or `RUST_LOG=gpui_renderer_wgpu=info just run` to check the selected adapter.

```sh
cargo build --locked --release
cargo run --locked --release --bin map -- path/to/data.tif
cargo run --locked --release --bin map -- diff after.tif before.tif
```

Use the checked-in lockfile and upgrade `gpui-kit`, `gpui-fps`, and the GPUI Fast fork together to keep their GPUI dependencies compatible.

Palette and range edits reuse cached raw GPU tiles without regenerating PNGs. Tile boundary debugging is available for numeric raster tiles only.

## Main map presentation

Map uses shared GPU textures for the main viewport on Linux, macOS, and Windows.
MapLibre renders into a texture ring on the map worker. GPUI composites the
published texture and returns the previous slot after submitting its
replacement. The worker waits for that submission before drawing again, so
zoom input can be combined without queuing intermediate GPU frames.
Linux uses GPUI’s wgpu device and queue on Wayland or X11, macOS uses GPUI’s
Metal device and queue, and Windows shares textures between Direct3D 12 and
Direct3D 11 with GPU-side fences. The interactive viewport requires a shared
GPU texture and has no CPU readback mode. If GPU setup or rendering fails, Map
shows the error without switching renderers. The static Geospatial extent
preview in Dataset properties uses a separate renderer and may read back pixels.

`Cargo.toml` pins the GPUI Fast 0.1.23 [Map fork](https://github.com/dirkvdb/gpui-fast/tree/map-gpui-fast-0.1.23)
for both development and packaged builds. Its D3D11 renderer embeds runtime
HLSL for MinGW cross-builds without a separate Cargo source override.

Set `RUST_LOG=map=info,map::frame_timing=debug` to check presentation. Main map
frames should log `output=texture` and `readback_us=0`.


## Offline renderer tests

These tests use local fixtures and require a working graphics device:

```sh
cargo test --locked --release --bin map map_renderer:: -- --ignored --test-threads=1
```
