mod netcdf;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, ensure};
use geo::{AnyDenseArray, Array, RasterScale, Tile};
use inf::Legend;
use inf::colormap::{ColorMap, ColorMapDirection, ColorMapPreset, ProcessedColorMap};
use raster_tile::RasterTileIO;
use serde_json::{Value, json};
use terrio::{
    BandMetadata, LazyRaster,
    crs::SpatialRef,
    formats::RasterDriver,
    ops::{
        data_type_name,
        vrt::{VrtCopyBand, VrtCopySpec},
    },
};
use tiler::tileproviderfactory::TileProviderOptions;
use tiler::{DynamicTileProvider, LayerMetadata, LayerSourceType, TileFormat, TileProvider, TileRequest, WarpingTileProvider};

const TILE_SIZE: u32 = 256;
pub(crate) const EXTRUSION_HEIGHT_FACTOR: f32 = 10.0;
pub(crate) const MAX_EXTRUSION_HEIGHT: f32 = 20.0;
pub(crate) const DEFAULT_EXTRUSION_HEIGHT: f32 = MAX_EXTRUSION_HEIGHT / 2.0;
const MAX_RANGE_SAMPLE_BANDS: usize = 8;
static NEXT_STYLE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) struct MissingProjection;

impl std::fmt::Display for MissingProjection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The raster has no coordinate reference system")
    }
}

impl std::error::Error for MissingProjection {}

/// An immutable display-style snapshot. Numeric tile caches use metadata.id,
/// not this snapshot's ID, so styling never invalidates the data.
pub struct RasterSource {
    id: u64,
    pub(crate) diff: Option<Arc<RasterSource>>,
    metadata: Arc<LayerMetadata>,
    source_files: Option<Arc<tempfile::TempDir>>,
    unscaling_enabled: bool,
    clamp_colors: bool,
    extruded: bool,
    extrusion_height: f32,
    extrusion_averaged: bool,
    legend: Legend,
    palette: ColorMapPreset,
    color_map_direction: ColorMapDirection,
    range: (f32, f32),
    errors: async_channel::Sender<String>,
    error_receiver: async_channel::Receiver<String>,
}

/// Shared normalization for source snapshots and playback overrides.
pub(crate) fn normalized_extrusion_height(height: f32) -> f32 {
    if height.is_finite() {
        height.clamp(0.0, MAX_EXTRUSION_HEIGHT)
    } else {
        DEFAULT_EXTRUSION_HEIGHT
    }
}

impl RasterSource {
    pub fn open(path: &Path) -> Result<Vec<Arc<Self>>> {
        Self::open_with_epsg(path, None)
    }

    pub(crate) fn open_diff(first: &Path, second: &Path) -> Result<Vec<Arc<Self>>> {
        let first = Self::open(first)?;
        let second = Self::open(second)?;
        ensure!(first.iter().chain(&second).all(|band| band.is_numeric()), "Raster diff requires numeric bands.");
        ensure!(
            first.len() == second.len() || first.len() == 1 || second.len() == 1,
            "The rasters have {} and {} bands. Choose matching band counts or a single-band reference.",
            first.len(),
            second.len()
        );
        first
            .iter()
            .cycle()
            .zip(second.iter().cycle())
            .take(first.len().max(second.len()))
            .map(|(left, right)| Self::diff_band(left, right, first.len() == 1 && second.len() > 1))
            .collect()
    }

    fn diff_band(first: &Self, second: &Arc<Self>, fixed_first: bool) -> Result<Arc<Self>> {
        let mut metadata = first.metadata.clone();
        if fixed_first {
            // Selection and cursor caches need a unique key per pair, but tile reads still use band 1.
            let metadata = Arc::make_mut(&mut metadata);
            metadata.id = second.metadata.id;
            metadata.description.clone_from(&second.metadata.description);
        }
        let range = difference_range(first.range(), second.range());
        Self::styled(
            (metadata, Some(second.clone())),
            first.source_files.clone(),
            ColorMapPreset::RdBu,
            ColorMapDirection::Regular,
            range,
            first.unscaling_enabled,
            (true, false, DEFAULT_EXTRUSION_HEIGHT, false),
        )
    }

    /// Supplies a source CRS only where the raster has none, without modifying the file.
    pub(crate) fn open_with_epsg(path: &Path, epsg: Option<u32>) -> Result<Vec<Arc<Self>>> {
        let started = std::time::Instant::now();
        let options = TileProviderOptions {
            calculate_stats: false,
            zoom_level_strategy: geo::ZoomLevelStrategy::PreferHigher,
        };
        let RasterMetadata {
            layers: mut metadata,
            source_files,
        } = raster_metadata(path, &options, epsg)?;
        ensure!(!metadata.is_empty(), "No raster bands found in {}", path.display());
        log::info!(target: "map::raster_load", "path={path:?} stage=provider-metadata bands={} elapsed={:?}", metadata.len(), started.elapsed());
        refresh_dataset_metadata(&mut metadata)?;
        log::info!(target: "map::raster_load", "path={path:?} stage=band-metadata elapsed={:?}", started.elapsed());
        metadata
            .into_iter()
            .map(|metadata| Self::from_metadata(metadata, source_files.clone()))
            .collect()
    }

    fn from_metadata(mut metadata: LayerMetadata, source_files: Option<Arc<tempfile::TempDir>>) -> Result<Arc<Self>> {
        prepare_raster_metadata(&mut metadata)?;
        validate_raster_scaling(&metadata)?;
        let unscaling_enabled = metadata.scale.is_some();
        let range = scaled_range(&metadata, metadata.scale.unwrap_or_default());
        Self::styled(
            (Arc::new(metadata), None),
            source_files,
            ColorMapPreset::Turbo,
            ColorMapDirection::Regular,
            range,
            unscaling_enabled,
            (true, false, DEFAULT_EXTRUSION_HEIGHT, false),
        )
    }

    fn styled(
        (metadata, diff): (Arc<LayerMetadata>, Option<Arc<Self>>),
        source_files: Option<Arc<tempfile::TempDir>>,
        palette: ColorMapPreset,
        color_map_direction: ColorMapDirection,
        range: (f32, f32),
        unscaling_enabled: bool,
        display: (bool, bool, f32, bool),
    ) -> Result<Arc<Self>> {
        ensure!(valid_range(range), "Minimum must be less than maximum; both must be finite numbers.");
        let legend = Legend::linear(&ColorMap::Preset(palette, color_map_direction), range.0..range.1, None)?;
        let (errors, error_receiver) = async_channel::bounded(1);
        Ok(Arc::new(Self {
            id: NEXT_STYLE_ID.fetch_add(1, Ordering::Relaxed),
            metadata,
            diff,
            source_files,
            unscaling_enabled,
            clamp_colors: display.0,
            extruded: display.1,
            extrusion_height: display.2,
            extrusion_averaged: display.3,
            legend,
            palette,
            color_map_direction,
            range,
            errors,
            error_receiver,
        }))
    }

