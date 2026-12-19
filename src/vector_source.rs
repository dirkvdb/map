use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use inf::colormap::{ColorMapDirection, ColorMapPreset, ProcessedColorMap};
use serde_json::{Value, json};
use terrio::Layer;
use terrio::crs::{SpatialRef, Transformer};
use terrio::formats::{self, VectorDriver};
use terrio::tiles::{ArchiveKind, TileArchive};

mod csv;

static NEXT_SOURCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_STYLE_ID: AtomicU64 = AtomicU64::new(1);
const SOURCE_ID: &str = "local-vector";
const PALETTE_STOPS: usize = 256;

/// Synchronous progress while loading a vector dataset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VectorLoadProgress {
    /// Terrio conversion fraction, aggregated equally across dataset layers.
    Converting(f64),
    /// The current layer has finished translation and is being finalized,
    /// validated, and prepared. A later layer can resume `Converting`.
    Preparing,
}

fn report(callback: &mut dyn FnMut(VectorLoadProgress), event: VectorLoadProgress) -> Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event))).map_err(|_| anyhow::anyhow!("Vector progress callback panicked"))
}

/// A top-level numeric attribute and its usable default coloring range.
#[derive(Debug)]
pub struct NumericProperty {
    name: String,
    range: (f64, f64),
}

impl NumericProperty {
    /// The attribute name as stored in feature properties.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Finite increasing bounds; constants are expanded, unknown tiled ranges
    /// use `(0, 1)` without scanning any tiles.
    pub fn range(&self) -> (f64, f64) {
        self.range
    }
}

/// One vector layer, safe to share between the UI and renderer.
///
/// PMTiles/MBTiles retain an archive URL and metadata instead of features: MapLibre loads
/// visible tiles at the requested zoom. Other formats are materialized as WGS84
/// GeoJSON, which can use substantial memory. Unreferenced spatial layers are
/// rejected rather than guessed to be WGS84, except CSV lat/lon columns, which
/// establish WGS84 coordinates when no CRS is declared. Empty layers use `[0; 4]`.
#[derive(Clone)]
pub struct VectorSource {
    id: u64,
    style_id: u64,
    name: String,
    bounds: [f64; 4],
    data: VectorData,
    points_or_lines_only: bool,
    numeric_properties: Arc<[NumericProperty]>,
    property: Option<usize>,
    palette: ColorMapPreset,
    color_map_direction: ColorMapDirection,
    range: Option<(f64, f64)>,
}

impl std::fmt::Debug for VectorSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // ColorMapDirection does not implement Debug in inf.
        let direction = match self.color_map_direction {
            ColorMapDirection::Regular => "Regular",
            ColorMapDirection::Reversed => "Reversed",
        };
        f.debug_struct("VectorSource")
            .field("id", &self.id)
            .field("style_id", &self.style_id)
            .field("name", &self.name)
            .field("bounds", &self.bounds)
            .field("data", &self.data)
            .field("points_or_lines_only", &self.points_or_lines_only)
            .field("numeric_properties", &self.numeric_properties)
            .field("property", &self.property)
            .field("palette", &self.palette)
            .field("color_map_direction", &direction)
            .field("range", &self.range)
            .finish()
    }
}

#[derive(Debug, Clone)]
enum VectorData {
    GeoJson(Arc<String>),
    Tiled { url: String },
}

impl VectorSource {
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Option<Vec<Arc<Self>>>> {
        Self::open_with_load_progress(path, &mut |_| {})
    }

    #[cfg(test)]
    pub fn open_with_progress(path: &Path, progress: &mut dyn FnMut(f64)) -> Result<Option<Vec<Arc<Self>>>> {
        Self::open_with_load_progress(path, &mut |event| {
            if let VectorLoadProgress::Converting(fraction) = event {
                progress(fraction);
            }
        })
    }

    /// After Terrio opens and reads the input, reports conversion equally across
    /// layers and preparation before each layer's GeoJSON and metadata are finalized.
    /// Tiled archives emit no events. Returns `None` for non-vector inputs.
    pub fn open_with_load_progress(path: &Path, progress: &mut dyn FnMut(VectorLoadProgress)) -> Result<Option<Vec<Arc<Self>>>> {
        let started = Instant::now();
        let filename = path.to_str().context("Vector path is not UTF-8")?;
        // Terrio's URL-oriented archive test treats a literal `#` as a fragment.
        let archive_name = matches!(VectorDriver::for_extension(filename), Some(VectorDriver::MBTiles | VectorDriver::PMTiles));
        if archive_name || formats::identify(filename).by_content.as_deref() == Some("PMTILES") {
            let archive = TileArchive::open(filename)?;
            if !archive.is_vector() {
                return Ok(None);
            }
            return Self::tiled_sources(&archive, path).map(Some);
        }
        let layers = read_layers(path, filename)?;
        if layers.is_empty() {
            return Ok(None);
        }
        Self::materialize(layers, progress, path, started).map(Some)
    }

    fn materialize(layers: Vec<InputLayer<'_>>, progress: &mut dyn FnMut(VectorLoadProgress), path: &Path, started: Instant) -> Result<Vec<Arc<Self>>> {
        let count = layers.len() as f64;
        let mut sources = Vec::with_capacity(layers.len());
        for (index, mut input) in layers.into_iter().enumerate() {
            let convert = |fraction| VectorLoadProgress::Converting((index as f64 + fraction) / count);
            report(progress, convert(0.0))?;
            if let InputFormat::Csv(path) = input.format {
                csv::prepare(&mut input.layer, path)?;
            }
            input.convert(&mut |fraction| report(progress, convert(fraction)))?;
            report(progress, VectorLoadProgress::Preparing)?;
            let source = input.finish()?;
            log::info!(target: "map::vector_load", "path={path:?} source={} layer={:?} stage=layer-prepared since_open={:?}", source.id(), source.name(), started.elapsed());
            sources.push(Arc::new(source));
        }
        Ok(sources)
    }

