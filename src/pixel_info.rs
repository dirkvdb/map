use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use geo::{AnyDenseArray, Coordinate, GeoReference, RasterScale, Tile, crs};
use gpui_kit::component::ActiveTheme;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, Task, TestSupportExt, Window,
    div,
};
use raster_tile::RasterTileIO;
use tiler::{DynamicTileProvider, LayerId, LayerSourceType, TileFormat, TileRequest, WarpingTileProvider};

use crate::raster_source::RasterSource;

const MAX_CACHED_TILES: usize = 16;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Numeric tiles stay on the UI side for immediate, memory-only lookups while
/// other tiles load in the background. Palette/range changes do not invalidate them.
#[derive(Default)]
struct PixelValueCache {
    tiles: VecDeque<CachedTile>,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TileKey {
    layer: LayerId,
    tile: Tile,
    dpi: u8,
}

struct CachedTile {
    other: Option<Box<CachedTile>>,
    key: TileKey,
    reference: GeoReference,
    data: Result<Option<AnyDenseArray>, String>,
}

impl CachedTile {
    fn load(source: &RasterSource, key: TileKey) -> Self {
        let start = Instant::now();
        let metadata = source.metadata();
        let tile_size = metadata.tile_size.unwrap_or(Tile::TILE_SIZE);
        let request = TileRequest {
            tile: key.tile,
            dpi_ratio: key.dpi,
            tile_size,
            tile_format: TileFormat::RasterTile,
        };
        let data = Self::read(source, &request).map_err(|error| {
            log::error!("Couldn’t read the raster pixel tile: {error:#}");
            format!("{error:#}")
        });
        log::debug!("Pixel tile {key:?} loaded in {:?}", start.elapsed());
        let reference = data
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|data| Self::tile_reference(key.tile, data))
            .unwrap_or_default();
        let other = source.diff.as_ref().map(|other| {
            let dpi = if other.metadata().supports_dpi_ratio { key.dpi } else { 1 };
            Box::new(Self::load(
                other,
                TileKey {
                    layer: other.metadata().id,
                    dpi,
                    ..key
                },
            ))
        });
        Self { key, reference, data, other }
    }

    fn tile_reference(tile: Tile, data: &AnyDenseArray) -> GeoReference {
        let bounds = tile.web_mercator_bounds();
        // Derive cell sizes directly: zoom-based helpers assume power-of-two
        // resolutions and misregister DPI 3/4 samples and larger COG tiles.
        let cell_size = geo::CellSize::new(bounds.width() / f64::from(data.columns().0), -bounds.height() / f64::from(data.rows().0));
        GeoReference::with_top_left_origin(
            "EPSG:3857",
            geo::RasterSize::with_rows_cols(data.rows(), data.columns()),
            bounds.top_left(),
            cell_size,
            Some(f64::NAN),
        )
    }

    fn read(source: &RasterSource, request: &TileRequest) -> Result<Option<AnyDenseArray>> {
        let metadata = source.metadata();
        // Use the same native COG reader/GDAL fallback as the map tiles.
        let raw = DynamicTileProvider::get_tile_for_layer(metadata, request).or_else(|error| {
            if metadata.source_format == LayerSourceType::CloudOptimizedGeoTiff {
                WarpingTileProvider::tile(metadata, request)
            } else {
                Err(error)
            }
        })?;
        if raw.data.is_empty() {
            Ok(None)
        } else {
            Ok(Some(AnyDenseArray::from_raster_tile_bytes(&raw.data)?))
        }
    }

    fn value(&self, coordinate: Coordinate) -> PixelValue {
        match &self.data {
            Ok(Some(data)) => {
                let point = crs::lat_lon_to_web_mercator(coordinate);
                if !point.x().is_finite() || !point.y().is_finite() {
                    return PixelValue::NoData;
                }
                let cell = self.reference.point_to_cell(point);
                // Tile selection and projection can round opposite ways at an
                // edge. Check each axis before flattening the cell to an index.
                if !(0..data.rows().0).contains(&cell.row) || !(0..data.columns().0).contains(&cell.col) {
                    return PixelValue::NoData;
                }
                data.cell_value::<f64>(cell)
                    .filter(|value| value.is_finite())
                    .map_or(PixelValue::NoData, PixelValue::Data)
            }
            Ok(None) => PixelValue::NoData,
            Err(_) => PixelValue::Unavailable,
        }
    }

    fn display_sample(&self, request: &SampleRequest) -> PixelSample {
        let first = self.value(request.coordinate).scaled(request.scale);
        let Some(other) = &request.source.diff else {
            return PixelSample::single(first);
        };
        // Sample at the first pixel's center like the shader. An empty tile has no grid.
        let center = if matches!(self.data, Ok(Some(_))) {
            let cell = self.reference.point_to_cell(crs::lat_lon_to_web_mercator(request.coordinate));
            crs::web_mercator_to_lat_lon(self.reference.cell_center(cell))
        } else {
            request.coordinate
        };
        let second = self
            .other
            .as_ref()
            .map_or(PixelValue::Unavailable, |tile| tile.value(center).scaled(other.scale()));
        PixelSample::pair(first, second)
    }