    pub fn restyled(&self, palette: ColorMapPreset, range: (f32, f32)) -> Result<Arc<Self>> {
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            palette,
            self.color_map_direction,
            range,
            self.unscaling_enabled,
            (self.clamp_colors, self.extruded, self.extrusion_height, self.extrusion_averaged),
        )
    }

    /// Reverses palette sampling without reloading data or changing its cache identity.
    pub fn with_color_map_direction(&self, direction: ColorMapDirection) -> Result<Arc<Self>> {
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            self.palette,
            direction,
            self.range,
            self.unscaling_enabled,
            (self.clamp_colors, self.extruded, self.extrusion_height, self.extrusion_averaged),
        )
    }

    /// Whether out-of-range values use the nearest endpoint color rather than nodata.
    pub fn clamp_colors(&self) -> bool {
        self.clamp_colors
    }

    /// Changes out-of-range rendering without reloading numeric data.
    pub fn with_clamp_colors(&self, enabled: bool) -> Result<Arc<Self>> {
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            self.palette,
            self.color_map_direction,
            self.range,
            self.unscaling_enabled,
            (enabled, self.extruded, self.extrusion_height, self.extrusion_averaged),
        )
    }

    pub fn is_extruded(&self) -> bool {
        self.extruded
    }

    /// Maximum bar height in units of ten native-resolution raster-pixel widths,
    /// independent of camera zoom and coverage/cache/geometry coarsening. Each scaled value multiplies this by
    /// its clamped position within the color-map range.
    pub fn extrusion_height(&self) -> f32 {
        self.extrusion_height
    }

    /// Creates an immutable style snapshot without invalidating numeric tiles.
    pub fn with_extrusion(&self, enabled: bool, height: f32) -> Result<Arc<Self>> {
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            self.palette,
            self.color_map_direction,
            self.range,
            self.unscaling_enabled,
            (self.clamp_colors, enabled, normalized_extrusion_height(height), self.extrusion_averaged),
        )
    }

    /// Whether extrusion averages each 2×2 pixel block into one bar. Defaults to false.
    pub fn is_extrusion_averaged(&self) -> bool {
        self.extrusion_averaged
    }

    /// Changes extrusion averaging without altering raw metadata or numeric tile identity.
    /// The setting is retained while extrusion is disabled.
    #[cfg(test)]
    pub fn with_extrusion_averaging(&self, enabled: bool) -> Result<Arc<Self>> {
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            self.palette,
            self.color_map_direction,
            self.range,
            self.unscaling_enabled,
            (self.clamp_colors, self.extruded, self.extrusion_height, enabled),
        )
    }

    /// Whether the raster declares scale or offset, including explicit identity values.
    pub fn has_scale_metadata(&self) -> bool {
        self.diff.is_none() && self.metadata.scale.is_some()
    }

    pub fn unscaling_enabled(&self) -> bool {
        self.unscaling_enabled
    }

    /// Effective raw-to-display conversion; declared tiler metadata stays unchanged.
    pub fn scale(&self) -> RasterScale {
        if self.unscaling_enabled {
            self.metadata.scale.unwrap_or_default()
        } else {
            RasterScale::default()
        }
    }

    /// A memory-only style snapshot in the target units, sharing the raw data identity.
    /// Non-invertible or unrepresentable custom ranges reset to the target data range.
    pub fn with_unscaling(&self, enabled: bool) -> Result<Arc<Self>> {
        let enabled = enabled && self.has_scale_metadata();
        let target = if enabled {
            self.metadata.scale.unwrap_or_default()
        } else {
            RasterScale::default()
        };
        let range = if enabled == self.unscaling_enabled {
            self.range
        } else {
            self.converted_range(target)
        };
        Self::styled(
            (self.metadata.clone(), self.diff.clone()),
            self.source_files.clone(),
            self.palette,
            self.color_map_direction,
            range,
            enabled,
            (self.clamp_colors, self.extruded, self.extrusion_height, self.extrusion_averaged),
        )
    }

    fn converted_range(&self, target: RasterScale) -> (f32, f32) {
        let current = self.scale();
        let convert = |value: f32| ((f64::from(value) - current.offset) / current.scale * target.scale + target.offset) as f32;
        let first = convert(self.range.0);
        let last = convert(self.range.1);
        let converted = (first.min(last), first.max(last));
        if current.scale != 0.0 && valid_range(converted) {
            converted
        } else {
            scaled_range(&self.metadata, target)
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn metadata(&self) -> &LayerMetadata {
        &self.metadata
    }

    pub(crate) fn viewport_bounds(&self) -> [f64; 4] {
        self.cog_reader()
            .and_then(|reader| reader.cog_metadata().data_bounds)
            .unwrap_or(self.metadata.bounds)
    }

    /// Borrows the native COG reader retained by the tile provider, without file I/O.
    pub(crate) fn cog_reader(&self) -> Option<&geo::cog::WebTilesReader> {
        self.metadata
            .tileprovider_data
            .as_deref()
            .and_then(|data| data.as_ref().downcast_ref::<geo::cog::WebTilesReader>())
    }

    pub fn range(&self) -> (f32, f32) {
        self.range
    }
    pub fn data_range(&self) -> (f32, f32) {
        self.data_range_with_scale(self.scale())
    }

    /// Derives display bounds from retained statistics without rebuilding a style.
    pub fn data_range_with_scale(&self, scale: RasterScale) -> (f32, f32) {
        let first = scaled_range(&self.metadata, scale);
        self.diff.as_ref().map_or(first, |other| difference_range(first, other.range()))
    }
    pub fn palette(&self) -> ColorMapPreset {
        self.palette
    }
    /// The palette's sampling direction; defaults to regular.
    pub fn color_map_direction(&self) -> ColorMapDirection {
        self.color_map_direction
    }
    pub fn legend(&self) -> &Legend {
        &self.legend
    }

    pub fn errors(&self) -> async_channel::Receiver<String> {
        self.error_receiver.clone()
    }

    pub fn is_numeric(&self) -> bool {
        self.metadata.band_nr.is_some()
    }

    pub fn report_tile_error(&self, error: &anyhow::Error) {
        let _ = self.errors.try_send(format!("Couldn’t render raster tiles: {error:#}"));
    }

    /// Raw data in a GPU-friendly format, independent of range and palette.
    /// NaN represents nodata. Scale and offset remain metadata for the shader;
    /// cached numeric values are never unscaled, normalized, or clipped.
    pub fn numeric_tile(&self, tile: Tile, dpi: u8) -> Result<Option<NumericTile>> {
        read_decoded_tile(&self.metadata, tile, dpi)
    }

    /// Reads a contiguous 1-based, half-open band window of this source's file.
    /// Native COGs read band ranges in bounded batches; other raster sources read
    /// each band through the single-band tile path. Empty coverage retains its
    /// band slot; numeric values remain raw. Cooperatively cancels obsolete
    /// windows between I/O and decode work.
    pub fn numeric_band_tiles_cancellable(&self, tile: Tile, bands: std::ops::Range<usize>, cancelled: impl Fn() -> bool) -> Result<Vec<Option<NumericTile>>> {
        if self.metadata.source_format != LayerSourceType::CloudOptimizedGeoTiff {
            return self.numeric_band_tiles_per_band(tile, bands, cancelled);
        }
        let request = TileRequest {
            tile,
            dpi_ratio: 1,
            tile_size: self.metadata.tile_size.unwrap_or(TILE_SIZE),
            tile_format: TileFormat::RasterTile,
        };
        DynamicTileProvider::get_multiband_tile_for_layer_cancellable(&self.metadata, &request, bands, &cancelled)?
            .into_iter()
            .map(|data| {
                ensure!(!cancelled(), "Multiband tile request cancelled");
                if data.is_empty() {
                    return Ok(None);
                }
                let width = data.columns().0 as u32;
                let height = data.rows().0 as u32;
                let values = data.iter_opt().map(|value| value.filter(|v| v.is_finite()).unwrap_or(f32::NAN)).collect();
                Ok(Some(NumericTile { width, height, values }))
            })
            .collect()
    }

    /// Band metadata only differs in its band number, so every band is read like
    /// the static renderer reads it, matching paused frames to selected bands.
    fn numeric_band_tiles_per_band(&self, tile: Tile, bands: std::ops::Range<usize>, cancelled: impl Fn() -> bool) -> Result<Vec<Option<NumericTile>>> {
        ensure!(bands.start > 0 && !bands.is_empty(), "Invalid 1-based band range: {bands:?}");
        let mut metadata = (*self.metadata).clone();
        bands
            .map(|band| {
                ensure!(!cancelled(), "Multiband tile request cancelled");
                metadata.band_nr = Some(band);
                read_decoded_tile(&metadata, tile, 1)
            })
            .collect()
    }

    pub fn palette_rgba(&self) -> Vec<u8> {
        // Sample the same processed palette as the legend, without involving
        // the display range (which might have tiny or very large values).
        let palette = ProcessedColorMap::<256>::create_for_preset(self.palette, self.color_map_direction);
        (0..=255)
            .flat_map(|ix| {
                let color = palette.get_color_by_value(ix);
                [color.r, color.g, color.b, color.a]
            })
            .collect()
    }

    pub fn source_json(&self, tile_template: &str) -> Value {
        json!({
            "type": "raster",
            "tiles": [tile_template],
            "tileSize": self.metadata.tile_size.unwrap_or(TILE_SIZE),
            "scheme": self.metadata.scheme,
            "minzoom": if self.metadata.band_nr.is_some() { 0 } else { self.metadata.min_zoom.clamp(0, 22) },
            "maxzoom": self.metadata.max_zoom.clamp(0, 22),
            "bounds": [self.metadata.bounds[0], self.metadata.bounds[1].clamp(-85.05112878, 85.05112878), self.metadata.bounds[2], self.metadata.bounds[3].clamp(-85.05112878, 85.05112878)]
        })
    }

    pub fn layer_json(&self, opacity: f32) -> Value {
        json!({
            "id": "local-raster-layer", "type": "raster", "source": "local-raster",
            "paint": { "raster-opacity": opacity, "raster-resampling": "nearest", "raster-fade-duration": 0 }
        })
    }

    /// Encoded image tile bytes, or an empty buffer for missing coverage.
    pub(crate) fn image_tile(&self, tile: Tile, dpi: u8) -> Result<Vec<u8>> {
        let metadata = &self.metadata;
        ensure!(!self.is_numeric(), "Expected an image raster");
        let request = TileRequest {
            tile,
            dpi_ratio: dpi,
            tile_size: metadata.tile_size.unwrap_or(TILE_SIZE),
            tile_format: metadata.tile_format,
        };
        let data = DynamicTileProvider::get_tile_for_layer(metadata, &request)?;
        ensure!(
            matches!(data.format, TileFormat::Png | TileFormat::Jpeg) || data.data.is_empty(),
            "The raster provider returned a non-image tile"
        );
        Ok(data.data)
    }
}

#[non_exhaustive]
pub struct NumericTile {
    pub width: u32,
    pub height: u32,
    pub values: Vec<f32>,
}

impl NumericTile {
    fn decode(bytes: &[u8]) -> Result<Self> {
        let data: AnyDenseArray = AnyDenseArray::from_raster_tile_bytes(bytes)?;
        let data = data.cast_to::<f32>();
        let width = data.columns().0 as u32;
        let height = data.rows().0 as u32;
        let values = data.iter_opt().map(|value| value.filter(|v| v.is_finite()).unwrap_or(f32::NAN)).collect();
        Ok(Self { width, height, values })
    }
}

struct RasterMetadata {
    layers: Vec<LayerMetadata>,
    source_files: Option<Arc<tempfile::TempDir>>,
}

fn raster_metadata(path: &Path, options: &TileProviderOptions, epsg: Option<u32>) -> Result<RasterMetadata> {
    let name = path_str(path)?;
    let native = || provider_metadata(path, options).map(|layers| RasterMetadata { layers, source_files: None });
    match RasterDriver::for_extension(name) {
        Some(RasterDriver::NetCDF) => return netcdf::metadata(path, options, epsg),
        // Do not assemble the archive into a raster. The MBTiles provider reads tiles directly.
        Some(RasterDriver::MBTiles) => return native(),
        _ => {}
    }
    let dataset = LazyRaster::open(name);
    if dataset.as_ref().is_ok_and(|raster| raster.driver() == RasterDriver::NetCDF) {
        return netcdf::metadata(path, options, epsg);
    }
    if let Ok(dataset) = &dataset
        && dataset.band_count() > 0
        && dataset.crs().is_unknown()
    {
        let crs = SpatialRef::from_epsg(epsg.context(MissingProjection)?)?;
        return raster_metadata_via_vrt(path, options, dataset, &crs);
    }
    native().or_else(|error| fallback_raster_metadata(path, options, &dataset.map_err(|_| error)?))
}

fn fallback_raster_metadata(path: &Path, options: &TileProviderOptions, raster: &LazyRaster) -> Result<RasterMetadata> {
    // Route Terrio-readable inputs that the tiler cannot open directly through a VRT.
    let mut metadata = raster_metadata_via_vrt(path, options, raster, &raster.crs())?;
    let format = match raster.driver() {
        RasterDriver::AAIGrid => LayerSourceType::ArcAscii,
        RasterDriver::GPKG => LayerSourceType::GeoPackage,
        RasterDriver::GTiff => LayerSourceType::GeoTiff,
        _ => LayerSourceType::Vrt,
    };
    for layer in &mut metadata.layers {
        layer.source_format = format;
    }
    Ok(metadata)
}

fn raster_metadata_via_vrt(path: &Path, options: &TileProviderOptions, raster: &LazyRaster, crs: &SpatialRef) -> Result<RasterMetadata> {
    let directory = Arc::new(tempfile::tempdir().context("Could not create a temporary raster directory")?);
    let output = directory
        .path()
        .join(path.file_name().context("Raster has no file name")?)
        .with_extension("vrt");
    let absolute = path.canonicalize()?;
    let source = path_str(&absolute)?;
    ensure!(!raster.is_complex(), "Complex raster bands are not supported");
    ensure!(
        raster.geotransform_present(),
        "An EPSG code alone cannot locate a raster without a geotransform"
    );
    let bands = raster.band_metadata();
    write_vrt(source, raster, &output, crs, raster.geo_transform(), bands)?;
    let mut layers = WarpingTileProvider::new(&output, options)?.layers();
    restore_band_metadata(&mut layers, bands);
    Ok(RasterMetadata {
        layers,
        source_files: Some(directory),
    })
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("Raster path is not UTF-8")
}

// Serialize a reference, not a copy of the raster's pixels. Source names are absolute
// so the descriptor can live in a temporary directory.
fn write_vrt(source: &str, raster: &LazyRaster, output: &Path, crs: &SpatialRef, gt: [f64; 6], band_info: &[BandMetadata]) -> Result<()> {
    let block_size = raster.block_size().unwrap_or((raster.width(), 1));
    let bands = (1..=raster.band_count())
        .map(|band| {
            let info = band_info.get(band - 1).cloned().unwrap_or_default();
            VrtCopyBand {
                data_type: data_type_name(raster.band_data_type(band)).into(),
                block_size,
                description: info.description,
                nodata: raster.band_nodata(band),
                unit: info.unit,
                offset: info.offset,
                scale: info.scale,
                color_interp: info.color_interp,
                color_table: raster.band_color_table(band).to_vec(),
                metadata: info.items,
                metadata_domains: vrt_metadata_domains(raster, Some(band - 1)),
            }
        })
        .collect();
    let spec = VrtCopySpec {
        source: source.to_owned(),
        source_base_dir: None,
        width: raster.width(),
        height: raster.height(),
        srs: crs.authority_code().or_else(|| crs.to_wkt()),
        geo_transform: Some(gt),
        metadata: raster.metadata(),
        metadata_domains: vrt_metadata_domains(raster, None),
        gcps: vec![],
        gcp_srs: None,
        bands,
        has_mask: raster.has_mask(),
        mask_block_size: block_size,
    };
    std::fs::write(output, spec.to_xml(None)?)?;
    Ok(())
}

type VrtMetadataDomains = Vec<(String, Vec<(String, String)>)>;

fn vrt_metadata_domains(raster: &LazyRaster, band: Option<usize>) -> VrtMetadataDomains {
    raster
        .metadata_domains()
        .iter()
        .filter(|(index, _, _)| *index == band)
        .map(|(_, name, items)| (name.clone(), items.clone()))
        .collect()
}

fn provider_metadata(path: &Path, options: &TileProviderOptions) -> Result<Vec<LayerMetadata>> {
    // The optimized COG reader only accepts web-tile-aligned COGs. Other
    // COGs and raster formats use on-demand warping.
    DynamicTileProvider::new(options.clone())
        .add_file(path)
        .or_else(|_| WarpingTileProvider::new(path, options).map(|provider| provider.layers()))
        .with_context(|| format!("Could not open {}", path.display()))
}

fn prepare_raster_metadata(metadata: &mut LayerMetadata) -> Result<()> {
    if metadata.source_format == LayerSourceType::Unknown {
        // VRT and other Terrio-only drivers use the generic warping provider.
        metadata.source_format = LayerSourceType::GeoTiff;
    }
    ensure!(
        metadata.bounds.iter().all(|value| value.is_finite()),
        "The raster has invalid geographic bounds"
    );
    if metadata.source_format != LayerSourceType::CloudOptimizedGeoTiff && metadata.band_nr.is_some() {
        // Terrio can synthesize tiles below the stored overview levels.
        metadata.min_zoom = 0;
        metadata.max_zoom = metadata.max_zoom.max(0);
    }
    if metadata.source_format == LayerSourceType::Mbtiles {
        ensure!(
            matches!(metadata.tile_format, TileFormat::Png | TileFormat::Jpeg),
            "Only PNG/JPEG raster MBTiles are supported"
        );
    }
    Ok(())
}

fn refresh_dataset_metadata(metadata: &mut [LayerMetadata]) -> Result<()> {
    // Opening a many-band TIFF or VRT reparses metadata for every band. Reuse
    // the dataset for adjacent bands, without retaining all NetCDF grid handles.
    for layers in metadata.chunk_by_mut(|left, right| left.path == right.path) {
        if layers.iter().any(|layer| layer.band_nr.is_some()) {
            refresh_file_metadata(layers)?;
        }
    }
    Ok(())
}

fn refresh_file_metadata(layers: &mut [LayerMetadata]) -> Result<()> {
    let path = path_str(&layers[0].path)?;
    let mut dataset = LazyRaster::open(path)?;
    restore_band_metadata(layers, dataset.band_metadata());
    let is_time_series = layers[0].source_format == LayerSourceType::Netcdf && layers.len() > 1;
    if is_time_series {
        return refresh_time_series_ranges(layers, &mut dataset);
    }
    for layer in layers {
        if let Some(band) = layer.band_nr {
            refresh_band_statistics(layer, &mut dataset, band)?;
        }
    }
    Ok(())
}

// All layers belong to the same adjacent-path chunk and share this dataset.
fn refresh_time_series_ranges(layers: &mut [LayerMetadata], dataset: &mut LazyRaster) -> Result<()> {
    if layers.iter().all(has_statistics) {
        return Ok(());
    }
    // Opening must not scan every hour in a year. Keep cached per-band ranges;
    // estimate missing ranges from a bounded set spanning the whole time series.
    let samples = layers.len().min(MAX_RANGE_SAMPLE_BANDS);
    for sample in 0..samples {
        let index = sample * (layers.len() - 1) / (samples - 1);
        let layer = &mut layers[index];
        if let Some(band) = layer.band_nr {
            refresh_band_statistics(layer, dataset, band)?;
        }
    }
    let range = layers
        .iter()
        .filter(|layer| has_statistics(layer))
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(min, max), layer| {
            (min.min(layer.min_value), max.max(layer.max_value))
        });
    let range = display_range(range.0, range.1);
    for layer in layers {
        if !has_statistics(layer) {
            (layer.min_value, layer.max_value) = range;
        }
    }
    Ok(())
}

