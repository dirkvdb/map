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

The renderer uses offscreen WebGPU with CPU readback for GPUI. Palette and range edits reuse cached raw GPU tiles without regenerating PNGs. Tile boundary debugging is available for numeric raster tiles only.

## Offline renderer tests

These tests use local fixtures and require a working graphics device:

```sh
cargo test --locked --release --bin map map_renderer:: -- --ignored --test-threads=1
```