    fn bytes(&self) -> usize {
        self.other.as_ref().map_or(0, |tile| tile.bytes())
            + self.data.as_ref().ok().and_then(|data| data.as_ref()).map_or(0, |data| {
                data.rows().0 as usize * data.columns().0 as usize * usize::from(data.data_type().bytes())
            })
    }
}

impl PixelValueCache {
    fn contains(&self, key: TileKey) -> bool {
        self.tiles.iter().any(|tile| tile.key == key)
    }

    fn lookup(&mut self, request: &SampleRequest) -> Option<PixelSample> {
        if !request.is_on_raster() {
            return Some(request.placeholder(PixelValue::NoData));
        }
        let key = request.key();
        let ix = self.tiles.iter().position(|tile| tile.key == key)?;
        let tile = self.tiles.remove(ix)?;
        // Keep cached samples raw; nodata must be rejected before applying even a zero scale.
        let value = tile.display_sample(request);
        self.tiles.push_back(tile);
        Some(value)
    }

    fn insert(&mut self, tile: CachedTile) {
        self.bytes += tile.bytes();
        self.tiles.push_back(tile);
        while self.tiles.len() > 1 && (self.tiles.len() > MAX_CACHED_TILES || self.bytes > MAX_CACHE_BYTES) {
            if let Some(evicted) = self.tiles.pop_front() {
                self.bytes -= evicted.bytes();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PixelValue {
    CoordinatesOnly,
    Loading,
    Data(f64),
    NoData,
    Unavailable,
}

impl PixelValue {
    fn finite(value: f64) -> Self {
        if value.is_finite() { Self::Data(value) } else { Self::NoData }
    }

    fn scaled(self, scale: RasterScale) -> Self {
        match self {
            Self::Data(raw) => Self::finite(raw * scale.scale + scale.offset),
            other => other,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Data(value) => format!("{value:.2}"),
            Self::NoData => "No data".into(),
            Self::Unavailable => "Unavailable".into(),
            Self::Loading | Self::CoordinatesOnly => "—".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PixelSample {
    value: PixelValue,
    inputs: Option<[PixelValue; 2]>,
}

impl PixelSample {
    fn single(value: PixelValue) -> Self {
        Self { value, inputs: None }
    }

    fn pair(first: PixelValue, second: PixelValue) -> Self {
        let value = match (first, second) {
            (PixelValue::Data(a), PixelValue::Data(b)) => PixelValue::finite(a - b),
            (PixelValue::Unavailable, _) | (_, PixelValue::Unavailable) => PixelValue::Unavailable,
            (PixelValue::Loading, _) => PixelValue::Loading,
            _ => PixelValue::NoData,
        };
        Self {
            value,
            inputs: Some([first, second]),
        }
    }
}

struct SampleRequest {
    source: Arc<RasterSource>,
    coordinate: Coordinate,
    dpi: u8,
    scale: RasterScale,
}

impl SampleRequest {
    fn key(&self) -> TileKey {
        let metadata = self.source.metadata();
        TileKey {
            layer: metadata.id,
            tile: Tile::for_coordinate(self.coordinate, metadata.max_zoom.clamp(0, 22)),
            dpi: if metadata.supports_dpi_ratio { self.dpi.clamp(1, 4) } else { 1 },
        }
    }

    fn placeholder(&self, value: PixelValue) -> PixelSample {
        if self.source.diff.is_some() {
            PixelSample::pair(value, value)
        } else {
            PixelSample::single(value)
        }
    }

    fn is_on_raster(&self) -> bool {
        self.source.metadata().bounds().contains_coordinate(&self.coordinate)
            || self
                .source
                .diff
                .as_ref()
                .is_some_and(|other| other.metadata().bounds().contains_coordinate(&self.coordinate))
    }

    fn can_retain_value(&self, source: &RasterSource, dpi: u8, scale: RasterScale) -> bool {
        if self.source.diff.is_some() || source.diff.is_some() || self.dpi != dpi || self.source.metadata().path != source.metadata().path {
            return false;
        }
        if self.source.metadata().id == source.metadata().id {
            self.scale == scale
        } else {
            // Band-specific coefficients can change while the display units stay the same.
            self.source.unscaling_enabled() == source.unscaling_enabled()
        }
    }
}

/// Owns cursor state and one tile read at a time. Current-position cache misses
/// take priority over neighboring-tile prefetches; mouse moves never queue reads.
pub struct PixelInfo {
    position: Option<(Coordinate, Option<LayerId>, u8)>,
    sample: PixelSample,
    cache: PixelValueCache,
    current: Option<SampleRequest>,
    neighborhood: Option<TileKey>,
    prefetch: VecDeque<TileKey>,
    task: Option<Task<()>>,
}

impl PixelInfo {
    pub fn new() -> Self {
        Self {
            position: None,
            sample: PixelSample::single(PixelValue::CoordinatesOnly),
            cache: PixelValueCache::default(),
            current: None,
            neighborhood: None,
            prefetch: VecDeque::new(),
            task: None,
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.position.take().is_some() {
            self.current = None;
            self.neighborhood = None;
            self.prefetch.clear();
            cx.notify();
        }
    }

    pub fn show(&mut self, coordinate: Coordinate, source: Option<Arc<RasterSource>>, dpi: u8, cx: &mut Context<Self>) {
        let scale = source.as_ref().map_or_else(RasterScale::default, |source| source.scale());
        self.show_with_scale(coordinate, source, dpi, scale, cx);
    }

    /// Samples a raw band using the effective display conversion without rebuilding its source.
    pub fn show_with_scale(&mut self, coordinate: Coordinate, source: Option<Arc<RasterSource>>, dpi: u8, scale: RasterScale, cx: &mut Context<Self>) {
        let position = (coordinate, source.as_ref().map(|source| source.metadata().id), dpi);
        // Display identity includes units; raw tile identity deliberately does not.
        let same_units = self.current.as_ref().map(|request| request.scale) == source.as_ref().filter(|source| source.is_numeric()).map(|_| scale);
        if self.position == Some(position) && same_units {
            return;
        }
        let keep_previous = self
            .current
            .as_ref()
            .zip(source.as_ref())
            .is_some_and(|(previous, source)| previous.can_retain_value(source, dpi, scale));
        self.position = Some(position);
        self.current = None;
        self.sample = match source {
            None => PixelSample::single(PixelValue::CoordinatesOnly),
            Some(source) if source.metadata().band_nr.is_none() => PixelSample::single(PixelValue::Unavailable),
            Some(source) => {
                let request = SampleRequest {
                    source,
                    coordinate,
                    dpi,
                    scale,
                };
                let value = self
                    .cache
                    .lookup(&request)
                    .or(keep_previous.then_some(self.sample))
                    .unwrap_or_else(|| request.placeholder(PixelValue::Loading));
                self.current = Some(request);
                value
            }
        };
        self.prepare_neighbors();
        self.start_load(cx);
        cx.notify();
    }

    fn prepare_neighbors(&mut self) {
        let key = self.current.as_ref().filter(|request| request.is_on_raster()).map(SampleRequest::key);
        if self.neighborhood == key {
            return;
        }
        self.neighborhood = key;
        self.prefetch.clear();
        let (Some(key), Some(request)) = (key, &self.current) else { return };
        let count = 1 << key.tile.z;
        // Edges first, then corners. Do not read tiles outside the raster bounds.
        for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)] {
            let tile = Tile {
                x: (key.tile.x + dx).rem_euclid(count),
                y: key.tile.y + dy,
                z: key.tile.z,
            };
            let neighbor = TileKey { tile, ..key };
            if (0..count).contains(&tile.y)
                && tile != key.tile
                && tile.bounds().intersects(&request.source.metadata().bounds())
                && !self.prefetch.contains(&neighbor)
            {
                self.prefetch.push_back(neighbor);
            }
        }
    }

    fn start_load(&mut self, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let Some(request) = self.current.as_ref().filter(|request| request.is_on_raster()) else {
            return;
        };
        let key = request.key();
        let next = if self.cache.contains(key) {
            self.prefetch.iter().copied().find(|key| !self.cache.contains(*key))
        } else {
            Some(key)
        };
        let Some(next) = next else { return };
        self.prefetch.retain(|key| *key != next);
        let source = request.source.clone();
        let work = cx.background_spawn(async move { CachedTile::load(&source, next) });
        self.task = Some(cx.spawn(async move |this, cx| {
            let tile = work.await;
            let _ = this.update(cx, |this, cx| this.finish_load(tile, cx));
        }));
    }

    fn finish_load(&mut self, tile: CachedTile, cx: &mut Context<Self>) {
        self.cache.insert(tile);
        self.task = None;
        // Sample the latest cursor from the completed tile, not the
        // coordinate that originally caused its load.
        if let Some(request) = &self.current
            && let Some(value) = self.cache.lookup(request)
            && self.sample != value
        {
            self.sample = value;
            cx.notify();
        }
        self.start_load(cx);
    }

    fn text(&self) -> Option<String> {
        let (coordinate, _, _) = self.position?;
        let coordinates = format!("Lat: {:.6}  Lon: {:.6}", coordinate.latitude, coordinate.longitude);
        if self.sample.inputs.is_some() || matches!(self.sample.value, PixelValue::CoordinatesOnly | PixelValue::Loading) {
            return Some(coordinates);
        }
        Some(format!("{coordinates}  {}", self.sample.value.label()))
    }

    fn diff_panel(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        self.position?;
        let [first, second] = self.sample.inputs?;
        let rows = [
            ("diff-raster-1", "Raster 1", first),
            ("diff-raster-2", "Raster 2", second),
            ("diff-value", "Diff", self.sample.value),
        ];
        Some(
            div()
                .id("diff-info")
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .text_xs()
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius_tokens().sm)
                .children(rows.map(|(id, label, value)| {
                    let text = value.label();
                    div()
                        .id(id)
                        .test_support()
                        .aria_label(format!("{label}: {text}"))
                        .flex()
                        .justify_between()
                        .gap_6()
                        .when(id == "diff-value", |row| {
                            row.border_t_1().border_color(cx.theme().border).pt_1().font_weight(FontWeight::SEMIBOLD)
                        })
                        .child(format!("{label}:"))
                        .child(text)
                })),
        )
    }
}

impl Render for PixelInfo {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut info = div().id("pixel-info").test_support();
        if let Some(text) = self.text() {
            info = info
                .aria_label(text.clone())
                .px_2()
                .py_1()
                .text_xs()
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius_tokens().sm)
                .child(text);
        }
        div().flex().flex_col().items_start().gap_2().children(self.diff_panel(cx)).child(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use inf::colormap::ColorMapPreset;

    #[test]
    fn initial_loading_shows_coordinates_without_placeholder_dots() {
        let mut info = PixelInfo::new();
        info.position = Some((Coordinate::latlon(51.0, 4.0), None, 1));
        info.sample.value = PixelValue::Loading;
        assert_eq!(info.text().as_deref(), Some("Lat: 51.000000  Lon: 4.000000"));
    }

    #[test]
    fn pixel_values_have_no_prefix() {
        let mut info = PixelInfo::new();
        info.position = Some((Coordinate::latlon(51.0, 4.0), None, 1));
        info.sample.value = PixelValue::Data(12.34);
        assert_eq!(info.text().as_deref(), Some("Lat: 51.000000  Lon: 4.000000  12.34"));
    }

    impl PixelValueCache {
        fn sample(&mut self, source: &Arc<RasterSource>, coordinate: Coordinate, dpi: u8) -> Result<Option<f64>> {
            let request = SampleRequest {
                source: source.clone(),
                coordinate,
                dpi,
                scale: source.scale(),
            };
            if self.lookup(&request).is_none() {
                self.insert(CachedTile::load(source, request.key()));
            }
            match self.lookup(&request).map(|sample| sample.value) {
                Some(PixelValue::Data(value)) => Ok(Some(value)),
                Some(PixelValue::NoData) => Ok(None),
                other => anyhow::bail!("Unexpected sample: {other:?}"),
            }
        }
    }

    #[test]
    fn diff_keeps_the_available_value_when_the_other_pixel_is_missing() {
        let sample = PixelSample::pair(PixelValue::NoData, PixelValue::Data(12.5));
        assert_eq!(sample.inputs, Some([PixelValue::NoData, PixelValue::Data(12.5)]));
        assert_eq!(sample.value, PixelValue::NoData);
    }

    #[test]
    fn diff_cursor_switches_bands_with_a_fixed_first_raster() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("reference.tif");
        let second = dir.path().join("series.tif");
        crate::raster_source::test_support::write_raster(&first, 4326, 1)?;
        crate::raster_source::test_support::write_raster(&second, 4326, 2)?;
        let bands = RasterSource::open_diff(&first, &second)?;
        let mut cache = PixelValueCache::default();
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        for (index, expected) in [(0, 0.0), (1, -10.0), (0, 0.0)] {
            assert_eq!(cache.sample(&bands[index], coordinate, 1)?, Some(expected));
        }
        Ok(())
    }

    #[test]
    fn diff_cursor_preserves_signed_scaled_values_after_restyling() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("first.tif");
        let second = dir.path().join("second.tif");
        for (path, offset) in [(&first, 3.0), (&second, 10.0)] {
            crate::raster_source::test_support::write_raster(path, 4326, 1)?;
            let dataset = gdal::Dataset::open_ex(
                path,
                gdal::DatasetOptions {
                    open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                    ..Default::default()
                },
            )?;
            dataset.rasterband(1)?.set_offset(offset)?;
        }
        let bands = RasterSource::open_diff(&first, &second)?;
        let diff = &bands[0];
        assert_eq!(diff.range(), diff.data_range());
        assert_eq!(diff.range().0, -diff.range().1);
        let styled = diff.restyled(ColorMapPreset::Blues, (-10.0, 10.0))?;
        let mut cache = PixelValueCache::default();
        assert_eq!(cache.sample(&styled, Coordinate::latlon(-0.15625, 0.15625), 1)?, Some(-7.0));
        Ok(())
    }

    #[test]
    fn sampling_tracks_bands_projection_dpi_and_ignores_display_styles() {
        let dir = tempfile::tempdir().unwrap();
        for epsg in [4326, 3857] {
            let path = dir.path().join(format!("raster-{epsg}.tif"));
            crate::raster_source::test_support::write_raster(&path, epsg, 2).unwrap();
            let sources = RasterSource::open(&path).unwrap();
            let coordinate = if epsg == 4326 {
                Coordinate::latlon(-0.15625, 0.15625)
            } else {
                crs::web_mercator_to_lat_lon(geo::Point::new(15625.0, -15625.0))
            };
            let mut cache = PixelValueCache::default();
            for dpi in [1, 2, 3, 4] {
                assert_eq!(cache.sample(&sources[0], coordinate, dpi).unwrap(), Some(74.0), "EPSG {epsg}, DPI {dpi}");
                assert_eq!(cache.sample(&sources[1], coordinate, dpi).unwrap(), Some(84.0));
            }
            let restyled = sources[1].restyled(ColorMapPreset::Blues, (0.0, 1.0)).unwrap();
            assert_eq!(cache.sample(&restyled, coordinate, 2).unwrap(), Some(84.0));
        }
    }

    #[test]
    fn cached_tile_sampling_rejects_outside_cells_and_nonfinite_coordinates() {
        let reference = GeoReference::with_top_left_origin(
            "EPSG:3857",
            geo::RasterSize::with_rows_cols(geo::Rows(4), geo::Columns(4)),
            geo::Point::new(0.0, 1000.0),
            geo::CellSize::square(100.0),
            None::<f64>,
        );
        let data = AnyDenseArray::filled_with(
            Some(42.0),
            geo::ArrayMetadata::sized_with_nodata(reference.raster_size(), None),
            geo::ArrayDataType::Float32,
        );
        let tile = CachedTile {
            other: None,
            key: TileKey {
                layer: LayerId::new(1),
                tile: Tile { x: 2, y: 1, z: 2 },
                dpi: 1,
            },
            reference,
            data: Ok(Some(data)),
        };
        let inside = crs::web_mercator_to_lat_lon(tile.reference.cell_center(geo::Cell::from_row_col(1, 1)));
        assert_eq!(tile.value(inside), PixelValue::Data(42.0));
        for (row, col) in [(-1, 1), (4, 1), (1, -1), (1, 4)] {
            let coordinate = crs::web_mercator_to_lat_lon(tile.reference.cell_center(geo::Cell::from_row_col(row, col)));
            assert_eq!(tile.value(coordinate), PixelValue::NoData, "Cell ({row}, {col})");
        }
        for coordinate in [
            Coordinate::latlon(f64::NAN, 0.0),
            Coordinate::latlon(0.0, f64::NAN),
            Coordinate::latlon(90.0, 0.0),
        ] {
            assert_eq!(tile.value(coordinate), PixelValue::NoData);
        }
    }

    #[test]
    fn sampling_applies_per_band_scale_and_offset_without_changing_cached_raw_values_or_style_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scaled.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 2).unwrap();
        let dataset = gdal::Dataset::open_ex(
            &path,
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        for (band_nr, scale, offset) in [(1, 2.5, -11.0), (2, -0.5, 7.0)] {
            let mut band = dataset.rasterband(band_nr).unwrap();
            band.set_scale(scale).unwrap();
            band.set_offset(offset).unwrap();
        }
        drop(dataset);
        let sources = RasterSource::open(&path).unwrap();
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        let mut cache = PixelValueCache::default();
        for dpi in [1, 2] {
            for (source, raw, physical) in [(&sources[0], 74.0, 174.0), (&sources[1], 84.0, -35.0)] {
                assert_eq!(cache.sample(source, coordinate, dpi).unwrap(), Some(physical));
                let request = SampleRequest {
                    source: source.clone(),
                    coordinate,
                    dpi,
                    scale: source.scale(),
                };
                let key = request.key();
                let tile = cache.tiles.iter().find(|tile| tile.key == key).unwrap();
                assert_eq!(tile.value(coordinate), PixelValue::Data(raw));
                let retained_tiles = cache.tiles.len();
                let retained_bytes = cache.bytes;
                let restyled = source.restyled(ColorMapPreset::Blues, (0.0, 1.0)).unwrap();
                assert_eq!(restyled.metadata().id, source.metadata().id);
                assert_eq!(cache.sample(&restyled, coordinate, dpi).unwrap(), Some(physical));
                let raw_source = restyled.with_unscaling(false).unwrap();
                assert_eq!(cache.sample(&raw_source, coordinate, dpi).unwrap(), Some(raw));
                assert_eq!(
                    cache.sample(&raw_source.with_unscaling(true).unwrap(), coordinate, dpi).unwrap(),
                    Some(physical)
                );
                assert_eq!((cache.tiles.len(), cache.bytes), (retained_tiles, retained_bytes));
                let tile = cache.tiles.iter().find(|tile| tile.key == key).unwrap();
                assert_eq!(tile.value(coordinate), PixelValue::Data(raw));
            }
        }
    }

    #[test]
    fn sampling_rejects_nonfinite_physical_values_without_changing_the_cached_raw_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scaled.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
        let dataset = gdal::Dataset::open_ex(
            &path,
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        let mut band = dataset.rasterband(1).unwrap();
        band.set_scale(2.0).unwrap();
        band.set_offset(17.0).unwrap();
        drop(dataset);
        let source = RasterSource::open(&path).unwrap().remove(0);
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        let request = SampleRequest {
            scale: source.scale(),
            source,
            coordinate,
            dpi: 1,
        };
        let mut tile = CachedTile::load(&request.source, request.key());
        // The fixture is Float32; inject a finite Float64 sample that overflows only after conversion.
        let metadata = *tile.data.as_ref().unwrap().as_ref().unwrap().metadata();
        tile.data = Ok(Some(AnyDenseArray::filled_with(Some(f64::MAX), metadata, geo::ArrayDataType::Float64)));
        assert_eq!(tile.value(coordinate), PixelValue::Data(f64::MAX));
        let mut cache = PixelValueCache::default();
        cache.insert(tile);
        assert_eq!(cache.lookup(&request), Some(PixelSample::single(PixelValue::NoData)));
        assert_eq!(cache.tiles.front().unwrap().value(coordinate), PixelValue::Data(f64::MAX));
    }

    #[test]
    fn scaled_sampling_preserves_nodata_and_maps_valid_raw_zero_to_the_offset() {
        let dir = tempfile::tempdir().unwrap();
        for scale in [0.0, 2.5, -0.5] {
            let path = dir.path().join(format!("scaled-{scale}.tif"));
            crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
            let dataset = gdal::Dataset::open_ex(
                &path,
                gdal::DatasetOptions {
                    open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut band = dataset.rasterband(1).unwrap();
            band.set_scale(scale).unwrap();
            band.set_offset(17.0).unwrap();
            band.write((32, 32), (1, 1), &mut gdal::raster::Buffer::new((1, 1), vec![0.0_f32])).unwrap();
            drop(dataset);
            let source = RasterSource::open(&path).unwrap().remove(0);
            let mut cache = PixelValueCache::default();
            assert_eq!(
                cache.sample(&source, Coordinate::latlon(-0.15625, 0.15625), 1).unwrap(),
                Some(17.0),
                "Scale {scale}"
            );
            assert_eq!(cache.sample(&source, Coordinate::latlon(-0.15625, -8.59375), 1).unwrap(), None, "Scale {scale}");
            assert_eq!(cache.sample(&source, Coordinate::latlon(30.0, 30.0), 1).unwrap(), None, "Scale {scale}");
        }
    }

    #[test]
    fn nodata_and_outside_extent_return_no_value_but_zero_is_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
        let dataset = gdal::Dataset::open_ex(
            &path,
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        dataset
            .rasterband(1)
            .unwrap()
            .write((32, 32), (1, 1), &mut gdal::raster::Buffer::new((1, 1), vec![0.0_f32]))
            .unwrap();
        drop(dataset);
        let source = RasterSource::open(&path).unwrap().remove(0);
        let mut cache = PixelValueCache::default();
        assert_eq!(cache.sample(&source, Coordinate::latlon(-0.15625, 0.15625), 1).unwrap(), Some(0.0));
        assert_eq!(cache.sample(&source, Coordinate::latlon(-0.15625, -8.59375), 1).unwrap(), None);
        assert_eq!(cache.sample(&source, Coordinate::latlon(30.0, 30.0), 1).unwrap(), None);
    }

    #[gpui_kit::test]
    fn uncached_moves_keep_the_previous_value_until_the_new_sample_arrives(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 2).unwrap();
        let sources = RasterSource::open(&path).unwrap();
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(Coordinate::latlon(-0.15625, 0.15625), Some(sources[0].clone()), 1, cx);
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                assert_eq!(info.sample.value, PixelValue::Data(74.0));
                // Simulate eviction so the next position requires a background read.
                info.cache = PixelValueCache::default();
                info.show(Coordinate::latlon(-0.15625, 0.46875), Some(sources[0].clone()), 1, cx);
                assert!(info.task.is_some());
                assert_eq!(info.text().as_deref(), Some("Lat: -0.156250  Lon: 0.468750  74.00"));
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                assert_eq!(info.sample.value, PixelValue::Data(75.0));
                info.show(Coordinate::latlon(-0.15625, 0.46875), Some(sources[1].clone()), 1, cx);
                assert_eq!(
                    info.sample.value,
                    PixelValue::Data(75.0),
                    "Keep the previous value while another band in the same dataset loads"
                );
            })
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| info.read(cx).sample.value), PixelValue::Data(85.0));
    }

    #[gpui_kit::test]
    fn uncached_dataset_changes_do_not_keep_the_previous_value(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.tif");
        let second = dir.path().join("second.tif");
        crate::raster_source::test_support::write_raster(&first, 4326, 1).unwrap();
        crate::raster_source::test_support::write_raster(&second, 4326, 1).unwrap();
        let first = RasterSource::open(&first).unwrap().remove(0);
        let second = RasterSource::open(&second).unwrap().remove(0);
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| info.update(cx, |info, cx| info.show(coordinate, Some(first), 1, cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                assert_eq!(info.sample.value, PixelValue::Data(74.0));
                info.show(coordinate, Some(second), 1, cx);
                assert_eq!(
                    info.sample.value,
                    PixelValue::Loading,
                    "A different dataset must not inherit the previous dataset's value"
                );
            });
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| info.read(cx).sample.value), PixelValue::Data(74.0));
    }

    #[gpui_kit::test]
    fn same_point_unscaling_changes_refresh_cached_values_without_rereading(cx: &mut TestAppContext) {
        for (scale, offset, physical) in [(2.5, -11.0, 174.0), (-0.5, 7.0, -30.0), (0.0, 12.0, 12.0), (1.0, 0.0, 74.0)] {
            assert_same_point_unscaling_change(cx, scale, offset, physical);
        }
    }

    fn assert_same_point_unscaling_change(cx: &mut TestAppContext, scale: f64, offset: f64, physical: f64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scaled.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
        let dataset = gdal::Dataset::open_ex(
            &path,
            gdal::DatasetOptions {
                open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE | gdal::GdalOpenFlags::GDAL_OF_RASTER,
                ..Default::default()
            },
        )
        .unwrap();
        let mut band = dataset.rasterband(1).unwrap();
        band.set_scale(scale).unwrap();
        band.set_offset(offset).unwrap();
        dataset.close().unwrap();
        let source = RasterSource::open(&path).unwrap().remove(0);
        let raw = source.with_unscaling(false).unwrap();
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(coordinate, Some(source.clone()), 1, cx);
                assert!(info.task.is_some());
                // The in-flight raw read must publish in the newest units.
                info.show(coordinate, Some(raw.clone()), 1, cx);
            })
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| info.read(cx).sample.value), PixelValue::Data(74.0));
        std::fs::remove_file(&path).unwrap();
        cx.update(|cx| info.update(cx, |info, cx| assert_cached_unscaling_toggles(info, &source, &raw, coordinate, physical, cx)));
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| info.read(cx).sample.value), PixelValue::Data(physical));
    }

    fn assert_cached_unscaling_toggles(
        info: &mut PixelInfo,
        source: &Arc<RasterSource>,
        raw: &Arc<RasterSource>,
        coordinate: Coordinate,
        physical: f64,
        cx: &mut Context<PixelInfo>,
    ) {
        let retained_tiles = info.cache.tiles.len();
        let retained_bytes = info.cache.bytes;
        for (snapshot, expected) in [(source, physical), (raw, 74.0), (source, physical)] {
            info.show(coordinate, Some(snapshot.clone()), 1, cx);
            assert_eq!(info.sample.value, PixelValue::Data(expected));
            assert_eq!(info.current.as_ref().unwrap().scale, snapshot.scale());
            assert!(info.task.is_none(), "Cached toggles must not start a new read");
            assert_eq!((info.cache.tiles.len(), info.cache.bytes), (retained_tiles, retained_bytes));
            let key = info.current.as_ref().unwrap().key();
            let tile = info.cache.tiles.iter().find(|tile| tile.key == key).unwrap();
            assert_eq!(tile.value(coordinate), PixelValue::Data(74.0));
        }
    }

    #[gpui_kit::test]
    fn explicit_scale_changes_refresh_the_same_raw_source_and_cache_without_rereading(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
        let source = RasterSource::open(&path).unwrap().remove(0);
        let coordinate = Coordinate::latlon(-0.15625, 0.15625);
        let info = cx.new(|_| PixelInfo::new());
        let scale = RasterScale { scale: -0.5, offset: 7.0 };
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(coordinate, Some(source.clone()), 1, cx);
                assert!(info.task.is_some());
                info.show_with_scale(coordinate, Some(source.clone()), 1, scale, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| info.read(cx).sample.value), PixelValue::Data(-30.0));
        std::fs::remove_file(&path).unwrap();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                let retained = (info.cache.tiles.len(), info.cache.bytes);
                let key = info.current.as_ref().unwrap().key();
                for update in 0..64 {
                    let scale = RasterScale {
                        scale: f64::from(update) * 0.5,
                        offset: -11.0,
                    };
                    info.show_with_scale(coordinate, Some(source.clone()), 1, scale, cx);
                    assert_eq!(info.sample.value, PixelValue::Data(74.0 * scale.scale + scale.offset));
                    assert_eq!(info.current.as_ref().unwrap().key(), key);
                    assert!(Arc::ptr_eq(&info.current.as_ref().unwrap().source, &source));
                    assert!(info.task.is_none());
                    assert_eq!((info.cache.tiles.len(), info.cache.bytes), retained);
                    assert_eq!(
                        info.cache.tiles.iter().find(|tile| tile.key == key).unwrap().value(coordinate),
                        PixelValue::Data(74.0)
                    );
                }
                info.show(coordinate, Some(source.clone()), 1, cx);
                assert_eq!(info.sample.value, PixelValue::Data(74.0), "Standalone show must restore the source's own scale");
            });
        });
    }

    #[gpui_kit::test]
    fn cached_cursor_values_update_without_waiting_for_the_executor(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 1).unwrap();
        let source = RasterSource::open(&path).unwrap().remove(0);
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| info.update(cx, |info, cx| info.show(Coordinate::latlon(-0.15625, 0.15625), Some(source.clone()), 1, cx)));
        cx.run_until_parked();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                for longitude in [0.46875, 0.78125, 0.15625] {
                    info.show(Coordinate::latlon(-0.15625, longitude), Some(source.clone()), 1, cx);
                    assert!(
                        matches!(info.sample.value, PixelValue::Data(_)),
                        "Cached moves must publish the value synchronously, not flash Loading"
                    );
                }
                assert_eq!(info.sample.value, PixelValue::Data(74.0));
                // The first sample prefetched the tile across each boundary at 0°.
                for (coordinate, expected) in [
                    (Coordinate::latlon(-0.15625, -0.15625), 73.0),
                    (Coordinate::latlon(0.15625, -0.15625), 72.0),
                    (Coordinate::latlon(0.15625, 0.15625), 73.0),
                ] {
                    info.show(coordinate, Some(source.clone()), 1, cx);
                    assert_eq!(
                        info.sample.value,
                        PixelValue::Data(expected),
                        "Prefetched tile boundaries must not wait for I/O"
                    );
                }
            })
        });
    }

    #[gpui_kit::test]
    fn cached_values_remain_available_during_another_load_and_late_results_stay_hidden(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 2).unwrap();
        let sources = RasterSource::open(&path).unwrap();
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(Coordinate::latlon(-0.15625, 0.15625), Some(sources[0].clone()), 1, cx);
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(Coordinate::latlon(-0.15625, 0.15625), Some(sources[1].clone()), 1, cx);
                assert!(info.task.is_some());
                info.show(Coordinate::latlon(-0.15625, 0.46875), Some(sources[0].clone()), 1, cx);
                assert_eq!(
                    info.sample.value,
                    PixelValue::Data(75.0),
                    "An in-flight read must not take cached tiles away from the cursor"
                );
                info.clear(cx);
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(info.read(cx).position.is_none());
            assert!(info.read(cx).current.is_none() && info.read(cx).task.is_none());
            assert!(info.read(cx).text().is_none());
        });
    }

    #[test]
    fn the_tile_cache_bounds_the_number_of_retained_tiles() {
        let mut cache = PixelValueCache::default();
        for x in 0..=MAX_CACHED_TILES {
            let tile = Tile { x: x as i32, y: 0, z: 5 };
            cache.insert(CachedTile {
                other: None,
                key: TileKey {
                    layer: LayerId::new(1),
                    tile,
                    dpi: 1,
                },
                reference: GeoReference::from_tile(&tile, 256, 1),
                data: Ok(None),
            });
        }
        assert_eq!(cache.tiles.len(), MAX_CACHED_TILES);
        assert_eq!(cache.tiles.front().unwrap().key.tile.x, 1);
        assert_eq!(cache.bytes, 0);
    }

    #[gpui_kit::test]
    fn rapid_moves_and_layer_changes_only_publish_the_latest_sample(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("raster.tif");
        crate::raster_source::test_support::write_raster(&path, 4326, 2).unwrap();
        let sources = RasterSource::open(&path).unwrap();
        let info = cx.new(|_| PixelInfo::new());
        cx.update(|cx| {
            info.update(cx, |info, cx| {
                info.show(Coordinate::latlon(1.0, 1.0), Some(sources[0].clone()), 1, cx);
                info.show(Coordinate::latlon(2.0, 2.0), Some(sources[0].clone()), 1, cx);
                info.show(Coordinate::latlon(-0.15625, 0.15625), Some(sources[1].clone()), 2, cx);
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(info.read(cx).sample.value, PixelValue::Data(84.0));
            assert_eq!(info.read(cx).position.unwrap().0, Coordinate::latlon(-0.15625, 0.15625));
            assert!(info.read(cx).task.is_none());
        });
    }
}