fn has_statistics(metadata: &LayerMetadata) -> bool {
    metadata.min_value.is_finite() && metadata.max_value.is_finite() && metadata.min_value <= metadata.max_value
}

fn restore_band_metadata(layers: &mut [LayerMetadata], bands: &[BandMetadata]) {
    for layer in layers {
        let Some(info) = layer.band_nr.and_then(|band| bands.get(band - 1)) else {
            continue;
        };
        if let Some(description) = &info.description {
            layer.description = description.trim().to_owned();
        }
        // VRT and TIFF serializers may omit explicit identity coefficients.
        // Keep an earlier source declaration when the temporary reader has none.
        if layer.scale.is_none() && (info.scale.is_some() || info.offset.is_some()) {
            layer.scale = Some(RasterScale {
                scale: info.scale.unwrap_or(1.),
                offset: info.offset.unwrap_or(0.),
            });
        }
    }
}

fn refresh_band_statistics(metadata: &mut LayerMetadata, dataset: &mut LazyRaster, band: usize) -> Result<()> {
    if !has_statistics(metadata)
        && let Some((min, max)) = dataset.approx_min_max(band)?
    {
        (metadata.min_value, metadata.max_value) = (min as f32, max as f32);
    }
    Ok(())
}

fn validate_raster_scaling(metadata: &LayerMetadata) -> Result<()> {
    let RasterScale { scale, offset } = metadata.scale.unwrap_or_default();
    ensure!(
        scale.is_finite() && offset.is_finite() && (scale as f32).is_finite() && (offset as f32).is_finite() && (scale == 0.0 || scale as f32 != 0.0),
        "Raster scale and offset must be finite and representable by the renderer"
    );
    Ok(())
}

