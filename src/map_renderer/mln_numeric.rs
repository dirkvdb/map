use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, ensure};
use mln_rs::glam::{DMat4, DVec3};
use mln_rs::layer::draw::projection::{TileTransform, tile_projection};
use mln_rs::layer::draw::{LendAt, Lent};
use mln_rs::layer::{
    Draws, FrameTile, Layer, LayerStyle, LayerTypeInfo, LayerValues, NoProperties, NoTiles, PrepareCx, PropertyTable, PropertyVisitor, Registry,
    RegistryBuilder, SourceKind, StyleLayerType,
};
use mln_rs::mln_engine::tile::UnwrappedTileID;
use mln_rs::mln_style::constants::EXTENT;
use mln_rs::mln_style::geo::WrapMode;
use mln_rs::mln_style::layer::Layer as StyleLayer;
use mln_rs::mln_webgpu::CustomLayerPass;

use crate::raster_layer::{RasterFrame, RasterLayer};

pub(super) type NumericState = Arc<Mutex<RasterLayer>>;

pub(super) fn registry() -> Result<Arc<Registry>> {
    let mut builder = RegistryBuilder::new();
    mln_rs::mln_builtins::register_builtins(&mut builder)?;
    builder.add_layer_type::<NumericRaster>()?;
    Ok(builder.build())
}

pub(super) fn style_layer(id: &str, state: &NumericState, registry: &Registry) -> StyleLayer {
    let mut style = LayerStyle::<NumericStyle>::new(id.to_owned(), String::new());
    style.extra = Some(state.clone());
    StyleLayer::from_style(Arc::new(style), registry.functions().clone())
}

struct NumericStyle;

impl StyleLayerType for NumericStyle {
    const INFO: LayerTypeInfo = LayerTypeInfo {
        name: "map-numeric-raster",
        source: SourceKind::None,
        from_json: false,
    };
    const PROPERTIES: &'static PropertyTable = &PropertyTable::new(&[], &[]);

    type LayoutProperties = NoProperties;
    type PaintProperties = NoProperties;
    type Extra = Option<NumericState>;

    fn visit_property<V: PropertyVisitor<LayerStyle<Self>>>(_: usize, _: V) -> Option<V::Output> {
        None
    }
}

struct NumericRaster(Option<NumericState>);

impl Layer for NumericRaster {
    type Style = NumericStyle;
    type Input = NoTiles;
    type Tile = ();

    fn new(values: &LayerValues<Self::Style>) -> Self {
        Self(values.style.extra.clone())
    }

    fn prepare(&mut self, _: &mut PrepareCx<'_, '_, Self>, _: &[FrameTile<'_, Self>], out: &mut Draws) {
        out.lend(LendAt::Pass);
    }

    fn lend(&mut self, _: LendAt, lent: Lent<'_>) {
        let Some(state) = &self.0 else { return };
        let parameters = match raster_parameters(&lent) {
            Ok(parameters) => parameters,
            Err(error) => {
                log::error!("Cannot draw mln-rs numeric raster: {error:#}");
                return;
            }
        };
        let size = lent.frame.size();
        let Some(pass) = lent.raw.downcast_mut::<CustomLayerPass>() else { return };
        let started = log::log_enabled!(target: "map::raster_timing", log::Level::Trace).then(Instant::now);
        let Ok(mut raster) = state.lock() else { return };
        let acquired = started.map(|_| Instant::now());
        // Earlier map draws can leave a tile scissor or a fixed 2D viewport depth.
        pass.pass.set_viewport(0.0, 0.0, size.width as f32, size.height as f32, 0.0, 1.0);
        pass.pass.set_scissor_rect(0, 0, size.width, size.height);
        raster.render(&mut pass.pass, &parameters);
        drop(raster);
        if let Some((started, acquired)) = started.zip(acquired) {
            log::trace!(target: "map::raster_timing", "lock_wait_us={} encode_us={}", (acquired - started).as_micros(), acquired.elapsed().as_micros());
        }
    }
}

fn raster_parameters(lent: &Lent<'_>) -> Result<RasterFrame> {
    let pass = lent
        .raw
        .downcast_ref::<CustomLayerPass>()
        .ok_or_else(|| anyhow::anyhow!("Expected a WebGPU render pass"))?;
    ensure!(pass.sample_count == 1, "Expected a single-sampled map pass");
    let view = lent.frame.view();
    let center = view.center(WrapMode::Unwrapped);
    let zoom = view.zoom();
    let size = view.size();
    let projection = tile_projection(&UnwrappedTileID::new(0, 0, 0), lent.frame, TileTransform::NONE);
    // Our surface shader works in normalized Mercator XY, not root-tile units.
    let extent = f64::from(EXTENT);
    let mercator = projection.fallback_matrix * DMat4::from_scale(DVec3::new(extent, extent, 1.0));
    let world = 512.0 * zoom.exp2();
    // For raised geometry, use the same depth mapping as the host's 3D draws.
    let volume = lent.projection.matrix * DMat4::from_scale(DVec3::new(1.0 / world, 1.0 / world, 1.0));
    let globe = view.is_globe();
    Ok(RasterFrame {
        width: f64::from(size.width),
        height: f64::from(size.height),
        latitude: center.latitude(),
        longitude: center.longitude(),
        zoom,
        projection: volume.to_cols_array(),
        mercator_projection: mercator.to_cols_array(),
        globe,
        projection_transition: f64::from(projection.ubo().projection_transition),
        globe_projection: if globe { projection.main_matrix } else { mercator }.to_cols_array(),
        globe_clipping_plane: if globe { projection.clipping_plane.to_array() } else { [0.0; 4] },
        depth_offset: 0.0,
        color_format: pass.color_format,
        depth_format: pass.depth_stencil_format,
        // The overlay is appended to the style. Flat draws follow painter's order.
        depth_test: false,
    })
}