    fn tiled_sources(archive: &TileArchive, path: &Path) -> Result<Vec<Arc<Self>>> {
        let absolute = path.canonicalize().with_context(|| format!("Could not resolve {}", path.display()))?;
        let file_url = url::Url::from_file_path(&absolute).map_err(|_| anyhow::anyhow!("Could not create a file URL for {}", absolute.display()))?;
        let url = if archive.kind() == ArchiveKind::PMTiles {
            format!("pmtiles://{file_url}")
        } else {
            // The MBTiles protocol takes an encoded absolute path, not a file URL.
            format!("mbtiles://{}", file_url.path())
        };
        let bounds = archive.bounds().unwrap_or_else(world_bounds);
        let (layers, doc) = archive_metadata(archive)?;
        let layers = layers.as_array().context("Missing vector layer metadata")?;
        layers
            .iter()
            .map(|layer| {
                let name = layer["id"].as_str().context("Missing tile layer id")?;
                let geometry = layer["geometry_type"]
                    .as_str()
                    .or_else(|| doc["tilestats"]["layers"].as_array()?.iter().find(|item| item["layer"] == name)?["geometry"].as_str());
                Ok(Arc::new(Self::new(
                    name.to_owned(),
                    bounds,
                    VectorData::Tiled { url: url.clone() },
                    schema_numeric_properties(&layer["fields"]),
                    schema_points_or_lines_only(geometry),
                )))
            })
            .collect()
    }

    fn new(name: String, bounds: [f64; 4], data: VectorData, numeric_properties: Vec<NumericProperty>, points_or_lines_only: bool) -> Self {
        let range = numeric_properties.first().map(NumericProperty::range);
        Self {
            id: NEXT_SOURCE_ID.fetch_add(1, Ordering::Relaxed),
            style_id: NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed),
            name,
            bounds,
            data,
            points_or_lines_only,
            property: range.map(|_| 0),
            numeric_properties: numeric_properties.into(),
            palette: ColorMapPreset::Turbo,
            color_map_direction: ColorMapDirection::Regular,
            range,
        }
    }

    /// Retained point/line-only classification, computed once during loading.
    /// Materialized layers must be nonempty with valid, nonempty Point, MultiPoint,
    /// LineString or MultiLineString geometries. Tiled layers trust only declared
    /// Terrio geometry metadata; unknown or mixed types are false, without scanning
    /// features or tiles.
    pub fn points_or_lines_only(&self) -> bool {
        self.points_or_lines_only
    }

    /// Numeric metadata prepared during loading, never by scanning on the UI thread.
    pub fn numeric_properties(&self) -> &[NumericProperty] {
        &self.numeric_properties
    }

    /// The selected numeric attribute, or `None` for uniform theme coloring.
    pub fn property(&self) -> Option<&str> {
        self.property.map(|ix| self.numeric_properties[ix].name())
    }

    /// The active palette; defaults to Terrain.
    pub fn palette(&self) -> ColorMapPreset {
        self.palette
    }

    /// The palette's sampling direction; defaults to regular.
    pub fn color_map_direction(&self) -> ColorMapDirection {
        self.color_map_direction
    }

    /// The editable coloring range for the selected attribute.
    pub fn range(&self) -> Option<(f64, f64)> {
        self.range
    }

    /// The selected attribute's default range, independent of edits to `range()`.
    /// Constants are expanded and tiled sources use the unknown-range `(0, 1)`.
    pub fn data_range(&self) -> Option<(f64, f64)> {
        self.property.map(|ix| self.numeric_properties[ix].range())
    }

    /// A process-local style revision. No-op styling retains it, while changed
    /// styling gets a fresh identity without changing the layer's `id()`.
    pub fn style_id(&self) -> u64 {
        self.style_id
    }

    /// Selects a numeric attribute, retaining the palette and resetting its range.
    /// Returns an error for unknown or non-numeric attributes; shares loaded data.
    pub fn with_property(&self, property: &str) -> Result<Arc<Self>> {
        let ix = self
            .numeric_properties
            .iter()
            .position(|candidate| candidate.name() == property)
            .with_context(|| format!("Layer {:?} has no numeric property {property:?}", self.name))?;
        let mut source = self.clone();
        source.property = Some(ix);
        source.range = Some(self.numeric_properties[ix].range());
        if source.property != self.property || source.range != self.range {
            source.style_id = NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Arc::new(source))
    }

    /// Recolors the selected numeric attribute without reloading or copying data.
    /// Requires a selection and finite, strictly increasing bounds.
    pub fn restyled(&self, palette: ColorMapPreset, range: (f64, f64)) -> Result<Arc<Self>> {
        ensure!(self.property.is_some(), "Layer {:?} has no numeric property to color", self.name);
        ensure!(
            range.0.is_finite() && range.1.is_finite() && range.0 < range.1,
            "Color range must be finite with minimum < maximum"
        );
        let mut source = self.clone();
        source.palette = palette;
        source.range = Some(range);
        if source.palette != self.palette || source.range != self.range {
            source.style_id = NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Arc::new(source))
    }

    /// Reverses palette sampling while sharing loaded data and numeric metadata.
    /// A no-op retains the style revision, including for uniformly colored layers.
    pub fn with_color_map_direction(&self, direction: ColorMapDirection) -> Result<Arc<Self>> {
        let mut source = self.clone();
        source.color_map_direction = direction;
        if source.color_map_direction != self.color_map_direction {
            source.style_id = NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed);
        }
        Ok(Arc::new(source))
    }

    /// A process-local identity, independent of styling and raster-source identities.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The original archive metadata or Terrio layer name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// WGS84 `[west, south, east, north]`, as expected by `MapCamera::fit_bounds`.
    /// Bounds and reprojection come from Terrio. When no fast extent
    /// is available, use world bounds rather than scanning a tiled archive.
    pub fn bounds(&self) -> [f64; 4] {
        self.bounds
    }

    /// Borrows the WGS84 GeoJSON for the renderer without cloning the data.
    pub fn geojson(&self) -> Option<&str> {
        match &self.data {
            VectorData::GeoJson(data) => Some(data.as_str()),
            VectorData::Tiled { .. } => None,
        }
    }

    /// PMTiles/MBTiles URL for streaming tiles; materialized layers return `None`.
    pub fn tile_url(&self) -> Option<&str> {
        match &self.data {
            VectorData::Tiled { url } => Some(url),
            VectorData::GeoJson(_) => None,
        }
    }

    #[cfg(test)]
    pub fn source_json(&self) -> Value {
        match &self.data {
            VectorData::Tiled { url } => json!({ "type": "vector", "url": url }),
            VectorData::GeoJson(data) => json!({ "type": "geojson", "data": serde_json::from_str::<Value>(data).unwrap() }),
        }
    }

    /// Fill, line, and circle layers referencing the fixed source `local-vector`.
    ///
    /// Layer IDs include this source's identity; the caller must install the source
    /// under `local-vector` (or rewrite source references to display several at once).
    /// MapLibre's geometry-type filter also matches corresponding multi-geometries.
    /// The caller supplies a CSS fallback color resolved from the application theme.
    /// Missing, null and non-numeric values use that color; numeric values use the
    /// selected palette and clamp to its endpoint colors outside the display range.
    pub fn layers_json(&self, opacity: f32, color: &str) -> Vec<Value> {
        let opacity = if opacity.is_finite() { opacity.clamp(0.0, 1.0) } else { 1.0 };
        let color = self.color_expression(color);
        let mut layers = vec![
            json!({
                "id": format!("local-vector-{}-fill", self.id),
                "type": "fill", "source": SOURCE_ID,
                "filter": ["==", ["geometry-type"], "Polygon"],
                "paint": { "fill-color": color, "fill-opacity": opacity }
            }),
            json!({
                "id": format!("local-vector-{}-line", self.id),
                "type": "line", "source": SOURCE_ID,
                "filter": ["match", ["geometry-type"], ["LineString", "Polygon"], true, false],
                "paint": { "line-color": color, "line-width": 1.5, "line-opacity": opacity }
            }),
            json!({
                "id": format!("local-vector-{}-circle", self.id),
                "type": "circle", "source": SOURCE_ID,
                "filter": ["==", ["geometry-type"], "Point"],
                "paint": { "circle-color": color, "circle-radius": 4, "circle-opacity": opacity }
            }),
        ];
        if matches!(self.data, VectorData::Tiled { .. }) {
            for layer in &mut layers {
                layer["source-layer"] = json!(self.name);
            }
        }
        layers
    }

    fn color_expression(&self, fallback: &str) -> Value {
        let Some((property, (min, max))) = self.property().zip(self.range) else {
            return json!(fallback);
        };
        // Clamp before subtracting to avoid overflow for out-of-range values.
        // Wide ranges also need scaled subtraction to keep the span finite.
        let value = json!(["max", min, ["min", max, ["number", ["get", property]]]]);
        let normalized = if (max - min).is_finite() {
            json!(["/", ["-", value, min], max - min])
        } else {
            json!(["/", ["-", ["/", value, 2.0], min / 2.0], max / 2.0 - min / 2.0])
        };
        let palette = ProcessedColorMap::<PALETTE_STOPS>::create_for_preset(self.palette, self.color_map_direction);
        let mut interpolation = vec![json!("interpolate"), json!(["linear"]), normalized];
        for ix in 0..PALETTE_STOPS {
            let t = ix as f64 / (PALETTE_STOPS - 1) as f64;
            let color = palette.get_color_by_value(ix as u8);
            interpolation.push(json!(t));
            interpolation.push(json!(format!("rgb({},{},{})", color.r, color.g, color.b)));
        }
        // `number` is an assertion, not a conversion: the lazy case branch keeps
        // strings (even numeric-looking strings), booleans and null out of it.
        json!(["case", ["==", ["typeof", ["get", property]], "number"], interpolation, fallback])
    }
}

