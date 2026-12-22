use crate::map_renderer::FrameOutput;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use gpui_kit::RenderImage;
use inf::colormap::ColorMapPreset;
use mln_rs::mln_gfx::Size;
use mln_rs::mln_wgpu::BorrowedTextures;
use mln_rs::{AcquiredFrame, BackendType, BorrowedRing, Device, DeviceOptions, SyncKind};

use super::super::shared::{TextureFrames, TextureTarget};
use super::super::{BasemapStyle, MapFrame, MapRenderer, MapRequest, MapSource, RendererOptions, Viewport};
use super::{create_map, load_style_url};
use crate::map_camera::MapCamera;
use crate::raster_playback::{PlaybackRequest, PlaybackStyle};
use crate::raster_source::RasterSource;
use crate::vector_source::VectorSource;

const STYLE: &str = r##"{"version":8,"sources":{},"layers":[{"id":"background","type":"background","paint":{"background-color":"#2468ac"}}]}"##;
const BACKGROUND: [u8; 4] = [172, 104, 36, 255];
const COLUMN_VALUES: [f32; 2] = [32.0, 96.0];
const GRAY_RANGE: (f32, f32) = (0.0, 255.0);
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn style_url_load_waits_until_the_style_can_be_edited() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let style = directory.path().join("style.json");
    std::fs::write(&style, STYLE)?;
    let url = url::Url::from_file_path(&style).expect("absolute fixture path");
    let mut map = mln_rs::context(&Default::default())?.create_map(Default::default())?;
    load_style_url(&mut map, url.as_str())?;
    map.set_style_layer_property("background", "background-color", r##""#102030""##)?;
    Ok(())
}

#[test]
fn map_accepts_tilt_when_zoomed_out_to_full_world_bounds() -> Result<()> {
    let viewport = request().viewport;
    let mut camera = MapCamera::fit_bounds([-180.0, -85.0, 180.0, 85.0], f64::from(viewport.width.get()), f64::from(viewport.height.get()));
    camera.tilt(-80.0);
    let context = mln_rs::context(&Default::default())?;
    let mut map = create_map(&context, viewport, false)?;
    map.update_camera(&camera.mln_update()?);
    let pitch = map.camera().pitch;
    assert!((pitch - 40.0).abs() < 1e-6, "Expected 40° pitch at world zoom, got {pitch}°");
    Ok(())
}

