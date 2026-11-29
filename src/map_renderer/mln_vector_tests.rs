use crate::map_renderer::FrameOutput;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use gdal::DriverManager;
use gdal::spatial_ref::{AxisMappingStrategy, SpatialRef};
use gdal::vector::{Feature, Geometry, Layer, LayerAccess as _, LayerOptions, OGRFieldType, OGRwkbGeometryType};

use super::super::{BasemapStyle, MapRenderer, MapRequest, MapSource, Viewport};
use crate::map_camera::MapCamera;
use crate::vector_source::VectorSource;

const STYLE: &str = r##"{"version":8,"sources":{},"layers":[{"id":"background","type":"background","paint":{"background-color":"#2468ac"}}]}"##;
const BACKGROUND: [u8; 4] = [172, 104, 36, 255]; // GPUI pixels are BGRA.
const VECTOR_FILL: [u8; 4] = [0, 255, 0, 255];
const LAYER: &str = "landmarks";
const LANDMARK: &str = "archive landmark";
const WIDTH: u32 = 128;
const HEIGHT: u32 = 96;
const TIMEOUT: Duration = Duration::from_secs(30);

#[test]
#[ignore = "requires a native graphics device"]
fn vector_mbtiles_renders_and_queries() -> Result<()> {
    assert_archive_renders_and_queries("MBTiles")
}

#[test]
#[ignore = "requires a native graphics device"]
fn vector_pmtiles_renders_and_queries() -> Result<()> {
    assert_archive_renders_and_queries("PMTiles")
}

fn assert_archive_renders_and_queries(driver: &str) -> Result<()> {
    let directory = tempfile::tempdir()?;
    // Exercise URL encoding as well as tile loading, without changing the app's URL.
    let path = directory.path().join(format!("vector # café.{}", driver.to_ascii_lowercase()));
    write_archive(&path, driver).with_context(|| format!("Creating {driver} fixture"))?;
    let source = VectorSource::open(&path)?
        .and_then(|sources| sources.into_iter().find(|source| source.name() == LAYER))
        .with_context(|| format!("Expected {driver} layer {LAYER}"))?;
    let tile_url = source.tile_url().context("Archive fixture must stay tiled")?;
    assert_render_and_query(&source).with_context(|| format!("{driver} ({tile_url})"))
}

fn write_archive(path: &Path, driver: &str) -> Result<()> {
    let mut dataset = DriverManager::get_driver_by_name(driver)?.create_vector_only(path)?;
    let mut wgs84 = SpatialRef::from_epsg(4326)?;
    wgs84.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let layer = dataset.create_layer(LayerOptions {
        name: LAYER,
        srs: Some(&wgs84),
        ty: OGRwkbGeometryType::wkbPolygon,
        options: None,
    })?;
    write_landmark(&layer)?;
    dataset.close().context("Finalizing vector archive")
}

fn write_landmark(layer: &Layer<'_>) -> Result<()> {
    layer.create_defn_fields(&[("name", OGRFieldType::OFTString)])?;
    let mut feature = Feature::new(layer.defn())?;
    feature.set_field_string(layer.defn().field_index("name")?, LANDMARK)?;
    feature.set_geometry(Geometry::from_wkt("POLYGON ((15 15, 25 15, 25 25, 15 25, 15 15))")?)?;
    feature.create(layer).context("Writing landmark feature")
}

fn assert_render_and_query(source: &Arc<VectorSource>) -> Result<()> {
    let renderer = MapRenderer::with_test_style(STYLE)?;
    let request = MapRequest {
        viewport: Viewport {
            width: NonZeroU32::new(WIDTH).unwrap(),
            height: NonZeroU32::new(HEIGHT).unwrap(),
            scale: 1.0,
        },
        // Sample well inside the polygon and outside it, not on antialiased edges.
        camera: MapCamera::fit_bounds([15.0, 15.0, 25.0, 25.0], f64::from(WIDTH), f64::from(HEIGHT)),
    };
    let source_id = source.id();
    renderer.render_layer(
        request,
        Some(MapSource::Vector(Arc::clone(source), "#00ff00".into())),
        1.0,
        true,
        BasemapStyle::Empty,
        false,
    )?;
    assert_archive_pixels(&renderer, source_id)?;

    let revision = 1;
    renderer.query_features(revision, request, source_id, (f64::from(WIDTH / 2), f64::from(HEIGHT / 2)));
    let result = receive_until(&renderer.feature_results(), Instant::now() + TIMEOUT).context("Waiting for feature query")?;
    assert_eq!(result.revision(), revision);
    let features = result.into_features().map_err(anyhow::Error::msg)?;
    ensure!(
        features.iter().any(|feature| feature["properties"]["name"] == LANDMARK),
        "Expected the archive landmark under the viewport center; got {features:?}"
    );
    Ok(())
}

fn assert_archive_pixels(renderer: &MapRenderer, source_id: u64) -> Result<()> {
    let frames = renderer.frames();
    let deadline = Instant::now() + TIMEOUT;
    let image = loop {
        let frame = receive_until(&frames, deadline).context("Waiting for settled vector archive frame")?;
        let image = frame.output.and_then(FrameOutput::into_image).context("Rendering vector archive")?;
        if frame.settled && frame.vector_layer_id == Some(source_id) {
            break image;
        }
    };
    assert_eq!(image.size(0).width.0, WIDTH as i32);
    assert_eq!(image.size(0).height.0, HEIGHT as i32);
    let pixels = image.as_bytes(0).context("Missing rendered pixels")?.as_chunks::<4>().0;
    let center = ((HEIGHT / 2) * WIDTH + WIDTH / 2) as usize;
    ensure!(
        pixels.get(center) == Some(&VECTOR_FILL),
        "Archive did not paint the viewport center: {:?}",
        pixels.get(center)
    );
    ensure!(
        pixels.first() == Some(&BACKGROUND),
        "Expected background outside the polygon: {:?}",
        pixels.first()
    );
    Ok(())
}

fn receive_until<T>(receiver: &async_channel::Receiver<T>, deadline: Instant) -> Result<T> {
    while Instant::now() < deadline {
        match receiver.try_recv() {
            Ok(value) => return Ok(value),
            Err(async_channel::TryRecvError::Closed) => bail!("Map renderer worker disconnected"),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    bail!("Map renderer worker timed out")
}