fn geojson_points_or_lines_only(features: &[Value]) -> bool {
    !features.is_empty()
        && features.iter().all(|feature| {
            let geometry = &feature["geometry"];
            let coordinates = &geometry["coordinates"];
            match geometry["type"].as_str() {
                Some("Point") => valid_position(coordinates),
                Some("MultiPoint") => nonempty_all(coordinates, valid_position),
                Some("LineString") => valid_line(coordinates),
                Some("MultiLineString") => nonempty_all(coordinates, valid_line),
                _ => false,
            }
        })
}

fn valid_position(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|coordinates| coordinates.len() >= 2 && coordinates.iter().all(|coordinate| coordinate.as_f64().is_some_and(f64::is_finite)))
}

fn valid_line(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|positions| positions.len() >= 2 && positions.iter().all(valid_position))
}

fn nonempty_all(value: &Value, valid: fn(&Value) -> bool) -> bool {
    value.as_array().is_some_and(|items| !items.is_empty() && items.iter().all(valid))
}

fn archive_metadata(archive: &TileArchive) -> Result<(Value, Value)> {
    let metadata: BTreeMap<_, _> = archive.metadata().into_iter().collect();
    let mut doc: Value = match metadata.get("json") {
        Some(text) => serde_json::from_str(text)?,
        None => json!({}),
    };
    let layers: Value = match metadata.get("vector_layers") {
        Some(text) => serde_json::from_str(text)?,
        None => doc.get_mut("vector_layers").map(Value::take).unwrap_or_default(),
    };
    if let Some(stats) = metadata.get("tilestats") {
        doc["tilestats"] = serde_json::from_str(stats)?;
    }
    Ok((layers, doc))
}

