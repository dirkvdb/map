use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use geo::Tile;
use mln_rs::mln_engine::storage::resource::Kind;
use mln_rs::mln_engine::storage::response::Reason;
use mln_rs::mln_engine::storage::{ResourceError, Response};
use mln_rs::{ResourceProvider, ResourceRequest, Runtime};
use serde_json::Value;

use crate::raster_source::RasterSource;

const SCHEME: &str = "map-raster://";
type ActiveSource = Arc<Mutex<Option<Arc<RasterOverlay>>>>;

#[derive(Default)]
pub(super) struct RasterResources(ActiveSource);

impl RasterResources {
    pub(super) fn install(&self, runtime: &Runtime) -> Result<()> {
        let (jobs, receiver) = async_channel::bounded(256);
        let active = self.0.clone();
        std::thread::Builder::new().name("mln-raster-tiles".into()).spawn(move || {
            while let Ok(request) = receiver.recv_blocking() {
                serve_tile(&active, request);
            }
        })?;
        runtime.set_resource_provider(TileProvider { jobs })?.wait()?;
        Ok(())
    }

    pub(super) fn set(&self, overlay: Option<Arc<RasterOverlay>>) -> Result<()> {
        *self.0.lock().map_err(|_| anyhow::anyhow!("Raster resource lock poisoned"))? = overlay;
        Ok(())
    }
}

struct TileProvider {
    jobs: async_channel::Sender<ResourceRequest>,
}

impl ResourceProvider for TileProvider {
    fn serves(&self, kind: Kind, url: &str) -> bool {
        kind == Kind::Tile && url.starts_with(SCHEME)
    }

    fn request(&self, request: ResourceRequest) {
        if let Err(error) = self.jobs.try_send(request) {
            let _ = error.into_inner().respond(tile_error("Raster tile queue is full or stopped"));
        }
    }
}

fn serve_tile(active: &ActiveSource, request: ResourceRequest) {
    if request.is_cancelled() {
        return;
    }
    let overlay = active.lock().ok().and_then(|entry| entry.clone());
    let reply = match overlay.filter(|overlay| request.resource().url.starts_with(&overlay.prefix)) {
        Some(overlay) => match overlay.tile(&request) {
            Ok(bytes) => tile_response(bytes),
            Err(error) => {
                overlay.source.report_tile_error(&error);
                tile_error(format!("{error:#}"))
            }
        },
        None => tile_response(Vec::new()),
    };
    let _ = request.respond(reply);
}

fn tile_response(data: Vec<u8>) -> Response {
    if data.is_empty() {
        Response {
            no_content: true,
            ..Default::default()
        }
    } else {
        Response {
            data: Some(Arc::new(data)),
            ..Default::default()
        }
    }
}

fn tile_error(message: impl Into<String>) -> Response {
    Response {
        error: Some(Box::new(ResourceError::new(Reason::Other, message))),
        ..Default::default()
    }
}

pub(super) struct RasterOverlay {
    source: Arc<RasterSource>,
    dpi: u8,
    prefix: String,
}

impl RasterOverlay {
    pub(super) fn new(source: Arc<RasterSource>, dpi: u8, revision: u64) -> Self {
        let dpi = if source.metadata().supports_dpi_ratio { dpi } else { 1 };
        Self {
            source,
            dpi,
            prefix: format!("{SCHEME}{revision}/"),
        }
    }

    pub(super) fn source_json(&self) -> Value {
        self.source.source_json(&format!("{}{{z}}/{{x}}/{{y}}.png", self.prefix))
    }

    fn tile(&self, request: &ResourceRequest) -> Result<Vec<u8>> {
        let address = request.resource().tile_data.as_ref().context("Missing raster tile coordinates")?;
        let tile = Tile {
            z: i32::from(address.z),
            x: address.x,
            y: address.y,
        };
        self.source.image_tile(tile, self.dpi)
    }
}