#[test]
fn map_accepts_rotation_when_zoomed_out_to_full_world_bounds() -> Result<()> {
    let viewport = request().viewport;
    let mut camera = MapCamera::fit_bounds([-180.0, -85.0, 180.0, 85.0], f64::from(viewport.width.get()), f64::from(viewport.height.get()));
    let context = mln_rs::context(&Default::default())?;
    let mut map = create_map(&context, viewport, false)?;
    map.update_camera(&camera.mln_update()?);

    camera.rotate(80.0);
    map.update_camera(&camera.mln_update()?);
    let bearing = map.camera().bearing;
    assert!((bearing - 40.0).abs() < 1e-6, "Expected 40° bearing at world zoom, got {bearing}°");
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_renders_and_recreates_for_viewport_scale() -> Result<()> {
    let mut renderer = worker()?;
    let mut request = request();
    let image = render(&renderer, request, None, 1.0)?;
    assert_eq!(pixels(&image)?[0], BACKGROUND);

    request.viewport.width = NonZeroU32::new(73).unwrap();
    let resized = render(&renderer, request, None, 1.0)?;
    assert_eq!(resized.size(0).width.0, 73);

    renderer.set_globe(true);
    request.viewport.scale = 2.0;
    let image = render(&renderer, request, None, 1.0)?;
    assert_eq!(image.size(0).width.0, 146);
    assert_eq!(image.size(0).height.0, 192);
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_recycles_shared_slots_without_overwriting_the_displayed_frame() -> Result<()> {
    let request = request();
    let (renderer, frames) = shared_worker(request.viewport)?;
    render_shared(&renderer, request)?;
    let mut displayed = take_shared(&frames)?;
    assert_eq!(displayed.producer_sync().kind, SyncKind::QueueOrder);

    for _ in 0..6 {
        finish_shared(&renderer, &frames)?;
        render_shared(&renderer, request)?;
        let next = take_shared(&frames)?;
        assert_ne!(next.slot(), displayed.slot());
        frames.retire(std::mem::replace(&mut displayed, next))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn shared_ring_accepts_both_retired_frames_before_the_worker_polls() -> Result<()> {
    let request = request();
    let (renderer, frames) = shared_worker(request.viewport)?;
    render_shared(&renderer, request)?;
    let first = take_shared(&frames)?;
    finish_shared(&renderer, &frames)?;
    render_shared(&renderer, request)?;
    let last = take_shared(&frames)?;

    // Replacing the ring also retires its last displayed frame.
    frames.retire(first)?;
    frames.retire(last)?;
    finish_shared(&renderer, &frames)?;
    render_shared(&renderer, request)
}

#[test]
#[ignore = "requires a native graphics device"]
fn extruded_zoom_waits_for_the_previous_texture_to_be_submitted() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let source = open_gray_fixture(&directory.path().join("zoom.tif"), GRAY_RANGE)?.with_extrusion(true, 5.0)?;
    let mut request = raster_request(&source);
    request.camera.tilt(-90.0);
    let (renderer, exchange) = shared_worker(request.viewport)?;
    render_shared(&renderer, request)?;
    let displayed = take_shared(&exchange)?;
    let output = renderer.frames();
    queue_extruded_zoom(&renderer, &mut request, &source)?;
    assert!(
        matches!(output.try_recv(), Err(async_channel::TryRecvError::Empty)),
        "The worker rendered an unseen zoom frame"
    );

    finish_shared(&renderer, &exchange)?;
    ensure!(matches!(receive(&output)?.output?, FrameOutput::Texture), "Expected a texture without readback");
    let next = take_shared(&exchange)?;
    assert_eq!(next.result().frame_generation, displayed.result().frame_generation + 1);
    assert_shared_zoom(&next, request.camera)
}

fn assert_shared_zoom(frame: &AcquiredFrame, camera: MapCamera) -> Result<()> {
    let zoom = frame.result().view.as_ref().context("No map view")?.camera.zoom;
    let requested = camera.mln_update()?.camera.zoom.context("No requested zoom")?;
    assert!(
        (zoom - requested).abs() < 1e-6,
        "Rendered zoom {zoom}, expected latest requested zoom {requested}"
    );
    Ok(())
}

fn queue_extruded_zoom(renderer: &MapRenderer, request: &mut MapRequest, source: &Arc<RasterSource>) -> Result<()> {
    for _ in 0..8 {
        request.camera.zoom_at(0.5, (0.0, 0.0));
        renderer.render_raster(*request, Some(source.clone()), 1.0, true, BasemapStyle::Dark, false)?;
        std::thread::sleep(Duration::from_millis(8));
    }
    Ok(())
}

fn finish_shared(renderer: &MapRenderer, frames: &TextureFrames) -> Result<()> {
    frames.submitted()?;
    renderer.frame_submitted();
    Ok(())
}

fn take_shared(frames: &TextureFrames) -> Result<AcquiredFrame> {
    frames.take_latest()?.context("No shared frame")
}

fn shared_worker(viewport: Viewport) -> Result<(MapRenderer, Arc<TextureFrames>)> {
    let mut renderer = MapRenderer::start_worker(RendererOptions {
        style_json: Some(STYLE.into()),
        requires_texture: true,
    })?;
    let target = shared_target(viewport)?;
    let frames = target.frames.clone();
    renderer.set_texture(target);
    Ok((renderer, frames))
}

fn shared_target(viewport: Viewport) -> Result<TextureTarget> {
    let Device::WebGpu(gpu) = Device::with_backend(BackendType::WebGPU, DeviceOptions::default())? else {
        anyhow::bail!("Expected a WebGPU test device");
    };
    let size = Size::new(viewport.width.get(), viewport.height.get());
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let textures = (0..3)
        .map(|_| {
            gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: Some("Shared map test texture"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        })
        .collect();
    Ok(TextureTarget {
        generation: 1,
        ring: BorrowedRing::webgpu(BorrowedTextures {
            textures,
            size,
            depth_textures: Vec::new(),
        }),
        instance: gpu.instance().context("No WebGPU instance")?.clone(),
        device: gpu.device().clone(),
        queue: gpu.queue().clone(),
        format,
        frames: Arc::new(TextureFrames::default()),
    })
}

fn render_shared(renderer: &MapRenderer, request: MapRequest) -> Result<()> {
    renderer.render(request)?;
    let frames = renderer.frames();
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        let frame = receive_until(&frames, deadline)?;
        ensure!(matches!(frame.output?, FrameOutput::Texture), "Expected a texture without readback");
        if frame.settled {
            return Ok(());
        }
    }
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_renders_numeric_tiles_and_updates_opacity() -> Result<()> {
    let renderer = worker()?;
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("infra-rs/tests/data/landusebyte.tif");
    let source = RasterSource::open(&file)?.into_iter().next().context("No band in test raster")?;
    assert!(source.is_numeric());
    let mut request = request();
    request.camera = MapCamera::fit_bounds(source.viewport_bounds(), 128.0, 96.0);
    let source = Some(MapSource::Raster(source));
    let image = render(&renderer, request, source.clone(), 1.0)?;
    assert!(
        pixels(&image)?.iter().filter(|pixel| **pixel != BACKGROUND).count() > 100,
        "Numeric tile did not draw"
    );
    let hidden = render(&renderer, request, source, 0.0)?;
    assert!(
        pixels(&hidden)?.iter().all(|pixel| *pixel == BACKGROUND),
        "Zero opacity did not hide numeric tiles"
    );
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_renders_and_clears_image_tiles() -> Result<()> {
    let renderer = worker()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("image.mbtiles");
    write_color_mbtiles_fixture(&path)?;
    let source = RasterSource::open(&path)?.into_iter().next().context("No image layer in test archive")?;
    assert!(!source.is_numeric());
    let request = request();
    let image = render(&renderer, request, Some(MapSource::Raster(source)), 1.0)?;
    assert_eq!(pixels(&image)?[48 * 128 + 64], [0, 255, 0, 255]);
    let cleared = render(&renderer, request, None, 1.0)?;
    assert_eq!(pixels(&cleared)?[48 * 128 + 64], BACKGROUND);
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_queries_a_local_vector_feature() -> Result<()> {
    let renderer = worker()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("point.geojson");
    std::fs::write(
        &path,
        r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[0,20]},"properties":{"name":"local landmark"}}]}"#,
    )?;
    let source = VectorSource::open(&path)?
        .and_then(|sources| sources.into_iter().next())
        .context("No test vector layer")?;
    let request = request();
    let source_id = source.id();
    let image = render(&renderer, request, Some(MapSource::Vector(source, "#00ff00".into())), 1.0)?;
    assert_eq!(pixels(&image)?[48 * 128 + 64], [0, 255, 0, 255]);
    renderer.query_features(1, request, source_id, (64.0, 48.0));
    let result = receive(&renderer.feature_results())?.into_features().map_err(anyhow::Error::msg)?;
    assert_eq!(result[0]["properties"]["name"], "local landmark");
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_recolors_cached_numeric_tiles_without_flashing_basemap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("restyle.tif");
    let source = open_gray_fixture(&path, GRAY_RANGE)?;
    let renderer = worker()?;
    let request = raster_request(&source);
    renderer.render_raster(request, Some(source.clone()), 1.0, false, BasemapStyle::Empty, false)?;
    let initial = wait_for_frame(&renderer, "initial numeric frame", |frame, _| Ok(frame.settled))?;
    assert_numeric_columns(&initial, &source, COLUMN_VALUES).context("initial numeric frame")?;

    // Keep the worker, view and tile identity unchanged; a fresh file read cannot succeed.
    std::fs::remove_file(&path)?;
    assert_cached_recolors(&renderer, request, &source)
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_retains_cached_raster_across_local_basemap_reload() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reload.tif");
    let source = open_gray_fixture(&path, GRAY_RANGE)?;
    let request = raster_request(&source);
    let renderer = worker()?;
    renderer.render_raster(request, Some(source.clone()), 1.0, true, BasemapStyle::Dark, false)?;
    let first = wait_for_frame(&renderer, "local background", |frame, _| Ok(frame.settled))?;
    assert_eq!(pixels(&first)?[0], BACKGROUND);
    assert_numeric_columns(&first, &source, COLUMN_VALUES)?;

    std::fs::remove_file(&path)?;
    let reloaded = render(&renderer, request, Some(MapSource::Raster(source.clone())), 1.0)?;
    assert_ne!(pixels(&reloaded)?[0], BACKGROUND);
    assert_numeric_columns(&reloaded, &source, COLUMN_VALUES)
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_extrudes_above_the_pitched_raster_footprint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = open_gray_fixture(&dir.path().join("extrude.tif"), (0.0, 96.0))?;
    let mut request = raster_request(&source);
    request.camera.tilt(-100.0);
    assert_pitched_extrusion(&worker()?, request, &source)
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_draws_and_clears_numeric_tile_boundaries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = open_gray_fixture(&dir.path().join("debug.tif"), GRAY_RANGE)?;
    let request = raster_request(&source);
    let renderer = worker()?;
    for enabled in [false, true, false] {
        assert_tile_debug(&renderer, request, &source, enabled)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a native graphics device"]
fn rust_worker_advances_playback_to_a_different_visible_band() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let next_values = [160.0, 224.0];
    let bands = open_numeric_fixture(&dir.path().join("playback.tif"), &[COLUMN_VALUES, next_values])?;
    let source = bands[0].restyled(ColorMapPreset::Gray, GRAY_RANGE)?;
    let style = PlaybackStyle::default().with_palette(source.palette()).with_range(source.range())?;
    let command = PlaybackRequest::for_dataset(&bands)
        .context("Expected a playable two-band raster")?
        .with_style(style);
    let request = raster_request(&source);
    let renderer = worker()?;
    let initial = render(&renderer, request, Some(MapSource::Multiband(bands[0].clone(), command.clone())), 1.0)?;
    assert_numeric_columns(&initial, &source, COLUMN_VALUES).context("paused first band")?;

    let advanced = play_to_second_band(&renderer, request, command)?;
    assert_numeric_columns(&advanced, &source, next_values).context("actively playing second band")
}

/// Times each palette edit until the first readback showing the new color.
#[test]
#[ignore = "release-build benchmark; requires a graphics device"]
fn benchmark_cached_raster_restyle_latency() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("latency.tif");
    let source = open_gray_fixture(&path, GRAY_RANGE)?;
    let mut request = request();
    request.viewport.width = NonZeroU32::new(1920).unwrap();
    request.viewport.height = NonZeroU32::new(1080).unwrap();
    request.camera = MapCamera::fit_bounds(source.viewport_bounds(), 1920.0, 1080.0);
    let recolored = source.restyled(ColorMapPreset::Turbo, GRAY_RANGE)?;
    let renderer = worker()?;
    let initial = render(&renderer, request, Some(MapSource::Raster(Arc::clone(&source))), 1.0)?;
    assert_numeric_columns(&initial, &source, COLUMN_VALUES).context("warming the cached restyle benchmark")?;
    drop(initial);

    report_restyle_latency(&renderer, request, &[source, recolored])
}

fn report_restyle_latency(renderer: &MapRenderer, request: MapRequest, sources: &[Arc<RasterSource>; 2]) -> Result<()> {
    const SAMPLES: usize = 30;
    let width = request.viewport.width.get() as usize;
    let index = request.viewport.height.get() as usize / 2 * width + 3 * width / 5;
    let mut times = Vec::with_capacity(SAMPLES);
    for step in 1..=SAMPLES {
        let source = &sources[step % sources.len()];
        let color = source.legend().color_for_value(f64::from(COLUMN_VALUES[1]), None);
        let started = Instant::now();
        renderer.render_raster(request, Some(Arc::clone(source)), 1.0, true, BasemapStyle::Empty, false)?;

        wait_for_frame(renderer, "cached restyle", |_, image| {
            let pixel = pixels(image)?[index];
            Ok(pixel
                .iter()
                .zip([color.b, color.g, color.r, 255])
                .all(|(actual, target)| actual.abs_diff(target) <= 4))
        })?;
        times.push(started.elapsed());
    }
    times.sort_unstable();
    let median = times[SAMPLES.div_ceil(2) - 1];
    let p95 = times[(SAMPLES * 95).div_ceil(100) - 1];
    eprintln!("mln-rs cached raster restyle at 1920×1080 (n={SAMPLES}): median {median:?}, p95 {p95:?}");
    Ok(())
}

fn assert_cached_recolors(renderer: &MapRenderer, request: MapRequest, source: &RasterSource) -> Result<()> {
    let range = (0.0, 160.0);
    let ranged = source.restyled(ColorMapPreset::Gray, range)?;
    assert_cached_restyle(renderer, request, &ranged, "range edit")?;
    let recolored = ranged.restyled(ColorMapPreset::Turbo, range)?;
    assert_cached_restyle(renderer, request, &recolored, "palette edit")
}

fn assert_cached_restyle(renderer: &MapRenderer, request: MapRequest, styled: &Arc<RasterSource>, edit: &str) -> Result<()> {
    renderer.render_raster(request, Some(styled.clone()), 1.0, false, BasemapStyle::Empty, false)?;
    let image = wait_for_frame(renderer, edit, |frame, image| {
        // Inspect unsettled frames as well: the old or the new colors are OK, but not a blank overlay.
        ensure!(raster_pixel_count(pixels(image)?) > 100, "{edit} flashed the basemap");
        Ok(frame.settled)
    })?;
    assert_numeric_columns(&image, styled, COLUMN_VALUES).with_context(|| format!("settled {edit} after removing the file"))
}

fn assert_tile_debug(renderer: &MapRenderer, request: MapRequest, source: &Arc<RasterSource>, enabled: bool) -> Result<()> {
    renderer.render_raster(request, Some(source.clone()), 1.0, true, BasemapStyle::Empty, enabled)?;
    let image = wait_for_frame(renderer, "numeric tile debug toggle", |frame, _| {
        Ok(frame.settled && frame.tile_boundaries == enabled)
    })?;
    // The numeric layer draws yellow tile borders, not present in the gray raster or blue basemap.
    let borders = pixels(&image)?.iter().filter(|&&[b, g, r, _]| r > 180 && g > 130 && b < 80).count();
    if enabled {
        assert!(borders > 20, "Expected visible numeric tile borders, got {borders} yellow pixels");
    } else {
        assert_eq!(borders, 0, "Tile borders remained visible with debug disabled");
    }
    assert_numeric_columns(&image, source, COLUMN_VALUES)
}

fn play_to_second_band(renderer: &MapRenderer, request: MapRequest, command: PlaybackRequest) -> Result<Arc<RenderImage>> {
    let anchor = command.bands()[0].clone();
    let dataset = anchor.metadata().id;
    let playing = command.with_controls(0.0, 1, true, 2.0);
    // Reduced motion still advances playback, but gives unambiguous per-band colors.
    renderer.render_layer(request, Some(MapSource::Multiband(anchor, playing)), 1.0, true, BasemapStyle::Empty, false)?;
    wait_for_frame(renderer, "playback to reach the second band", |frame, _| {
        Ok(frame.playback.is_some_and(|playback| {
            playback.dataset_id() == dataset && playback.revision() == 1 && !playback.is_buffering() && (1.0..2.0).contains(&playback.position())
        }))
    })
}

fn assert_pitched_extrusion(renderer: &MapRenderer, request: MapRequest, source: &Arc<RasterSource>) -> Result<()> {
    let flat = render(renderer, request, Some(MapSource::Raster(source.clone())), 1.0)?;
    assert_numeric_columns(&flat, source, COLUMN_VALUES).context("pitched flat reference")?;
    let raised = render(renderer, request, Some(MapSource::Raster(source.with_extrusion(true, 5.0)?)), 1.0)?;
    let width = flat.size(0).width.0 as usize;
    let flat_top = pixels(&flat)?
        .chunks_exact(width)
        .position(|row| raster_pixel_count(row) >= 8)
        .context("No visible flat raster footprint")?;
    // Ignore the immediate flat edge; shading a flat quad cannot occupy this space.
    let raised_pixels = pixels(&raised)?
        .chunks_exact(width)
        .take(flat_top.saturating_sub(3))
        .map(raster_pixel_count)
        .sum::<usize>();
    ensure!(
        raised_pixels > 50,
        "Expected raised geometry above flat row {flat_top}, got {raised_pixels} pixels"
    );
    Ok(())
}

fn write_color_mbtiles_fixture(path: &Path) -> Result<()> {
    // Build the fixture directly so this test doesn't require a raster MBTiles driver.
    let db = sqlite::Connection::new(path, sqlite::AccessMode::Create)?;
    db.execute_sql_statements(
        "CREATE TABLE metadata (name TEXT, value TEXT);
        INSERT INTO metadata VALUES ('format','png'), ('bounds','-180,-85,180,85'), ('minzoom','0'), ('maxzoom','0');
        CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);",
    )?;
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 255, 0, 255])).write_to(&mut png, image::ImageFormat::Png)?;
    let mut insert = db.prepare_statement("INSERT INTO tiles VALUES (0,0,0,?1) RETURNING zoom_level")?;
    insert.bind_blob(1, png.get_ref())?;
    ensure!(insert.next().is_some(), "Could not create fixture tile: {}", db.last_error());
    Ok(())
}