fn schema_points_or_lines_only(geometry: Option<&str>) -> bool {
    let Some(name) = geometry else { return false };
    let base = name.trim_end_matches(['Z', 'M']).trim_end_matches("25D").trim_end();
    matches!(base, "Point" | "MultiPoint" | "LineString" | "MultiLineString")
}

fn geojson_numeric_properties(features: &[Value]) -> Vec<NumericProperty> {
    // A mixed attribute qualifies if at least one value is finite and numeric.
    // Ignore other values, which retain the theme fallback at render time.
    let mut ranges: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    for feature in features {
        let Some(properties) = feature["properties"].as_object() else {
            continue;
        };
        for (name, value) in properties {
            let Some(value) = value.as_f64().filter(|value| value.is_finite()) else {
                continue;
            };
            ranges
                .entry(name)
                .and_modify(|(min, max)| {
                    *min = min.min(value);
                    *max = max.max(value);
                })
                .or_insert((value, value));
        }
    }
    ranges
        .into_iter()
        .map(|(name, (min, max))| {
            let range = if min < max {
                (min, max)
            } else {
                let padding = (min.abs() * 0.01).max(1.0);
                ((min - padding).max(-f64::MAX), (max + padding).min(f64::MAX))
            };
            NumericProperty { name: name.to_owned(), range }
        })
        .collect()
}

fn schema_numeric_properties(fields: &Value) -> Vec<NumericProperty> {
    fields
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, ty)| matches!(ty.as_str(), Some("Number" | "Integer" | "Integer64" | "Real" | "Float" | "Double")))
        .map(|(name, _)| NumericProperty {
            name: name.clone(),
            range: (0.0, 1.0),
        })
        .collect()
}

fn world_bounds() -> [f64; 4] {
    let bounds = geo::LatLonBounds::world();
    [bounds.west(), bounds.south(), bounds.east(), bounds.north()]
}

#[derive(Clone, Copy)]
enum InputFormat<'a> {
    Csv(&'a Path),
    GeoJson(&'a Path),
    Other,
}

struct InputLayer<'a> {
    layer: Layer,
    format: InputFormat<'a>,
}

fn shapefiles(path: &Path) -> Result<Vec<InputLayer<'_>>> {
    let mut paths = std::fs::read_dir(path)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("shp")) && p.is_file());
    paths.sort();
    let mut layers = Vec::new();
    for file in paths {
        let dataset = terrio::open_vector(file.to_str().context("Invalid shapefile path")?, &Default::default())?;
        layers.extend(dataset.layers.into_iter().map(InputLayer::new));
    }
    Ok(layers)
}

fn read_layers<'a>(path: &'a Path, filename: &str) -> Result<Vec<InputLayer<'a>>> {
    if path.is_dir() {
        let layers = shapefiles(path)?;
        if !layers.is_empty() {
            return Ok(layers);
        }
    }
    let options = terrio::VectorOpenOptions {
        csv: csv::open_options(),
        ..Default::default()
    };
    let dataset = match terrio::open_vector(filename, &options) {
        Ok(dataset) => dataset,
        Err(error) if VectorDriver::for_extension(filename) == Some(VectorDriver::CSV) => return Err(error.into()),
        Err(error @ terrio::Error::Crs(_)) => return Err(error.into()),
        Err(_) => return Ok(Vec::new()),
    };
    Ok(dataset_layers(dataset, path))
}

fn dataset_layers(dataset: terrio::VectorDataset, path: &Path) -> Vec<InputLayer<'_>> {
    let format = match dataset.driver {
        VectorDriver::CSV => InputFormat::Csv(path),
        VectorDriver::GeoJSON if dataset.layers.len() == 1 && path.is_file() => InputFormat::GeoJson(path),
        _ => InputFormat::Other,
    };
    dataset.layers.into_iter().map(|layer| InputLayer { layer, format }).collect()
}

fn original_features(path: &Path) -> Result<Option<Vec<Value>>> {
    let bytes = std::fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    // Terrio can also return a GeoJSON layer from a ZIP or container. The outer
    // file in that case is not the document whose properties we want to retain.
    if bytes.iter().copied().find(|byte| !byte.is_ascii_whitespace()) != Some(b'{') {
        return Ok(None);
    }
    let mut doc: Value = serde_json::from_slice(bytes)?;
    Ok(match doc["type"].as_str() {
        Some("FeatureCollection") => doc["features"].as_array_mut().map(std::mem::take),
        Some("Feature") => Some(vec![doc]),
        _ => None,
    })
}

