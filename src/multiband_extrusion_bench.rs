//! Manual GPU timing for animated multiband extrusion on a real dataset, at 4K
//! with a 60° pitched camera.
//!
//! `MAP_BENCH_RASTER=/path/to/multiband.tif cargo test --release multiband_extrusion_bench -- --ignored --nocapture`
//!
//! Optional: `MAP_BENCH_ZOOM` (default 3), `MAP_BENCH_HEIGHT` (style height, default 10)
//! and `MAP_BENCH_PNG=/tmp/prefix` to save paused snapshots for image comparisons.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use mln_rs::glam::{DMat4, DVec3};

use super::*;
use crate::raster_tiles::test_support::device;

const LOGICAL: [f64; 2] = [1920.0, 1080.0];
const PIXEL_RATIO: f32 = 2.0;
const FRAMES: usize = 40;

#[test]
#[ignore = "cargo test --release cached_window_planning_bench -- --ignored --nocapture"]
fn cached_window_planning_bench() -> Result<()> {
    let (_directory, bands) = tiles::cog_fixture(43)?;
    let (device, queue) = device()?;
    let mut layer = MultibandLayer::new(device, queue)?;
    let request = tests::request(&bands, 0.25, 1);
    layer.set_playback(request.clone(), 1.0);
    let visible: Vec<_> = (0..64)
        .map(|i| VisibleTile {
            z: 3,
            x: i % 8,
            y: (i / 8) as i32,
        })
        .collect();
    let visible = layer.update_coverage(visible, Instant::now());
    for &tile in &layer.coverage {
        for start in [0, layer.window_size] {
            layer.cache.insert(WindowKey { tile, start }, CachedWindow { texture: None, used: 0 });
        }
    }
    let mut times = Vec::new();
    for _ in 0..31 {
        let start = Instant::now();
        for _ in 0..200 {
            layer.frame += 1;
            layer.plan_windows(std::hint::black_box(0.75));
            layer.schedule_windows(&request, &visible);
        }
        times.push(start.elapsed() / 200);
    }
    assert_eq!(layer.requests, 0);
    times.sort();
    eprintln!("64 cached tiles, window planning: median {:?}, p90 {:?}", times[15], times[27]);
    Ok(())
}

fn bench_window(present: usize) -> Vec<Option<crate::raster_source::NumericTile>> {
    let values: Vec<_> = (0..256 * 256).map(|i| if i % 10 == 0 { f32::NAN } else { (i % 256) as f32 }).collect();
    (0..DEFAULT_WINDOW)
        .map(|band| {
            (band < present).then(|| crate::raster_source::NumericTile {
                width: 256,
                height: 256,
                values: values.clone(),
            })
        })
        .collect()
}

#[test]
#[ignore = "cargo test --release multiband_window_bench -- --ignored --nocapture"]
fn multiband_window_bench() -> Result<()> {
    let (device, queue) = device()?;
    for present in [20, 10, 1] {
        let mut times = Vec::new();
        for _ in 0..55 {
            let data = bench_window(present);
            let start = Instant::now();
            let texture = tiles::upload_window(&device, &queue, data, 256)?;
            queue.submit([]);
            device.poll(wgpu::PollType::wait_indefinitely())?;
            times.push(start.elapsed());
            drop(texture);
        }
        times[5..].sort();
        eprintln!("{present} bands: median {:?}, p90 {:?}", times[30], times[50]);
    }
    bench_interpolation(device, queue)
}