fn open_gray_fixture(path: &Path, range: (f32, f32)) -> Result<Arc<RasterSource>> {
    open_numeric_fixture(path, &[COLUMN_VALUES])?.remove(0).restyled(ColorMapPreset::Gray, range)
}

fn open_numeric_fixture(path: &Path, bands: &[[f32; 2]]) -> Result<Vec<Arc<RasterSource>>> {
    const SIDE: usize = 64;
    const EXTENT: f64 = 1_000_000.0;
    // Center at a Mercator tile intersection, with large constant interiors for color and silhouette checks.
    let bounds = [-EXTENT, -EXTENT, EXTENT, EXTENT];
    let dataset = crate::raster_fixture::square(SIDE, bands.len(), 3857, bounds, false, |band, x, _| bands[band - 1][usize::from(x >= SIDE / 2)])?;
    crate::raster_fixture::write(path, &dataset)?;
    RasterSource::open(path)
}

fn raster_request(source: &RasterSource) -> MapRequest {
    let mut request = request();
    let viewport = request.viewport;
    request.camera = MapCamera::fit_bounds(source.viewport_bounds(), f64::from(viewport.width.get()), f64::from(viewport.height.get()));
    request
}

fn assert_numeric_columns(image: &RenderImage, source: &RasterSource, values: [f32; 2]) -> Result<()> {
    let expected = values.map(|value| {
        let color = source.legend().color_for_value(value, None);
        [color.b, color.g, color.r, 255]
    });
    let width = image.size(0).width.0 as usize;
    let mut counts = [0; 2];
    for (index, pixel) in pixels(image)?.iter().enumerate() {
        let half = usize::from(index % width >= width / 2);
        if pixel.iter().zip(expected[half]).all(|(actual, target)| actual.abs_diff(target) <= 4) {
            counts[half] += 1;
        }
    }
    ensure!(
        counts.into_iter().all(|count| count > 256),
        "Expected both numeric columns in colors {expected:?}; matching pixels: {counts:?}"
    );
    Ok(())
}

