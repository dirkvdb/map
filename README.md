# Map

A GPUI desktop geospatial viewer with a vector basemap rendered by `mln-rs` (MapLibre in Rust).

- Open raster or vector files as command-line arguments, with the file picker, or by dropping them onto the map; press `?` for keyboard shortcuts.
- Command-line arguments can also be directories, mixed with files. Each directory adds its supported raster and vector files in filename order as selectable source datasets. Subdirectories, unsupported files, and sidecars are skipped; directory scanning is non-recursive.

# Development
- Test: `devenv shell -- cargo test --locked` (debug) and `devenv shell -- just test` (release-mode Nextest, also used by CI).
- Package: `just exe` (Windows), `just appimage` (Linux), or `just dmg` (macOS).

## Build and run

Run these commands from the repository root inside the development shell.
`just run` uses the same Cargo build.

```sh
cargo build --locked --release
cargo run --locked --release --bin map -- path/to/data.tif
```

The development shell includes the host `sqlite3` executable needed if `proj-sys` builds its bundled PROJ 9.9. Use the checked-in lockfile: `gpui-base` 0.9.1 is incompatible with newer `gpui-fast` releases that provide a blanket `IntoElement` implementation.

Palette and range edits reuse cached raw GPU tiles without regenerating PNGs. Tile boundary debugging is available for numeric raster tiles only.

## Main map presentation

Map uses shared GPU textures for the main viewport on Linux, macOS, and Windows.
MapLibre renders into a texture ring that GPUI composites in the same paint.
Linux uses GPUI’s wgpu device and queue on Wayland or X11, macOS uses GPUI’s
Metal device and queue, and Windows shares textures between Direct3D 12 and
Direct3D 11 with GPU-side fences. The interactive viewport requires a shared
GPU texture and has no CPU readback mode. If GPU setup or rendering fails, Map
shows the error without switching renderers. The static Geospatial extent
preview in Dataset properties uses a separate renderer and may read back pixels.

`Cargo.toml` pins the GPUI Fast 0.1.15 [Map fork](https://github.com/dirkvdb/gpui-fast/tree/map-gpui-fast-0.1.15)
for both development and packaged builds. The Windows MinGW packager still
patches the separate `gpui-pre-windows` dependency for runtime HLSL compilation.

Set `RUST_LOG=map=info,map::frame_timing=debug` to check presentation. Main map
frames should log `output=texture` and `readback_us=0`.

### Standalone shared-texture probe (Linux)

```sh
cargo run --locked --release --example texture_present
MAP_TEXTURE_PROBE_SMOKE=1 cargo run --locked --release --example texture_present
```

The offline probe draws a GeoJSON layer into GPUI textures. The smoke run zooms,
resizes, then exits after four painted frames. Unset `WAYLAND_DISPLAY` to use
X11 on a session with X11 or XWayland.

## Offline renderer tests

These tests use local fixtures and require a working graphics device:

```sh
cargo test --locked --release --bin map map_renderer:: -- --ignored --test-threads=1
```