fn bench_interpolation(device: wgpu::Device, queue: wgpu::Queue) -> Result<()> {
    let mut layer = MultibandLayer::new(device.clone(), queue.clone())?;
    layer.prepare_pipeline(&crate::raster_tiles::test_support::parameters(0.0));
    let pipeline = layer.pipeline.as_mut().unwrap();
    pipeline.update_palette(&queue, (ColorMapPreset::Gray, ColorMapDirection::Regular));
    let window = tiles::upload_window(&device, &queue, bench_window(20), 256)?;
    let draw = pipeline.draw_tile(&device, [None; 3], [window.as_ref(); 3]);
    let mut data = DrawUniform {
        matrix: [[2.0, 0.0, 0.0, 0.0], [0.0, -2.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [-1.0, 1.0, 0.0, 1.0]],
        scale: [1.0, 0.0],
        next_scale: [1.0, 0.0],
        range: [0.0, 255.0],
        next_range: [0.0, 255.0],
        parameters: [0.5, 1.0, 3840.0, 0.0],
        ..DrawUniform::zeroed()
    };
    let view = target(&device, wgpu::TextureFormat::Rgba8Unorm).create_view(&Default::default());
    let mut times = Vec::new();
    for i in 0..110 {
        let start = Instant::now();
        data.layers = [i % 20, (i + 1) % 20, 1, 0];
        queue.write_buffer(&draw.uniform, 0, bytemuck::bytes_of(&data));
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: Default::default(),
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline.pipeline);
        pass.set_bind_group(0, &draw.bindings, &[]);
        pass.draw(0..6, 0..1);
        drop(pass);
        queue.submit([encoder.finish()]);
        device.poll(wgpu::PollType::wait_indefinitely())?;
        times.push(start.elapsed());
    }
    times[10..].sort();
    eprintln!("4K interpolation: median {:?}, p90 {:?}", times[60], times[100]);
    Ok(())
}

/// MapLibre's camera: world pixels in X/Y and meters in Z to WebGPU clip space.
fn camera_frame(latitude: f64, longitude: f64, zoom: f64, pitch: f64, bearing: f64) -> RasterFrame {
    let [width, height] = LOGICAL;
    let world = 512.0 * zoom.exp2();
    let center_x = (longitude + 180.0) / 360.0 * world;
    let sin_latitude = latitude.to_radians().sin();
    let center_y = (0.5 - ((1.0 + sin_latitude) / (1.0 - sin_latitude)).ln() / (4.0 * std::f64::consts::PI)) * world;
    let fov = 0.6435_f64;
    let distance = 0.5 / (fov / 2.0).tan() * height;
    let pixels_per_meter = world / (std::f64::consts::TAU * 6_378_137.0 * latitude.to_radians().cos());
    let matrix = perspective(fov, width / height, height / 50.0, distance * 20.0)
        * DMat4::from_scale(DVec3::new(1.0, -1.0, 1.0))
        * DMat4::from_translation(DVec3::new(0.0, 0.0, -distance))
        * DMat4::from_rotation_x(pitch.to_radians())
        * DMat4::from_rotation_z(bearing.to_radians())
        * DMat4::from_translation(DVec3::new(-center_x, -center_y, 0.0))
        * DMat4::from_scale(DVec3::new(1.0, 1.0, pixels_per_meter));
    RasterFrame {
        width,
        height,
        latitude,
        longitude,
        zoom,
        projection: matrix.to_cols_array(),
        mercator_projection: (matrix * DMat4::from_scale(DVec3::new(world, world, 1.0))).to_cols_array(),
        globe: false,
        projection_transition: 0.0,
        globe_projection: [0.0; 16],
        globe_clipping_plane: [0.0; 4],
        depth_offset: 0.0,
        color_format: wgpu::TextureFormat::Rgba8Unorm,
        depth_format: Some(wgpu::TextureFormat::Depth24PlusStencil8),
        depth_test: false,
    }
}

/// Right-handed perspective with WebGPU's zero-to-one clip depth.
fn perspective(fov: f64, aspect: f64, near: f64, far: f64) -> DMat4 {
    let focal = 1.0 / (fov / 2.0).tan();
    let depth = far / (near - far);
    DMat4::from_cols_array(&[
        focal / aspect,
        0.0,
        0.0,
        0.0,
        0.0,
        focal,
        0.0,
        0.0,
        0.0,
        0.0,
        depth,
        -1.0,
        0.0,
        0.0,
        near * depth,
        0.0,
    ])
}