fn read_decoded_tile(metadata: &LayerMetadata, tile: Tile, dpi: u8) -> Result<Option<NumericTile>> {
    let request = TileRequest {
        tile,
        dpi_ratio: dpi,
        tile_size: metadata.tile_size.unwrap_or(TILE_SIZE),
        tile_format: TileFormat::RasterTile,
    };
    let raw = read_numeric_tile(metadata, &request)?;
    if raw.data.is_empty() {
        return Ok(None);
    }
    NumericTile::decode(&raw.data).map(Some)
}

pub(crate) fn read_numeric_tile(metadata: &LayerMetadata, request: &TileRequest) -> tiler::Result<tiler::TileData> {
    let warp = || {
        let mut metadata = metadata.clone();
        metadata.min_zoom = 0;
        WarpingTileProvider::tile(&metadata, request)
    };
    if metadata.source_format != LayerSourceType::CloudOptimizedGeoTiff {
        return DynamicTileProvider::get_tile_for_layer(metadata, request);
    }
    if request.tile.z < metadata.min_zoom {
        warp()
    } else {
        DynamicTileProvider::get_tile_for_layer(metadata, request).or_else(|_| warp())
    }
}

fn scaled_range(metadata: &LayerMetadata, RasterScale { scale, offset }: RasterScale) -> (f32, f32) {
    let first = (f64::from(metadata.min_value) * scale + offset) as f32;
    let last = (f64::from(metadata.max_value) * scale + offset) as f32;
    display_range(first.min(last), first.max(last))
}

// Use conservative extrema without scanning the rasters, keeping zero at the palette midpoint.
fn difference_range(first: (f32, f32), second: (f32, f32)) -> (f32, f32) {
    let bound = (first.0 - second.1).abs().max((first.1 - second.0).abs());
    (-bound, bound)
}

fn valid_range((min, max): (f32, f32)) -> bool {
    min.is_finite() && max.is_finite() && (max - min).is_finite() && min < max
}

fn display_range(min: f32, max: f32) -> (f32, f32) {
    if valid_range((min, max)) {
        (min, max)
    } else if min.is_finite() && min == max {
        let padding = (min.abs() * 0.01).max(1.0);
        ((min - padding).max(f32::MIN), (max + padding).min(f32::MAX))
    } else {
        (0.0, 255.0)
    }
}