fn raster_pixel_count(pixels: &[[u8; 4]]) -> usize {
    pixels.iter().filter(|&&pixel| pixel != BACKGROUND).count()
}

fn worker() -> Result<MapRenderer> {
    MapRenderer::with_test_style(STYLE)
}

fn request() -> MapRequest {
    MapRequest {
        viewport: Viewport {
            width: NonZeroU32::new(128).unwrap(),
            height: NonZeroU32::new(96).unwrap(),
            scale: 1.0,
        },
        camera: MapCamera::default(),
    }
}

fn render(renderer: &MapRenderer, request: MapRequest, source: Option<MapSource>, opacity: f32) -> Result<Arc<RenderImage>> {
    renderer.render_layer(request, source, opacity, true, BasemapStyle::Empty, false)?;
    wait_for_frame(renderer, "settled map frame", |frame, _| Ok(frame.settled))
}

fn wait_for_frame(renderer: &MapRenderer, operation: &str, mut accept: impl FnMut(&MapFrame, &RenderImage) -> Result<bool>) -> Result<Arc<RenderImage>> {
    let frames = renderer.frames();
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        let frame = receive_until(&frames, deadline).with_context(|| format!("waiting for {operation}"))?;
        let image = frame
            .output
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{operation}: {error:#}"))?
            .image()
            .context("Expected an offscreen image")?;
        if accept(&frame, image)? {
            return frame.output.and_then(FrameOutput::into_image);
        }
    }
}

fn receive<T>(receiver: &async_channel::Receiver<T>) -> Result<T> {
    receive_until(receiver, Instant::now() + FRAME_TIMEOUT)
}

fn receive_until<T>(receiver: &async_channel::Receiver<T>, deadline: Instant) -> Result<T> {
    loop {
        ensure!(Instant::now() < deadline, "map renderer worker timed out");
        match receiver.try_recv() {
            Ok(value) => return Ok(value),
            Err(async_channel::TryRecvError::Closed) => anyhow::bail!("map renderer worker disconnected"),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

fn pixels(image: &RenderImage) -> Result<&[[u8; 4]]> {
    Ok(image.as_bytes(0).context("Missing rendered pixels")?.as_chunks::<4>().0)
}