fn target(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Extrusion benchmark target"),
        size: wgpu::Extent3d {
            width: (LOGICAL[0] * f64::from(PIXEL_RATIO)) as u32,
            height: (LOGICAL[1] * f64::from(PIXEL_RATIO)) as u32,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        texture_binding_view_dimension: None,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

struct Bench {
    layer: MultibandLayer,
    parameters: RasterFrame,
    color_texture: wgpu::Texture,
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    bands: Vec<Arc<RasterSource>>,
    style: PlaybackStyle,
}

impl Bench {
    fn new(bands: Vec<Arc<RasterSource>>, zoom: f64, height: f32) -> Result<Self> {
        let (device, queue) = device()?;
        let parameters = camera_frame(20.76, -135.84, zoom, 60.0, 0.0);
        let color_texture = target(&device, parameters.color_format);
        Ok(Self {
            color: color_texture.create_view(&Default::default()),
            depth: target(&device, wgpu::TextureFormat::Depth24PlusStencil8).create_view(&Default::default()),
            layer: MultibandLayer::new(device, queue)?,
            parameters,
            color_texture,
            bands,
            style: PlaybackStyle::default().with_extrusion(true, height),
        })
    }

    fn set(&mut self, position: f64, revision: u64, playing: bool) {
        let request = PlaybackRequest::new(self.bands.clone(), position, revision, playing, 0.01, true).with_style(self.style);
        self.layer.set_playback(request, 1.0);
    }

    fn paint(&mut self) -> Result<Duration> {
        let started = Instant::now();
        let layer = &mut self.layer;
        let mut encoder = layer.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.color,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            layer.render_scaled(&mut pass, &self.parameters, PIXEL_RATIO);
        }
        let submission = layer.queue.submit([encoder.finish()]).context("Could not submit benchmark frame")?;
        layer
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(30)),
            })
            .context("Benchmark frame did not finish")?;
        Ok(started.elapsed())
    }

    fn load(&mut self) -> Result<()> {
        self.set(125.0, 1, false);
        let deadline = Instant::now() + Duration::from_secs(120);
        while self.layer.is_loading() || self.layer.coverage.is_empty() {
            anyhow::ensure!(Instant::now() < deadline, "Benchmark tiles did not load");
            self.paint()?;
            self.layer.poll_tiles();
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Sorted frame times while slowly interpolating within one loaded window.
    fn time_playback(&mut self) -> Result<Vec<Duration>> {
        self.set(125.2, 2, true);
        for _ in 0..3 {
            self.paint()?;
        }
        let mut times: Vec<_> = (0..FRAMES).map(|_| self.paint()).collect::<Result<_>>()?;
        times.sort();
        Ok(times)
    }

    /// Paused snapshots are deterministic, for comparing images across shader changes.
    fn save_snapshots(&mut self, prefix: &str) -> Result<()> {
        for (revision, position) in [(3, 125.0), (4, 125.5)] {
            self.set(position, revision, false);
            // Let the seek's band fade finish, independent of how long timing took.
            let settled = Instant::now() + Duration::from_millis(500);
            while Instant::now() < settled {
                self.paint()?;
            }
            let device = &self.layer.device;
            let image = crate::gpu_test_readback::GpuReadback::new(device).read(&self.color_texture, device, &self.layer.queue)?;
            image.save(format!("{prefix}-{position}.png"))?;
        }
        Ok(())
    }
}

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

#[test]
#[ignore = "manual benchmark; set MAP_BENCH_RASTER to a multiband raster"]
fn multiband_extrusion_bench() -> Result<()> {
    let path = std::env::var("MAP_BENCH_RASTER").context("Set MAP_BENCH_RASTER")?;
    let bands = RasterSource::open(std::path::Path::new(&path))?;
    let (zoom, height) = (env_or("MAP_BENCH_ZOOM", 3.0), env_or("MAP_BENCH_HEIGHT", 10.0));
    let mut bench = Bench::new(bands, zoom, height)?;
    bench.load()?;
    let times = bench.time_playback()?;
    let milliseconds = |index: usize| times[index].as_secs_f64() * 1e3;
    println!(
        "{}: zoom {zoom}, height {height}, {} tiles: median {:.1} ms, min {:.1} ms, max {:.1} ms",
        bench.layer.device.adapter_info().name,
        bench.layer.draws.len(),
        milliseconds(FRAMES / 2),
        milliseconds(0),
        milliseconds(FRAMES - 1)
    );
    if let Ok(prefix) = std::env::var("MAP_BENCH_PNG") {
        bench.save_snapshots(&prefix)?;
    }
    Ok(())
}