#[cfg(test)]
#[path = "raster_source_loading_tests.rs"]
mod loading_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use test_support::{raster, write_aligned_cog, write_netcdf_native_fixture};

    const TILE_TEMPLATE: &str = "map-raster://1/{z}/{x}/{y}.png";

    #[test]
    fn constant_and_missing_statistics_have_usable_ranges() {
        assert_eq!(display_range(5.0, 5.0), (4.0, 6.0));
        assert_eq!(display_range(f32::NAN, f32::NAN), (0.0, 255.0));
    }

    #[test]
    fn dataset_metadata_refresh_preserves_each_band_and_source_path() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let options = TileProviderOptions {
            calculate_stats: false,
            zoom_level_strategy: geo::ZoomLevelStrategy::PreferHigher,
        };
        let mut metadata = Vec::new();
        for name in ["first.tif", "second.tif"] {
            let path = directory.path().join(name);
            test_support::write_raster(&path, 3857, 3)?;
            metadata.extend(provider_metadata(&path, &options)?);
        }
        refresh_dataset_metadata(&mut metadata)?;
        for layer in metadata {
            let band_nr = layer.band_nr.unwrap();
            assert_eq!(layer.min_value, (8 + band_nr * 10) as f32);
            assert_eq!(layer.max_value, (126 + band_nr * 10) as f32);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires MAP_TEST_RASTER pointing to a local raster file"]
    fn local_raster_opens_all_bands() -> Result<()> {
        let path = std::path::PathBuf::from(std::env::var("MAP_TEST_RASTER")?);
        let started = std::time::Instant::now();
        let sources = RasterSource::open(&path)?;
        eprintln!("Opened {} raster bands in {:?}", sources.len(), started.elapsed());
        assert_eq!(sources.len(), raster(&path)?.band_count());
        Ok(())
    }

    #[test]
    #[ignore = "requires MAP_TEST_NETCDF pointing to a local NetCDF file"]
    fn netcdf_local_file_opens_all_layers_and_reads_tiles() -> Result<()> {
        let path = std::path::PathBuf::from(std::env::var("MAP_TEST_NETCDF")?);
        let epsg = std::env::var("MAP_TEST_EPSG").ok().map(|value| value.parse::<u32>()).transpose()?;
        let _ = env_logger::try_init();
        let started = std::time::Instant::now();
        assert!(crate::vector_source::VectorSource::open(&path)?.is_none());
        print_netcdf_coordinates(&path)?;
        let dataset = raster(&path)?;
        eprintln!(
            "Raster size={}x{}, bands={}, subdatasets={}",
            dataset.width(),
            dataset.height(),
            dataset.band_count(),
            dataset.subdatasets().len()
        );
        let sources = RasterSource::open_with_epsg(&path, epsg)?;
        eprintln!("Opened {} NetCDF raster layers in {:?}", sources.len(), started.elapsed());
        // A time series may have thousands of bands; sample the endpoints.
        for source in sources.first().into_iter().chain(sources.last()) {
            let metadata = source.metadata();
            let [west, south, east, north] = metadata.bounds;
            let coordinate = geo::Coordinate::latlon((south + north) / 2.0, (west + east) / 2.0);
            let tile = Tile::for_coordinate(coordinate, metadata.max_zoom.clamp(0, 22));
            let data = source.numeric_tile(tile, 1)?.context("Missing NetCDF tile")?;
            assert_eq!(data.values.len(), data.width as usize * data.height as usize);
            eprintln!("{}: bounds={:?}, range={:?}", metadata.name, metadata.bounds, source.range());
        }
        eprintln!("Opened and sampled NetCDF in {:?}", started.elapsed());
        Ok(())
    }

    fn print_netcdf_coordinates(path: &Path) -> Result<()> {
        let dataset = terrio::multidim::open(path_str(path)?)?;
        for array in dataset.root.arrays_recursive() {
            if let [size] = array.shape().as_slice()
                && *size > 1
            {
                let values = array.read()?.data()?;
                eprintln!("Coordinate {}: first={}, last={}", array.info.path, values.get_f64(0), values.get_f64(size - 1));
            }
        }
        Ok(())
    }

    #[test]
    fn netcdf_coordinate_references_resolve_relative_to_their_variable_group() {
        assert_eq!(netcdf::reference("/grid", "latitude"), "latitude");
        assert_eq!(netcdf::reference("/group/grid", "latitude"), "group/latitude");
        assert_eq!(netcdf::reference("/group/grid", "/latitude"), "latitude");
    }

    #[test]
    fn netcdf_rejects_grids_without_georeferencing_instead_of_guessing_an_extent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("unreferenced.nc");
        test_support::unreferenced(&path)?;
        let error = RasterSource::open(&path).err().context("An unreferenced grid should be rejected")?;
        assert!(format!("{error:#}").contains("No georeferenced 2D grids"));
        Ok(())
    }

    #[test]
    fn netcdf_adds_each_grid_variable_without_coordinate_variables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("variables.nc");
        super::test_support::write_netcdf(&path, false, false)?;
        assert!(crate::vector_source::VectorSource::open(&path)?.is_none());
        let dataset = terrio::multidim::open(path_str(&path)?)?;
        for name in ["lat", "lon"] {
            assert_eq!(dataset.array(name)?.shape(), [64, 64]);
        }
        let sources = RasterSource::open(&path)?;
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].metadata().name, "variables - Band1");
        assert_eq!(sources[1].metadata().name, "variables - Band2");
        assert_ne!(sources[0].metadata().id, sources[1].metadata().id);
        for (index, source) in sources.iter().enumerate() {
            let tile = source.numeric_tile(Tile { z: 3, x: 3, y: 3 }, 1)?.context("Missing NetCDF tile")?;
            assert!(tile.values.iter().any(|value| (*value - (index + 1) as f32 * 10.0).abs() <= 1.0));
        }
        Ok(())
    }

    #[test]
    fn netcdf_time_slices_use_dimension_labels_and_preserve_temporary_sources_when_restyled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("time.nc");
        super::test_support::write_netcdf(&path, true, false)?;
        let sources = RasterSource::open(&path)?;
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].metadata().name, "time - WBGT [time=0]");
        assert_eq!(sources[1].metadata().name, "time - WBGT [time=1]");
        let restyled = sources[1]
            .with_color_map_direction(ColorMapDirection::Reversed)?
            .restyled(ColorMapPreset::Gray, (0.0, 30.0))?;
        let toggled = restyled.with_unscaling(false)?;
        assert!(toggled.color_map_direction() == ColorMapDirection::Reversed);
        assert!(Arc::ptr_eq(sources[1].source_files.as_ref().unwrap(), toggled.source_files.as_ref().unwrap()));
        let vrt_path = toggled.metadata().path.clone();
        drop(restyled);
        let restyled = toggled;
        drop(sources);
        let tile = restyled.numeric_tile(Tile { z: 3, x: 3, y: 3 }, 1)?.context("Missing NetCDF time slice")?;
        assert!(tile.values.iter().any(|value| (20.0..=21.0).contains(value)));
        drop(restyled);
        assert!(
            !vrt_path.exists(),
            "Temporary sources should be removed after their last style snapshot is dropped"
        );
        Ok(())
    }

    #[test]
    fn netcdf_uses_explicit_transform_and_crs_attributes_without_cf_georeferencing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("metadata & transform.nc");
        super::test_support::write_netcdf(&path, true, true)?;
        let original = std::fs::read(&path)?;
        assert!(!raster(&path)?.geotransform_present());
        let source = RasterSource::open(&path)?.remove(0);
        assert_eq!(source.metadata().epsg, Some(geo::crs::epsg::WGS84_WEB_MERCATOR));
        assert_eq!(
            read_raster_values(&source.metadata().path, 1, (0, 0), (1, 1))?,
            &[10.0],
            "Northern rows must remain north"
        );
        assert_eq!(
            read_raster_values(&source.metadata().path, 1, (0, 63), (1, 1))?,
            &[11.0],
            "Southern rows must remain south"
        );
        let tile = source
            .numeric_tile(Tile { z: 3, x: 3, y: 3 }, 1)?
            .context("Missing georeferenced NetCDF tile")?;
        assert!(tile.values.contains(&10.0));
        assert_eq!(std::fs::read(&path)?, original);
        Ok(())
    }

    #[test]
    fn netcdf_grouped_native_fallback_resolves_container_and_subdataset_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("grouped.nc");
        write_netcdf_native_fixture(&path, true, json!({}), None)?;
        let dataset = terrio::multidim::open(path_str(&path)?)?;
        assert!(!raster(&path)?.geotransform_present());
        let selected = dataset.array("/forecast/day/WBGT")?;
        let sources = RasterSource::open(&path)?;
        assert_eq!(sources.len(), 2);
        assert_grouped_netcdf_values(&sources)?;
        let output = dir.path().join("selected.vrt");
        let grid = netcdf::Grid {
            dataset: &dataset,
            path: &path,
            options: &TileProviderOptions::default(),
            epsg: None,
        };
        let metadata = grid.layers(&selected, &output)?;
        assert_eq!(metadata.len(), 2);
        assert!(metadata[0].name.starts_with("grouped - /forecast/day/WBGT"));
        assert_eq!(read_raster_values(&output, 2, (0, 0), (1, 2))?, &[20.0, 21.0]);
        Ok(())
    }

    fn read_raster_values(path: &Path, band: usize, origin: (usize, usize), size: (usize, usize)) -> Result<Vec<f32>> {
        test_support::values(&mut raster(path)?, band, origin, size)
    }

    fn assert_grouped_netcdf_values(sources: &[Arc<RasterSource>]) -> Result<()> {
        for (index, source) in sources.iter().enumerate() {
            let values = read_raster_values(&source.metadata().path, index + 1, (0, 0), (4, 2))?;
            let value = (index + 1) as f32 * 10.0;
            assert_eq!(values.as_slice(), &[value, -1.0, 1000.0, -9999.0, value + 1.0, 0.0, 100.0, value + 2.0]);
        }
        Ok(())
    }

    #[test]
    fn raster_rejects_scaling_that_cannot_be_represented_by_shader_uniforms() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for (index, (scale, offset)) in [(1e-46, 0.0), (f64::MAX, 0.0), (1.0, f64::MAX)].into_iter().enumerate() {
            let path = dir.path().join(format!("invalid-scale-{index}.tif"));
            super::test_support::write_raster(&path, 4326, 1)?;
            set_band_scales(&path, &[(scale, offset)])?;
            let error = RasterSource::open(&path)
                .err()
                .context("Unrepresentable scaling must not silently render incorrectly")?;
            assert!(error.to_string().contains("Raster scale and offset"));
        }
        Ok(())
    }

    fn open_scaled_fixture(directory: &Path, scale: Option<f64>, offset: Option<f64>) -> Result<Arc<RasterSource>> {
        let path = directory.join("scaled.tif");
        super::test_support::write_raster(&path, 4326, 1)?;
        if scale.is_some() || offset.is_some() {
            // GeoTIFF can omit explicitly set identity coefficients on save.
            // PAM preserves the declaration so presence is tested independently of value.
            let scale = scale.map_or(String::new(), |value| format!("<Scale>{value}</Scale>"));
            let offset = offset.map_or(String::new(), |value| format!("<Offset>{value}</Offset>"));
            std::fs::write(
                directory.join("scaled.tif.aux.xml"),
                format!("<PAMDataset><PAMRasterBand band=\"1\">{scale}{offset}</PAMRasterBand></PAMDataset>"),
            )?;
        }
        Ok(RasterSource::open(&path)?.remove(0))
    }

    #[test]
    fn unscaling_metadata_presence_distinguishes_absent_identity_and_offset_only() -> Result<()> {
        for (scale, offset) in [(None, None), (Some(1.0), None), (None, Some(0.0)), (Some(1.0), Some(0.0)), (None, Some(7.0))] {
            let dir = tempfile::tempdir()?;
            let source = open_scaled_fixture(dir.path(), scale, offset)?;
            let present = scale.is_some() || offset.is_some();
            assert_eq!(source.has_scale_metadata(), present, "Declared scale {scale:?}, offset {offset:?}");
            assert_eq!(source.unscaling_enabled(), present);
            assert_eq!(
                source.scale(),
                RasterScale {
                    scale: scale.unwrap_or(1.0),
                    offset: offset.unwrap_or(0.0)
                }
            );
            let raw = source.with_unscaling(false)?;
            assert_eq!(raw.has_scale_metadata(), present);
            assert!(!raw.unscaling_enabled());
            assert_eq!(raw.scale(), RasterScale::default());
            assert_eq!(raw.with_unscaling(true)?.unscaling_enabled(), present);
        }
        Ok(())
    }

    #[test]
    fn unscaling_converts_custom_ranges_in_both_directions_and_sorts_negative_scale() -> Result<()> {
        for (scale, physical) in [(2.0, (50.0, 90.0)), (-2.0, (-70.0, -30.0))] {
            let dir = tempfile::tempdir()?;
            let source = open_scaled_fixture(dir.path(), Some(scale), Some(10.0))?.restyled(ColorMapPreset::Gray, physical)?;
            let raw = source.with_unscaling(false)?;
            assert_eq!(raw.range(), (20.0, 40.0));
            assert_eq!(raw.data_range(), (source.metadata().min_value, source.metadata().max_value));
            assert_eq!(raw.legend().total_value_range(), 20.0..=40.0);
            let physical_again = raw.with_unscaling(true)?;
            assert_eq!(physical_again.range(), physical);
            assert_eq!(physical_again.data_range(), source.data_range());
            assert_eq!(physical_again.legend().total_value_range(), physical.0..=physical.1);
            assert_eq!(physical_again.with_unscaling(true)?.range(), physical);
            assert_eq!(raw.with_unscaling(false)?.range(), raw.range());
        }
        Ok(())
    }

    #[test]
    fn unscaling_zero_scale_resets_noninvertible_and_collapsed_ranges_to_target_data() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(0.0), Some(12.0))?.restyled(ColorMapPreset::Blues, (9.0, 15.0))?;
        let raw = source.with_unscaling(false)?;
        assert_eq!(raw.range(), raw.data_range());
        assert_eq!(raw.data_range(), (source.metadata().min_value, source.metadata().max_value));
        let custom_raw = raw.restyled(ColorMapPreset::Gray, (20.0, 40.0))?;
        let physical = custom_raw.with_unscaling(true)?;
        assert_eq!(physical.scale(), RasterScale { scale: 0.0, offset: 12.0 });
        assert_eq!(physical.range(), (11.0, 13.0));
        assert_eq!(physical.range(), physical.data_range());
        assert_eq!(physical.legend().total_value_range(), 11.0..=13.0);
        Ok(())
    }

    #[test]
    fn unscaling_invalid_converted_ranges_reset_to_target_data() -> Result<()> {
        for (scale, offset, enabled, range) in [
            (1e-30, 0.0, false, (1e20, 2e20)),
            (1e30, 0.0, true, (1e20, 2e20)),
            (2.0, 0.0, true, (-1e38, 1e38)),
            (1.0, 1e20, true, (20.0, 40.0)),
        ] {
            let dir = tempfile::tempdir()?;
            let source = open_scaled_fixture(dir.path(), Some(scale), Some(offset))?;
            let source = source.with_unscaling(!enabled)?.restyled(ColorMapPreset::Gray, range)?;
            let toggled = source.with_unscaling(enabled)?;
            assert_eq!(toggled.range(), toggled.data_range());
            assert!(valid_range(toggled.range()));
        }
        Ok(())
    }

    #[test]
    fn unscaling_snapshots_preserve_metadata_raw_tiles_palette_and_cache_identity_without_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?.restyled(ColorMapPreset::Blues, (-70.0, -30.0))?;
        let raw = source.with_unscaling(false)?;
        let tile = Tile { z: 3, x: 3, y: 3 };
        let before = source.numeric_tile(tile, 1)?.context("Missing scaled tile")?;
        let after = raw.numeric_tile(tile, 1)?.context("Missing raw tile")?;
        assert_eq!(
            before.values.iter().map(|value| value.to_bits()).collect::<Vec<_>>(),
            after.values.iter().map(|value| value.to_bits()).collect::<Vec<_>>()
        );
        assert_unscaled_snapshots_without_reads(&source, &raw)
    }

    fn assert_unscaled_snapshots_without_reads(source: &RasterSource, raw: &RasterSource) -> Result<()> {
        // No subsequent snapshot operation may reopen the backing dataset.
        std::fs::remove_file(&source.metadata().path)?;
        let toggled = source.with_unscaling(false)?;
        let restyled = toggled.restyled(ColorMapPreset::Gray, (25.0, 30.0))?;
        for snapshot in [raw, &*toggled, &*restyled] {
            assert_ne!(source.id(), snapshot.id());
            assert!(Arc::ptr_eq(&source.metadata, &snapshot.metadata));
            assert_eq!(source.metadata().id, snapshot.metadata().id);
            assert_eq!(snapshot.metadata().scale, Some(RasterScale { scale: -2.0, offset: 10.0 }));
            assert_eq!(source.source_json(TILE_TEMPLATE), snapshot.source_json(TILE_TEMPLATE));
            assert!(snapshot.has_scale_metadata());
            assert!(!snapshot.unscaling_enabled());
        }
        assert_eq!(toggled.palette(), source.palette());
        assert_eq!(toggled.palette_rgba(), source.palette_rgba());
        assert_eq!(restyled.with_unscaling(true)?.range(), (-50.0, -40.0));
        Ok(())
    }

    #[test]
    fn raster_scale_metadata_changes_physical_ranges_but_keeps_tiles_raw() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scaled.tif");
        super::test_support::write_raster(&path, 4326, 3)?;
        let original = RasterSource::open(&path)?;
        let coefficients = [(0.01, -4.0), (-0.5, 7.0), (0.0, 12.0)];
        set_band_scales(&path, &coefficients)?;
        let scaled = RasterSource::open(&path)?;
        for (index, (scale, offset)) in coefficients.iter().copied().enumerate() {
            assert_scaled_source(&original[index], &scaled[index], RasterScale { scale, offset })?;
        }
        Ok(())
    }

    fn set_band_scales(path: &Path, coefficients: &[(f64, f64)]) -> Result<()> {
        let mut dataset = test_support::test_dataset(4326, coefficients.len())?;
        dataset.band_metadata = coefficients
            .iter()
            .map(|&(scale, offset)| terrio::BandMetadata {
                scale: Some(scale),
                offset: Some(offset),
                ..Default::default()
            })
            .collect();
        test_support::save(path, &dataset)
    }

    fn assert_scaled_source(original: &RasterSource, source: &RasterSource, RasterScale { scale, offset }: RasterScale) -> Result<()> {
        assert_eq!(source.metadata().scale, Some(RasterScale { scale, offset }));
        assert_eq!(source.metadata().min_value, original.metadata().min_value, "Statistics stay in raw units");
        assert_eq!(source.metadata().max_value, original.metadata().max_value);
        let first = (f64::from(source.metadata().min_value) * scale + offset) as f32;
        let last = (f64::from(source.metadata().max_value) * scale + offset) as f32;
        let expected = if scale == 0.0 { (11.0, 13.0) } else { (first.min(last), first.max(last)) };
        assert_eq!(source.data_range(), expected);
        assert_eq!(source.range(), expected);
        let tile = Tile { z: 3, x: 3, y: 3 };
        let raw = original.numeric_tile(tile, 1)?.context("Missing original tile")?;
        let values = source.numeric_tile(tile, 1)?.context("Missing scaled tile")?;
        assert!(
            raw.values.iter().zip(&values.values).all(|(a, b)| a == b || (a.is_nan() && b.is_nan())),
            "Scale/offset must not change cached pixel values or nodata"
        );
        let restyled = source.restyled(ColorMapPreset::Gray, expected)?;
        assert_eq!(restyled.metadata().scale, Some(RasterScale { scale, offset }));
        assert_eq!(restyled.metadata().id, source.metadata().id);
        Ok(())
    }

    #[test]
    fn netcdf_native_fallback_masks_cf_validity_and_keeps_raw_values_for_shader_unscaling() -> Result<()> {
        for validity in [json!({"valid_range":[0.,100.]}), json!({"valid_min":0.,"valid_max":100.})] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("validity & raw.nc");
            write_netcdf_native_fixture(&path, false, validity, None)?;
            let sources = RasterSource::open(&path)?;
            assert_eq!(sources.len(), 2);
            for (index, source) in sources.iter().enumerate() {
                let mut vrt = raster(&source.metadata().path)?;
                assert_eq!(vrt.band_nodata(index + 1), Some(-9999.));
                assert_eq!(vrt.band_metadata()[index].scale, Some(0.5));
                assert_eq!(vrt.band_metadata()[index].offset, Some(-7.));
                let value = (index + 1) as f32 * 10.0;
                assert_eq!(
                    test_support::values(&mut vrt, index + 1, (0, 0), (4, 2))?,
                    &[value, -9999.0, -9999.0, -9999.0, value + 1.0, 0.0, 100.0, value + 2.0]
                );
                assert_eq!(source.metadata().scale, Some(RasterScale { scale: 0.5, offset: -7.0 }));
                assert_eq!(source.data_range(), (-7.0, 43.0));
            }
        }
        Ok(())
    }

    #[test]
    fn netcdf_detects_ascending_and_descending_y_coordinates_without_cf_axis_attributes() -> Result<()> {
        for (coordinates, expected) in [([500_000.0, -500_000.0], [10.0, 11.0]), ([-500_000.0, 500_000.0], [11.0, 10.0])] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("orientation.nc");
            write_netcdf_native_fixture(&path, false, json!({}), Some(coordinates))?;
            assert!(!raster(&path)?.geotransform_present(), "Fixture must reproduce unrecognized coordinate axes");
            let sources = RasterSource::open(&path)?;
            assert_eq!(sources.len(), 2);
            assert_netcdf_orientation(&sources, expected)?;
        }
        Ok(())
    }

    fn assert_netcdf_orientation(sources: &[Arc<RasterSource>], expected: [f32; 2]) -> Result<()> {
        for (index, source) in sources.iter().enumerate() {
            let mut vrt = raster(&source.metadata().path)?;
            assert_eq!(vrt.geo_transform(), [-1_000_000., 500_000., 0., 1_000_000., 0., -1_000_000.]);
            let values = test_support::values(&mut vrt, index + 1, (0, 0), (1, 2))?;
            assert_eq!(
                values.as_slice(),
                &expected.map(|value| value + index as f32 * 10.0),
                "Coordinates must determine north/south ordering"
            );
        }
        Ok(())
    }

    #[test]
    fn geographic_rasters_are_warped_into_raw_numeric_tiles_with_nodata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("geographic.tif");
        super::test_support::write_raster(&path, 4326, 2)?;
        let sources = RasterSource::open(&path)?;
        assert_eq!(sources.len(), 2, "Each numeric band must be selectable");
        let source = &sources[0];
        assert!(source.range().0 < source.range().1);
        assert!(source.range().0 >= 0.0, "Nodata must not affect the color range");
        let tile = source.numeric_tile(Tile { z: 3, x: 3, y: 3 }, 2)?.context("Missing numeric tile")?;
        assert_eq!((tile.width, tile.height), (512, 512));
        assert!(tile.values.iter().any(|value| value.is_nan()), "Outside pixels and nodata must stay invalid");
        assert!(tile.values.iter().any(|value| value.is_finite()), "The warped tile must contain raster data");
        let empty = source.numeric_tile(Tile { z: 4, x: 0, y: 0 }, 1)?;
        assert!(empty.is_none(), "Tiles outside the raster must be empty");
        Ok(())
    }

    #[test]
    fn mercator_tiles_keep_declared_nodata_invalid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nodata.tif");
        super::test_support::write_raster(&path, 3857, 1)?;
        let source = RasterSource::open(&path)?.remove(0);
        let tile = source.numeric_tile(Tile { z: 3, x: 3, y: 3 }, 1)?.context("Missing numeric tile")?;
        assert!(tile.values[0].is_nan(), "Padding must stay invalid");
        assert!(
            tile.values[250 * tile.width as usize + 210].is_nan(),
            "Declared nodata inside the raster must stay invalid"
        );
        assert!(tile.values[250 * tile.width as usize + 250].is_finite(), "Data must remain valid");
        Ok(())
    }

    #[test]
    fn mercator_tiles_without_declared_nodata_keep_padding_invalid_and_zero_valid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("no-nodata.tif");
        write_zero_raster_without_nodata(&path)?;

        let source = RasterSource::open(&path)?.remove(0);
        for (z, x, y) in [(3, 3, 3), (2, 1, 1)] {
            let tile = source.numeric_tile(Tile { z, x, y }, 1)?.context("Missing numeric tile")?;
            assert!(tile.values[0].is_nan(), "Padding outside the raster must stay invalid at zoom {z}");
            assert_eq!(
                tile.values[250 * tile.width as usize + 250],
                0.0,
                "Valid zero pixels must remain valid at zoom {z}"
            );
        }
        if let Some(tile) = source.numeric_tile(Tile { z: 3, x: 0, y: 0 }, 1)? {
            assert!(
                tile.values.iter().all(|value| value.is_nan()),
                "Tiles outside the raster must not contain valid padding"
            );
        }
        Ok(())
    }

    fn write_zero_raster_without_nodata(path: &Path) -> Result<()> {
        let mut dataset = test_support::test_dataset(3857, 1)?;
        dataset.has_nodata = false;
        dataset.raster.data = terrio::raster::RasterData::F32(vec![0.; 4096]);
        test_support::save(path, &dataset)
    }

    #[test]
    fn color_map_direction_reverses_palette_and_legend_samples_and_is_reversible() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), None, None)?;
        assert!(source.color_map_direction() == ColorMapDirection::Regular);
        for preset in [ColorMapPreset::Turbo, ColorMapPreset::Gray, ColorMapPreset::Blues, ColorMapPreset::Terrain] {
            let regular = source.restyled(preset, (0.0, 255.0))?;
            let reversed = regular.with_color_map_direction(ColorMapDirection::Reversed)?;
            let original_palette = regular.palette_rgba();
            let reversed_palette = reversed.palette_rgba();
            assert_ne!(original_palette, reversed_palette);
            for ix in 0..256 {
                let expected = &original_palette[(255 - ix) * 4..(256 - ix) * 4];
                assert_eq!(&reversed_palette[ix * 4..(ix + 1) * 4], expected, "preset={preset}, sample={ix}");
                let color = reversed.legend().color_for_value(ix as f32, None);
                assert_eq!([color.r, color.g, color.b, color.a], expected);
            }
            let restored = reversed.with_color_map_direction(ColorMapDirection::Regular)?;
            assert_eq!(restored.palette_rgba(), original_palette);
            assert_eq!(restored.legend().color_for_value(0.0, None), regular.legend().color_for_value(0.0, None));
            assert_eq!(restored.legend().color_for_value(255.0, None), regular.legend().color_for_value(255.0, None));
            assert!(regular.color_map_direction() == ColorMapDirection::Regular);
        }
        Ok(())
    }

    #[test]
    fn color_map_direction_survives_palette_range_and_unit_snapshots_without_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        std::fs::remove_file(&source.metadata().path)?;
        let reversed = source.with_color_map_direction(ColorMapDirection::Reversed)?;
        let restyled = reversed.restyled(ColorMapPreset::Blues, (-70.0, -30.0))?;
        let raw = restyled.with_unscaling(false)?;
        let physical = raw.with_unscaling(true)?;
        for snapshot in [&reversed, &restyled, &raw, &physical] {
            assert!(snapshot.color_map_direction() == ColorMapDirection::Reversed);
            assert_shared_raster_snapshot(&source, snapshot);
        }
        assert_ne!(reversed.id(), restyled.id());
        assert_ne!(restyled.id(), raw.id());
        assert_ne!(raw.id(), physical.id());
        assert_eq!(reversed.palette(), source.palette());
        assert_eq!(reversed.range(), source.range());
        assert_eq!(reversed.scale(), source.scale());
        assert_eq!(raw.range(), (20.0, 40.0));
        assert_eq!(physical.range(), restyled.range());
        assert_eq!(physical.palette(), ColorMapPreset::Blues);
        assert_eq!(physical.palette_rgba(), restyled.palette_rgba());
        assert_eq!(raw.palette_rgba(), restyled.palette_rgba());
        assert_eq!(raw.legend().total_value_range(), 20.0..=40.0);
        Ok(())
    }

    #[test]
    fn clamp_colors_defaults_on_and_survives_style_and_unit_snapshots_without_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        assert!(source.clamp_colors());
        std::fs::remove_file(&source.metadata().path)?;
        let unclamped = source.with_clamp_colors(false)?;
        let restyled = unclamped.restyled(ColorMapPreset::Blues, (-70.0, -30.0))?;
        let reversed = restyled.with_color_map_direction(ColorMapDirection::Reversed)?;
        let raw = reversed.with_unscaling(false)?;
        let physical = raw.with_unscaling(true)?;
        for snapshot in [&unclamped, &restyled, &reversed, &raw, &physical] {
            assert!(!snapshot.clamp_colors());
            assert_shared_raster_snapshot(&source, snapshot);
        }
        assert_eq!(unclamped.range(), source.range());
        assert_eq!(unclamped.palette_rgba(), source.palette_rgba());
        assert_eq!(raw.range(), (20.0, 40.0));
        assert_eq!(physical.range(), restyled.range());
        assert!(source.clamp_colors(), "Snapshots must not mutate the original style");
        Ok(())
    }

    #[test]
    fn extrusion_averaging_survives_style_and_unit_snapshots_without_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        assert!(!source.is_extrusion_averaged());
        std::fs::remove_file(&source.metadata().path)?;
        let averaged = source.with_extrusion_averaging(true)?;
        let restyled = averaged.restyled(ColorMapPreset::Blues, (-70.0, -30.0))?;
        let reversed = restyled.with_color_map_direction(ColorMapDirection::Reversed)?;
        let unclamped = reversed.with_clamp_colors(false)?;
        let raw = unclamped.with_unscaling(false)?;
        for snapshot in [&averaged, &restyled, &reversed, &unclamped, &raw] {
            assert!(snapshot.is_extrusion_averaged());
            assert_shared_raster_snapshot(&source, snapshot);
        }
        assert_eq!(averaged.range(), source.range());
        assert_eq!(averaged.palette_rgba(), source.palette_rgba());
        assert_eq!(raw.range(), (20.0, 40.0));
        assert!(!source.is_extrusion_averaged(), "Snapshots cannot mutate the original style");
        Ok(())
    }

    #[test]
    fn extrusion_averaging_is_retained_when_extrusion_and_height_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        let averaged = source.with_unscaling(false)?.with_extrusion_averaging(true)?;
        let extruded = averaged.with_extrusion(true, 2.5)?;
        let flat = extruded.with_extrusion(false, 7.0)?;
        let physical = flat.with_unscaling(true)?;
        let unaveraged = physical.with_extrusion_averaging(false)?;
        for snapshot in [&averaged, &extruded, &flat, &physical] {
            assert!(snapshot.is_extrusion_averaged());
        }
        assert!(!unaveraged.is_extrusion_averaged());
        assert!(!unaveraged.is_extruded());
        assert_eq!(unaveraged.extrusion_height(), 7.0);
        assert_eq!(unaveraged.range(), source.range());
        assert_eq!(unaveraged.palette_rgba(), source.palette_rgba());
        assert_shared_raster_snapshot(&source, &unaveraged);
        Ok(())
    }

    #[test]
    fn extrusion_averaging_keeps_raw_numeric_tiles_and_metadata_unchanged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        let averaged = source.with_extrusion_averaging(true)?;
        let tile = Tile { z: 3, x: 3, y: 3 };
        let before = source.numeric_tile(tile, 1)?.context("Missing original tile")?;
        let after = averaged.numeric_tile(tile, 1)?.context("Missing averaged tile")?;
        assert_eq!((before.width, before.height), (after.width, after.height));
        assert!(before.values.iter().zip(&after.values).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert_eq!(averaged.scale(), source.scale());
        assert_eq!(averaged.data_range(), source.data_range());
        assert_shared_raster_snapshot(&source, &averaged);
        Ok(())
    }

    #[test]
    fn clamp_colors_can_be_reenabled_without_changing_palette_or_range() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), None, None)?;
        let unclamped = source.with_clamp_colors(false)?;
        let restored = unclamped.with_clamp_colors(true)?;
        assert!(restored.clamp_colors());
        assert!(!unclamped.clamp_colors());
        assert_eq!(restored.range(), source.range());
        assert_eq!(restored.palette_rgba(), source.palette_rgba());
        Ok(())
    }

    fn assert_shared_raster_snapshot(source: &RasterSource, snapshot: &RasterSource) {
        assert!(Arc::ptr_eq(&source.metadata, &snapshot.metadata));
        assert_eq!(snapshot.metadata().id, source.metadata().id);
        assert_eq!(snapshot.source_json(TILE_TEMPLATE), source.source_json(TILE_TEMPLATE));
        assert_ne!(snapshot.id(), source.id());
    }

    #[test]
    fn color_map_direction_preserves_raw_numeric_tiles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = open_scaled_fixture(dir.path(), Some(-2.0), Some(10.0))?;
        let reversed = source.with_color_map_direction(ColorMapDirection::Reversed)?;
        assert_shared_raster_snapshot(&source, &reversed);
        let tile = Tile { z: 3, x: 3, y: 3 };
        let before = source.numeric_tile(tile, 1)?.context("Missing original tile")?;
        let after = reversed.numeric_tile(tile, 1)?.context("Missing reversed tile")?;
        assert_eq!((before.width, before.height), (after.width, after.height));
        assert!(before.values.iter().zip(&after.values).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert_eq!(reversed.data_range(), source.data_range());
        assert_eq!(reversed.unscaling_enabled(), source.unscaling_enabled());
        Ok(())
    }

    #[test]
    fn palette_and_range_changes_preserve_numeric_tile_identity_and_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mercator.tif");
        super::test_support::write_raster(&path, 3857, 1)?;
        let source = RasterSource::open(&path)?.remove(0);
        let gray = source.restyled(ColorMapPreset::Gray, (0.0, 1000.0))?;
        assert_ne!(source.id(), gray.id());
        assert_eq!(source.metadata().id, gray.metadata().id, "Style snapshots share one data identity");
        let bits = |source: &RasterSource| -> Result<Vec<u32>> {
            Ok(source
                .numeric_tile(Tile { z: 3, x: 3, y: 3 }, 1)?
                .context("Missing tile")?
                .values
                .iter()
                .map(|v| v.to_bits())
                .collect())
        };
        assert_eq!(bits(&source)?, bits(&gray)?, "Raw values must not depend on the legend");
        assert_ne!(source.palette_rgba(), gray.palette_rgba());
        assert!(source.restyled(ColorMapPreset::Gray, (5.0, 5.0)).is_err());
        assert!(source.restyled(ColorMapPreset::Gray, (f32::NAN, 5.0)).is_err());
        assert_eq!(
            source.source_json(TILE_TEMPLATE),
            gray.source_json(TILE_TEMPLATE),
            "Image tile identities must also be style-independent"
        );
        Ok(())
    }

    #[test]
    fn image_tiles_reject_numeric_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("numeric.tif");
        super::test_support::write_raster(&path, 4326, 1)?;
        let source = RasterSource::open(&path)?.remove(0);
        assert!(source.image_tile(Tile { z: 3, x: 3, y: 3 }, 1).is_err());
        Ok(())
    }

    #[test]
    fn missing_and_non_raster_inputs_return_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(RasterSource::open(&dir.path().join("missing.tif")).is_err());
        let path = dir.path().join("not-a-raster.txt");
        std::fs::write(&path, "not raster data")?;
        assert!(RasterSource::open(&path).is_err());
        Ok(())
    }

    #[test]
    fn byte_values_and_palette_entries_stay_valid_across_the_full_data_range() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("byte-values.tif");
        super::test_support::write_byte_raster(&path)?;
        let source = RasterSource::open(&path)?.remove(0);
        let tile = source.numeric_tile(Tile { z: 0, x: 0, y: 0 }, 1)?.context("Missing byte tile")?;
        assert_eq!((tile.width, tile.height), (256, 256));
        let palette = source.palette_rgba();
        assert!(palette.as_chunks::<4>().0.iter().all(|color| color[3] == 255));
        for value in 0..255 {
            assert_eq!(tile.values[128 * 256 + value], value as f32, "Valid byte {value} must not become nodata");
        }
        assert!(tile.values[128 * 256 + 255].is_nan(), "Only the nodata byte should be invalid");
        Ok(())
    }

    #[test]
    fn image_mbtiles_pass_through_unchanged_across_style_snapshots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("image.mbtiles");
        write_red_image_mbtiles(&path)?;
        let source = RasterSource::open(&path)?.remove(0);
        assert!(!source.is_numeric());
        let tile = Tile { z: 0, x: 0, y: 0 };
        let before = source.image_tile(tile, 1)?;
        let image = image::load_from_memory(&before)?.to_rgba8();
        assert_eq!(*image.get_pixel(128, 128), image::Rgba([255, 0, 0, 255]));
        let gray = source.restyled(ColorMapPreset::Gray, (10.0, 100.0))?;
        assert_shared_raster_snapshot(&source, &gray);
        drop(source);
        assert_eq!(gray.image_tile(tile, 1)?, before, "Palette/range edits must not recolor MBTiles");
        Ok(())
    }

    fn write_red_image_mbtiles(path: &Path) -> Result<()> {
        let db = sqlite::Connection::new(path, sqlite::AccessMode::Create)?;
        db.execute_sql_statements(
            "CREATE TABLE metadata (name TEXT, value TEXT);
            INSERT INTO metadata VALUES ('format','png'), ('bounds','-180,-85,180,85'), ('minzoom','0'), ('maxzoom','0');
            CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);",
        )?;
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 0, 0, 255])).write_to(&mut png, image::ImageFormat::Png)?;
        let mut insert = db.prepare_statement("INSERT INTO tiles VALUES (0,0,0,?1) RETURNING zoom_level")?;
        insert.bind_blob(1, png.get_ref())?;
        ensure!(insert.next().is_some(), "Could not create fixture tile: {}", db.last_error());
        drop(insert);
        drop(db);
        Ok(())
    }

    #[test]
    fn optimized_cogs_use_native_tiles_and_synthesize_missing_overviews() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input.tif");
        super::test_support::write_raster(&path, 3857, 1)?;
        let cog_path = dir.path().join("aligned-cog.tif");
        write_aligned_cog(&path, &cog_path)?;
        let source = RasterSource::open(&cog_path)?.remove(0);
        assert_eq!(source.metadata().source_format, LayerSourceType::CloudOptimizedGeoTiff);
        assert_eq!(source.source_json(TILE_TEMPLATE)["minzoom"], 0);
        assert!(!source.metadata().supports_dpi_ratio);
        for (z, x, y) in [(3, 3, 3), (2, 1, 1)] {
            let tile = source.numeric_tile(Tile { z, x, y }, 1)?.context("Missing COG tile")?;
            assert_eq!((tile.width, tile.height), (256, 256));
            assert!(tile.values.iter().any(|value| value.is_finite()));
        }
        Ok(())
    }

    #[test]
    fn cog_viewport_bounds_use_stored_data_bounds_without_changing_tile_coverage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("input.tif");
        super::test_support::write_raster(&path, 3857, 1)?;
        let mut input = test_support::test_dataset(3857, 1)?;
        input.raster.metadata.push(("data_bounds".into(), "[-5,1,-1,5]".into()));
        test_support::save(&path, &input)?;
        let cog_path = directory.path().join("aligned-cog.tif");
        write_aligned_cog(&path, &cog_path)?;
        let source = RasterSource::open(&cog_path)?.remove(0);
        assert!(source.cog_reader().is_some());
        assert_eq!(source.viewport_bounds(), [-5.0, 1.0, -1.0, 5.0]);
        assert_ne!(source.viewport_bounds(), source.metadata().bounds);
        assert_eq!(source.source_json(TILE_TEMPLATE)["bounds"], json!(source.metadata().bounds));
        Ok(())
    }

    #[test]
    fn cog_viewport_bounds_fall_back_to_coverage_without_stored_data_bounds() -> Result<()> {
        let (_directory, sources) = super::test_support::cog_fixture(1)?;
        let source = &sources[0];
        assert!(source.cog_reader().unwrap().cog_metadata().data_bounds.is_none());
        assert_eq!(source.viewport_bounds(), source.metadata().bounds);
        Ok(())
    }

    #[test]
    fn plain_raster_viewport_bounds_use_geographic_bounds() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("input.tif");
        super::test_support::write_raster(&path, 4326, 1)?;
        let source = RasterSource::open(&path)?.remove(0);
        assert!(source.cog_reader().is_none());
        assert_eq!(source.viewport_bounds(), source.metadata().bounds);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod test_support;