impl InputLayer<'_> {
    fn new(layer: Layer) -> Self {
        Self {
            layer,
            format: InputFormat::Other,
        }
    }

    fn transformer(&self, src: &SpatialRef, dst: &SpatialRef) -> Result<Option<Transformer>> {
        let spatial = self.layer.geom_type.is_some() || self.layer.features.iter().any(|f| f.geometry.is_some());
        ensure!(!spatial || !src.is_unknown(), "Layer {:?} has no coordinate reference system", self.layer.name);
        Ok((spatial && !src.same_as(dst)).then(|| Transformer::new(src, dst)).transpose()?)
    }

    fn convert(&mut self, progress: &mut dyn FnMut(f64) -> Result<()>) -> Result<()> {
        let src = SpatialRef::from_layer(&self.layer);
        let dst = SpatialRef::from_epsg(4326)?;
        let transform = self.transformer(&src, &dst)?;
        let geocentric = src.is_geocentric();
        let count = self.layer.features.len();
        for (i, feature) in self.layer.features.iter_mut().enumerate() {
            if let Some(geometry) = &mut feature.geometry {
                project(geometry, transform.as_ref(), geocentric)?;
            }
            progress((i + 1) as f64 / count as f64)?;
        }
        if count == 0 {
            progress(1.0)?;
        }
        self.layer.extent = None;
        dst.apply_to_layer(&mut self.layer);
        Ok(())
    }

    fn finish(self) -> Result<VectorSource> {
        let bounds = match terrio::vector::layer_extent(&self.layer) {
            Some((w, s, e, n)) => [w, s, e, n],
            None if self.layer.is_empty() => [0.0; 4],
            None => world_bounds(),
        };
        let mut text = terrio::vector::to_geojson_string(&self.layer);
        let mut data: Value = serde_json::from_str(&text)?;
        let features = data["features"].as_array_mut().context("Expected GeoJSON features")?;
        let changed = self.prepare_features(features)?;
        let numeric = geojson_numeric_properties(features);
        let points_or_lines = geojson_points_or_lines_only(features);
        if changed {
            text = serde_json::to_string(&data)?;
        }
        Ok(VectorSource::new(
            self.layer.name,
            bounds,
            VectorData::GeoJson(Arc::new(text)),
            numeric,
            points_or_lines,
        ))
    }

    fn prepare_features(&self, features: &mut [Value]) -> Result<bool> {
        ensure!(features.len() == self.layer.len(), "Lost features in {}", self.layer.name);
        match self.format {
            InputFormat::Csv(_) => csv::validate(features)?,
            // Terrio normalizes fields to a common schema. Restore the original
            // properties and IDs with their per-feature types and absent keys.
            InputFormat::GeoJson(path) => {
                if let Some(original) = original_features(path)? {
                    restore_features(features, original)?;
                    return Ok(true);
                }
            }
            InputFormat::Other => (),
        }
        Ok(false)
    }
}

fn restore_features(features: &mut [Value], original: Vec<Value>) -> Result<()> {
    ensure!(original.len() == features.len(), "GeoJSON feature count changed");
    for (feature, mut raw) in features.iter_mut().zip(original) {
        feature["properties"] = raw["properties"].take();
        if raw.get("id").is_some() {
            feature["id"] = raw["id"].take();
        }
    }
    Ok(())
}

fn project(geometry: &mut terrio::Geometry, transform: Option<&Transformer>, geocentric: bool) -> Result<()> {
    terrio::vector::map_coords(geometry, &mut |coord| {
        match transform {
            Some(t) if geocentric => {
                let (x, y, z) = t.transform_3d(coord.x, coord.y, coord.z.unwrap_or(0.0))?;
                (coord.x, coord.y, coord.z) = (x, y, Some(z));
            }
            Some(t) => (coord.x, coord.y) = t.transform(coord.x, coord.y)?,
            None => (),
        }
        if !coord.x.is_finite() || !coord.y.is_finite() || coord.z.is_some_and(|z| !z.is_finite()) {
            return Err(terrio::Error::InvalidData("Invalid coordinates".into()));
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
fn write_layers(path: &Path, layers: &[Layer]) -> Result<()> {
    terrio::write_vector(layers, path.to_str().context("Expected UTF-8 test path")?, &Default::default())?;
    Ok(())
}

#[cfg(test)]
mod color_tests;
#[cfg(test)]
mod csv_tests;
#[cfg(test)]
mod format_tests;
#[cfg(test)]
mod geometry_tests;
#[cfg(test)]
mod progress_tests;

#[cfg(test)]
fn validate_style_layers(source: &VectorSource, layers: &[Value]) -> Result<()> {
    use mln_rs::{mln_builtins, mln_style::Style};

    let registry = mln_builtins::registry();
    let style = json!({"version": 8, "sources": { (SOURCE_ID): source.source_json() }, "layers": []});
    let mut style = Style::from_json(registry.style(), &style.to_string())?;
    for layer in layers {
        style.add_layer_json(&layer.to_string(), None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_mbtiles(path: &Path) -> Result<()> {
        let connection = sqlite::Connection::new(path, sqlite::AccessMode::Create)?;
        connection.execute("CREATE TABLE metadata (name TEXT, value TEXT)")?;
        connection.execute("CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB)")?;
        let tile = mbtiles_fixture_tile();
        let mut insert = connection.prepare_statement("INSERT INTO tiles VALUES (0,0,0,?1) RETURNING zoom_level")?;
        insert.bind_blob(1, &tile)?;
        ensure!(insert.next().is_some(), "Could not insert fixture tile");
        drop(insert);
        let layers = json!({"vector_layers": [{"id": "points", "fields": {}}, {"id": "polygons", "fields": {}}]}).to_string();
        for (name, value) in [
            ("format", "pbf"),
            ("json", layers.as_str()),
            ("minzoom", "0"),
            ("maxzoom", "0"),
            ("bounds", "-4,49,6,53"),
        ] {
            let statement = connection.prepare_statement("INSERT INTO metadata VALUES (?, ?)")?;
            statement.bind_text(1, name)?;
            statement.bind_text(2, value)?;
            statement.step();
        }
        Ok(())
    }

    fn mbtiles_fixture_tile() -> Vec<u8> {
        let mut tile = Vec::new();
        for name in ["points", "polygons"] {
            let mut layer = vec![0x0a, name.len() as u8];
            layer.extend_from_slice(name.as_bytes());
            layer.extend_from_slice(&[0x28, 0x80, 0x20, 0x78, 0x02]);
            tile.extend_from_slice(&[0x1a, layer.len() as u8]);
            tile.extend(layer);
        }
        tile
    }

    #[test]
    fn mbtiles_uses_archive_urls_and_metadata_without_materializing_features() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("vector # café.mbtiles");
        write_mbtiles(&path)?;
        let sources = VectorSource::open_with_load_progress(&path, &mut |event| panic!("Unexpected archive progress: {event:?}"))?
            .context("Expected Terrio MBTiles driver to expose vector layers")?;
        assert_eq!(sources.iter().map(|source| source.name()).collect::<Vec<_>>(), ["points", "polygons"]);
        assert_ne!(sources[0].id(), sources[1].id());
        assert_eq!(sources[0].source_json(), sources[1].source_json());
        for source in &sources {
            assert_mbtiles_source(source, &path)?;
        }
        Ok(())
    }

    fn assert_mbtiles_source(source: &VectorSource, path: &Path) -> Result<()> {
        assert!(matches!(source.data, VectorData::Tiled { .. }));
        for (actual, expected) in source.bounds().into_iter().zip([-4.0, 49.0, 6.0, 53.0]) {
            assert!((actual - expected).abs() < 1e-8);
        }
        let json = source.source_json();
        assert_eq!(json["type"], "vector");
        assert!(json.get("data").is_none(), "MBTiles must never become GeoJSON");
        let archive_url = json["url"].as_str().unwrap();
        let encoded_path = archive_url.strip_prefix("mbtiles://").unwrap();
        assert!(encoded_path.starts_with('/'));
        assert!(!encoded_path.starts_with("file:"));
        assert_eq!(
            url::Url::parse(&format!("file://{encoded_path}"))?.to_file_path().unwrap(),
            path.canonicalize()?
        );
        assert!(archive_url.contains("%20%23%20caf%C3%A9"));
        for layer in source.layers_json(0.5, "red") {
            assert_eq!(layer["source-layer"], source.name());
        }
        Ok(())
    }

    fn write_empty_pmtiles(path: &Path) -> Result<()> {
        let metadata = serde_json::to_vec(&json!({"vector_layers": [
            {"id": "points", "fields": {}}, {"id": "polygons", "fields": {}}
        ]}))?;
        let mut header = [0_u8; 127];
        header[..8].copy_from_slice(b"PMTiles\x03");
        for (offset, value) in [
            (8, 127_u64),
            (16, 1),
            (24, 128),
            (32, metadata.len() as u64),
            (40, 128 + metadata.len() as u64),
            (56, 128 + metadata.len() as u64),
        ] {
            header[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        header[96..102].copy_from_slice(&[1, 1, 1, 1, 0, 14]);
        for (offset, value) in [(102, -40_000_000_i32), (106, 490_000_000), (110, 60_000_000), (114, 530_000_000)] {
            header[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut bytes = header.to_vec();
        bytes.push(0); // Empty root directory.
        bytes.extend(metadata);
        std::fs::write(path, bytes)?;
        Ok(())
    }

    #[test]
    fn pmtiles_uses_archive_urls_and_metadata_without_materializing_features() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // URL escaping matters for local paths containing URL delimiters or Unicode.
        let path = directory.path().join("vector # café.pmtiles");
        write_empty_pmtiles(&path)?;
        let sources =
            VectorSource::open_with_load_progress(&path, &mut |event| panic!("Unexpected archive progress: {event:?}"))?.context("Expected PMTiles layers")?;
        assert_eq!(sources.iter().map(|source| source.name()).collect::<Vec<_>>(), ["points", "polygons"]);
        for source in sources {
            assert!(matches!(source.data, VectorData::Tiled { .. }));
            for (actual, expected) in source.bounds().into_iter().zip([-4.0, 49.0, 6.0, 53.0]) {
                assert!((actual - expected).abs() < 1e-8);
            }
            let json = source.source_json();
            assert_eq!(json["type"], "vector");
            assert!(json.get("data").is_none());
            let archive_url = json["url"].as_str().unwrap();
            let file_url = url::Url::parse(archive_url.strip_prefix("pmtiles://").unwrap())?;
            assert_eq!(file_url.to_file_path().unwrap(), path.canonicalize()?);
            assert!(archive_url.contains("%20%23%20caf%C3%A9"));
            for layer in source.layers_json(0.5, "red") {
                assert_eq!(layer["source-layer"], source.name());
            }
        }
        Ok(())
    }

    fn open_geojson(data: Value) -> Result<Vec<Arc<VectorSource>>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("features.geojson");
        std::fs::write(&path, serde_json::to_vec(&data)?)?;
        VectorSource::open(&path)?.context("Expected a vector dataset")
    }

    fn color_direction_fixture() -> Result<Arc<VectorSource>> {
        // open_geojson removes the backing directory before returning.
        Ok(open_geojson(json!({"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {"a": 2, "b": -8}, "geometry": {"type": "Point", "coordinates": [4, 51]}},
            {"type": "Feature", "properties": {"a": 6, "b": -2}, "geometry": {"type": "Point", "coordinates": [5, 52]}}
        ]}))?
        .remove(0))
    }

    #[test]
    fn color_map_direction_reverses_vector_palette_samples_and_is_reversible() -> Result<()> {
        let source = color_direction_fixture()?;
        assert!(source.color_map_direction() == ColorMapDirection::Regular);
        for preset in [ColorMapPreset::Turbo, ColorMapPreset::Gray, ColorMapPreset::Blues, ColorMapPreset::Terrain] {
            let regular = source.restyled(preset, (-5.0, 15.0))?;
            let reversed = regular.with_color_map_direction(ColorMapDirection::Reversed)?;
            assert_reversed_vector_layers(&regular, &reversed)?;
            let restored = reversed.with_color_map_direction(ColorMapDirection::Regular)?;
            assert_eq!(restored.layers_json(0.375, "red"), regular.layers_json(0.375, "red"));
            assert!(regular.color_map_direction() == ColorMapDirection::Regular);
        }
        Ok(())
    }

    fn assert_reversed_vector_layers(regular: &VectorSource, reversed: &VectorSource) -> Result<()> {
        let original = regular.color_expression("red");
        let layers = reversed.layers_json(0.375, "red");
        validate_style_layers(reversed, &layers)?;
        for layer in layers {
            let kind = layer["type"].as_str().unwrap();
            let expression = &layer["paint"][format!("{kind}-color")];
            assert_eq!(expression[1], original[1]);
            assert_eq!(expression[3], original[3]);
            assert_eq!(expression[2][2], original[2][2], "Reversal must not change value normalization");
            for ix in 0..PALETTE_STOPS {
                assert_eq!(expression[2][3 + ix * 2], original[2][3 + ix * 2]);
                assert_eq!(expression[2][4 + ix * 2], original[2][4 + (PALETTE_STOPS - 1 - ix) * 2]);
            }
            assert_eq!(layer["paint"][format!("{kind}-opacity")], 0.375);
        }
        Ok(())
    }

    #[test]
    fn color_map_direction_survives_vector_palette_range_and_property_snapshots_without_reads() -> Result<()> {
        let source = color_direction_fixture()?;
        let reversed = source.with_color_map_direction(ColorMapDirection::Reversed)?;
        let restyled = reversed.restyled(ColorMapPreset::Blues, (-10.0, 10.0))?;
        let selected = restyled.with_property("b")?;
        for snapshot in [&reversed, &restyled, &selected] {
            assert!(snapshot.color_map_direction() == ColorMapDirection::Reversed);
            assert_shared_vector_snapshot(&source, snapshot);
            assert_ne!(snapshot.style_id(), source.style_id());
        }
        assert_eq!(reversed.palette(), source.palette());
        assert_eq!(reversed.property(), source.property());
        assert_eq!(reversed.range(), source.range());
        assert_eq!(selected.palette(), ColorMapPreset::Blues);
        assert_eq!(selected.range(), Some((-8.0, -2.0)));
        assert_ne!(selected.style_id(), restyled.style_id());
        assert_ne!(restyled.style_id(), reversed.style_id());
        Ok(())
    }

    fn assert_shared_vector_snapshot(source: &VectorSource, snapshot: &VectorSource) {
        assert_eq!(snapshot.id(), source.id());
        assert_eq!(snapshot.source_json(), source.source_json());
        assert_eq!(snapshot.name(), source.name());
        assert_eq!(snapshot.bounds(), source.bounds());
        assert_eq!(snapshot.points_or_lines_only(), source.points_or_lines_only());
        assert_eq!(snapshot.tile_url(), source.tile_url());
        assert!(Arc::ptr_eq(&snapshot.numeric_properties, &source.numeric_properties));
        assert_eq!(snapshot.geojson().map(str::as_ptr), source.geojson().map(str::as_ptr));
    }

    #[test]
    fn color_map_direction_only_changes_vector_style_revision_on_actual_change() -> Result<()> {
        let source = color_direction_fixture()?;
        assert_eq!(source.with_color_map_direction(ColorMapDirection::Regular)?.style_id(), source.style_id());
        let reversed = source.with_color_map_direction(ColorMapDirection::Reversed)?;
        assert_ne!(reversed.style_id(), source.style_id());
        assert_eq!(reversed.with_color_map_direction(ColorMapDirection::Reversed)?.style_id(), reversed.style_id());
        assert_eq!(
            reversed.restyled(reversed.palette(), reversed.range().unwrap())?.style_id(),
            reversed.style_id()
        );
        assert_eq!(reversed.with_property("a")?.style_id(), reversed.style_id());
        let restored = reversed.with_color_map_direction(ColorMapDirection::Regular)?;
        assert_ne!(restored.style_id(), reversed.style_id());
        assert_ne!(restored.style_id(), source.style_id());
        assert_eq!(restored.id(), source.id());
        Ok(())
    }

    #[test]
    fn color_map_direction_preserves_tiled_vector_cache_identity_without_reload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vector.mbtiles");
        write_mbtiles(&path)?;
        let source = VectorSource::open(&path)?.context("Expected tiled vector layers")?.remove(0);
        std::fs::remove_file(path)?;
        let reversed = source.with_color_map_direction(ColorMapDirection::Reversed)?;
        assert_shared_vector_snapshot(&source, &reversed);
        assert_ne!(reversed.style_id(), source.style_id());
        assert!(reversed.geojson().is_none());
        assert_reversed_vector_layers(&source, &reversed)?;
        assert_eq!(reversed.with_color_map_direction(ColorMapDirection::Reversed)?.style_id(), reversed.style_id());
        Ok(())
    }

    #[test]
    fn translation_returns_owned_geojson_and_releases_memory_on_success_and_failure() -> Result<()> {
        let mut layer = point_layer("points")?;
        let mut input = InputLayer::new(layer.clone());
        input.convert(&mut |_| Ok(()))?;
        let source = input.finish()?;
        assert_eq!(source.bounds(), [4.0, 51.0, 4.0, 51.0]);
        layer.crs = None;
        assert!(InputLayer::new(layer).convert(&mut |_| Ok(())).is_err());
        assert_eq!(source.source_json()["data"]["features"][0]["geometry"]["coordinates"], json!([4.0, 51.0]));
        Ok(())
    }

    #[test]
    fn concurrent_in_memory_datasets_keep_independent_geojson_and_properties() -> Result<()> {
        let threads: Vec<_> = (0..8)
            .map(|index| {
                std::thread::spawn(move || -> Result<Arc<VectorSource>> {
                    let bytes = serde_json::to_vec(&json!({"type": "FeatureCollection", "features": [{
                        "type": "Feature", "geometry": {"type": "Point", "coordinates": [index, 51]},
                        "properties": {"value": index as f64 + 0.125, "name": format!("dataset-{index}")}
                    }]}))?;
                    let layer = terrio::memory::parse_geojson_layer(&bytes, "points")?;
                    let mut input = InputLayer::new(layer);
                    input.convert(&mut |_| Ok(()))?;
                    Ok(Arc::new(input.finish()?))
                })
            })
            .collect();
        for (index, thread) in threads.into_iter().enumerate() {
            let source = thread.join().expect("Vector loading thread panicked")?;
            let data: Value = serde_json::from_str(source.geojson().context("Expected shared GeoJSON text")?)?;
            assert_eq!(
                data["features"][0]["properties"],
                json!({"value": index as f64 + 0.125, "name": format!("dataset-{index}")})
            );
            assert_eq!(source.bounds(), [index as f64, 51.0, index as f64, 51.0]);
            assert!(source.tile_url().is_none());
        }
        Ok(())
    }

    #[test]
    fn open_preserves_geometry_and_properties() -> Result<()> {
        let geometries = [
            json!({"type": "Point", "coordinates": [4.0, 51.0, 7.0]}),
            json!({"type": "LineString", "coordinates": [[2.0, 49.0], [6.0, 53.0]]}),
            json!({"type": "Polygon", "coordinates": [[[3.0, 50.0], [5.0, 50.0], [5.0, 52.0], [3.0, 50.0]]]}),
            json!({"type": "MultiPoint", "coordinates": [[3.0, 50.0], [5.0, 52.0]]}),
            json!({"type": "MultiLineString", "coordinates": [[[3.0, 50.0], [5.0, 52.0]]]}),
            json!({"type": "MultiPolygon", "coordinates": [[[[3.0, 50.0], [5.0, 50.0], [5.0, 52.0], [3.0, 50.0]]]]}),
            json!({"type": "GeometryCollection", "geometries": [{"type": "Point", "coordinates": [4.0, 51.0]}]}),
            Value::Null,
        ];
        let properties = json!({"name": "café", "count": 1234567890123_i64, "value": 1.25, "active": true,
            "missing": null, "tags": ["one", "two"], "nested": {"value": 2}});
        let features: Vec<Value> = geometries
            .iter()
            .enumerate()
            .map(|(id, geometry)| json!({"type": "Feature", "id": id, "geometry": geometry, "properties": properties}))
            .collect();
        let sources = open_geojson(json!({"type": "FeatureCollection", "features": features}))?;
        let exported = sources[0].source_json();
        assert_eq!(exported["type"], "geojson");
        for (actual, expected) in exported["data"]["features"].as_array().unwrap().iter().zip(&features) {
            assert_eq!(actual["geometry"], expected["geometry"]);
            assert_eq!(actual["properties"], expected["properties"]);
            assert_eq!(actual["id"], expected["id"]);
        }
        assert_eq!(exported["data"]["features"].as_array().unwrap().len(), features.len());
        assert_eq!(sources[0].bounds(), [2.0, 49.0, 6.0, 53.0]);
        assert_eq!(sources[0].name(), "features");
        Ok(())
    }

    #[test]
    fn open_reprojects_mercator_to_longitude_latitude() -> Result<()> {
        let sources = open_geojson(json!({
            "type": "FeatureCollection", "crs": {"type": "name", "properties": {"name": geo::crs::epsg::WGS84_WEB_MERCATOR.to_string()}},
            "features": [{"type": "Feature", "properties": {"value": 42},
                "geometry": {"type": "Point", "coordinates": [445277.96317309426, 6621293.722740169]}}]
        }))?;
        let [west, south, east, north] = sources[0].bounds();
        assert!((west - 4.0).abs() < 1e-9 && (south - 51.0).abs() < 1e-9);
        assert_eq!([west, south], [east, north]);
        assert_eq!(sources[0].source_json()["data"]["features"][0]["properties"]["value"], 42);
        Ok(())
    }

    #[test]
    fn open_rejects_raster_and_unknown_input() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("raster.tif");
        crate::raster_source::test_support::write_byte_raster(&path)?;
        assert!(VectorSource::open(&path)?.is_none());
        let unknown = directory.path().join("unknown.dat");
        std::fs::write(&unknown, "not a dataset")?;
        assert!(VectorSource::open(&unknown)?.is_none());
        Ok(())
    }

    #[test]
    fn empty_layer_has_finite_bounds_and_style_ids_are_unique() -> Result<()> {
        let data = json!({"type": "FeatureCollection", "features": []});
        let first = open_geojson(data.clone())?;
        let second = open_geojson(data)?;
        assert_eq!(first[0].bounds(), [0.0; 4]);
        assert_ne!(first[0].id(), second[0].id());
        let layers = first[0].layers_json(0.4, "#3b82f6");
        let other_layers = second[0].layers_json(0.4, "#3b82f6");
        assert_eq!(
            layers.iter().map(|layer| layer["type"].as_str().unwrap()).collect::<Vec<_>>(),
            ["fill", "line", "circle"]
        );
        for (layer, other) in layers.iter().zip(other_layers) {
            assert_eq!(layer["source"], SOURCE_ID);
            assert_ne!(layer["id"], other["id"]);
            assert!(layer["filter"].is_array());
            let key = format!("{}-opacity", layer["type"].as_str().unwrap());
            assert!((layer["paint"][key].as_f64().unwrap() - 0.4).abs() < 1e-6);
        }
        Ok(())
    }

    fn point_layer(name: &str) -> Result<Layer> {
        let mut layer = Layer::new(name).with_epsg(4326).with_geom_type(terrio::GeometryType::Point);
        layer.add_feature(Some(terrio::Geometry::point(4.0, 51.0)), &[])?;
        Ok(layer)
    }

    #[test]
    fn open_loads_every_layer_with_distinct_identities() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("layers.gpkg");
        write_layers(&path, &[point_layer("first")?, point_layer("second")?])?;
        let sources = VectorSource::open(&path)?.context("Expected vector layers")?;
        assert_eq!(sources.iter().map(|source| source.name()).collect::<Vec<_>>(), ["first", "second"]);
        assert_ne!(sources[0].id(), sources[1].id());
        for source in sources {
            assert_eq!(source.bounds(), [4.0, 51.0, 4.0, 51.0]);
        }
        Ok(())
    }

    #[test]
    fn open_errors_for_spatial_layer_without_crs() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("unreferenced.shp");
        write_layers(&path, &[point_layer("unreferenced")?])?;
        std::fs::remove_file(path.with_extension("prj"))?;
        let error = VectorSource::open(&path).unwrap_err();
        assert!(error.to_string().contains("no coordinate reference system"), "{error:#}");
        Ok(())
    }
}
