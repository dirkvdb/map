#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod appearance;
mod background;
mod bundled_themes;
mod config;
mod dataset_properties;
mod feature_info;
#[cfg(test)]
mod gpu_test_readback;
mod log_output;
mod map_camera;
mod map_renderer;
mod map_view;
mod multiband_layer;
mod pixel_info;
mod raster_composite;
mod raster_extrusion_animation;
#[cfg(test)]
mod raster_fixture;
mod raster_layer;
mod raster_panel;
mod raster_playback;
mod raster_projection;
mod raster_source;
mod raster_tiles;
mod recent_files;
mod recent_files_picker;
mod settings;
mod shortcuts;
mod vector_source;

use std::path::{Path, PathBuf};

use anyhow::Context as _;

use gpui_kit::component::TitleBar;
use gpui_kit::{App, AppContext, Bounds, QuitMode, Window, WindowBounds, WindowOptions, px, size};

gpui_kit::actions!(app, [Quit]);

// env_logger matches target prefixes, so exclude third-party crates whose
// names start with an allowed crate name (notably geo_types, geojson and geos).
const DEFAULT_LOG_FILTER: &str = "off,map=info,geo=info,inf=warn,tiler=warn,mln_=warn,geo_types=off,geojson=off,geos=off";

fn main() -> anyhow::Result<()> {
    logging_builder()
        .parse_env(env_logger::Env::default().default_filter_or(DEFAULT_LOG_FILTER))
        .init();
    log_panics();

    let startup = startup_input(std::env::args_os().skip(1).map(PathBuf::from))?;

    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        if let Err(error) = init_actions(cx).and_then(|()| map_view::init(cx)) {
            log::error!("Failed to initialize keyboard shortcuts: {error:#}");
            cx.quit();
            return;
        }
        appearance::init(cx);

        create_main_window(startup, cx);
    });
    Ok(())
}

fn logging_builder() -> env_logger::Builder {
    let mut builder = env_logger::Builder::new();
    builder
        .format_timestamp_millis()
        .write_style(env_logger::WriteStyle::Never)
        .target(env_logger::Target::Pipe(Box::new(log_output::LogWriter)));
    builder
}

/// Windows GUI builds have no visible stderr; show panics (e.g. a stopped map
/// worker) in the log panel too.
fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        log::error!("Thread '{}' panicked: {info}", thread.name().unwrap_or("<unnamed>"));
        default_hook(info);
    }));
}

fn init_actions(cx: &mut App) -> anyhow::Result<()> {
    cx.bind_keys([shortcuts::key_binding("secondary-q", Quit, None, cx)?]);
    cx.on_action(|_: &Quit, cx| cx.quit());
    Ok(())
}

enum StartupInput {
    Paths(Vec<PathBuf>),
    Diff(Vec<std::sync::Arc<raster_source::RasterSource>>),
}

fn startup_input(args: impl IntoIterator<Item = PathBuf>) -> anyhow::Result<StartupInput> {
    let mut args = args.into_iter().peekable();
    if !args.peek().is_some_and(|arg| arg.as_os_str() == "diff") {
        return Ok(StartupInput::Paths(command_line_paths(args)));
    }
    args.next();
    let (Some(first), Some(second), None) = (args.next(), args.next(), args.next()) else {
        anyhow::bail!("Usage: map diff FIRST SECOND");
    };
    let [first, second] = [first, second].map(resolve_file_url);
    let source =
        raster_source::RasterSource::open_diff(&first, &second).with_context(|| format!("Could not compute {} minus {}", first.display(), second.display()))?;
    Ok(StartupInput::Diff(source))
}

fn resolve_file_url(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if !text.split_once("://").is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file")) {
        return path;
    }
    // Keep unconvertible URLs on the normal open-error path.
    url::Url::parse(text).ok().and_then(|url| url.to_file_path().ok()).unwrap_or(path)
}

fn command_line_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths.into_iter().map(resolve_file_url) {
        if !path.is_dir() {
            files.push(path);
            continue;
        }
        match directory_source_paths(&path) {
            Ok(paths) => files.extend(paths),
            Err(error) => log::error!("Could not open source directory: {error:#}"),
        }
    }
    files
}

fn directory_source_paths(directory: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(directory).with_context(|| format!("Could not read {}", directory.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.with_context(|| format!("Could not read an entry in {}", directory.display()))?.path();
        if path.is_file() && is_source_dataset(&path) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn is_source_dataset(path: &Path) -> bool {
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dbf") || ext.eq_ignore_ascii_case("shx"))
    {
        return false;
    }
    let Some(filename) = path.to_str() else {
        return false;
    };
    use terrio::{
        formats::VectorDriver,
        tiles::{TileArchive, TileFormat},
    };
    if matches!(VectorDriver::for_extension(filename), Some(VectorDriver::MBTiles | VectorDriver::PMTiles)) {
        return TileArchive::open(filename).is_ok_and(|archive| matches!(archive.format(), TileFormat::Mvt | TileFormat::Png | TileFormat::Jpeg));
    }
    terrio::open_raster_lazy(filename).is_ok() || terrio::list_layers(filename).is_ok_and(|layers| !layers.is_empty())
}

fn create_main_window(startup: StartupInput, cx: &mut App) {
    let window_bounds = Bounds::centered(None, size(px(1200.), px(760.)), cx);
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(window_bounds)),
        // Platform window constraints are physical geometry, not UI spacing.
        window_min_size: Some(size(px(640.), px(400.))),
        ..TitleBar::window_options()
    };

    let opening = gpui_kit::open_window(window_options, cx, move |window, cx| {
        follow_system_appearance(window, cx);
        window.set_window_title("Map");
        cx.new(|cx| {
            let view = map_view::MapView::new(window, cx);
            view.open_startup(startup, window, cx);
            view
        })
    });
    cx.spawn(async move |cx| {
        let result = opening.await;
        cx.update(|cx| match result {
            Ok(_) => {
                cx.set_quit_mode(QuitMode::LastWindowClosed);
                cx.activate(true);
            }
            Err(error) => {
                log::error!("Failed to open window: {error:#}");
                cx.quit();
            }
        });
    })
    .detach();
}

fn follow_system_appearance(window: &mut Window, cx: &mut App) {
    appearance::apply(window, cx);
    window.observe_window_appearance(appearance::sync_system).detach();
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;
    use gpui_kit::component::{ActiveTheme, Theme, ThemeMode};
    use log::{Level, Log as _};

    use super::*;

    #[test]
    fn diff_requires_exactly_two_operands_before_opening_files() {
        for args in ["diff", "diff a", "diff a b c", "diff a b c d"] {
            let error = startup_input(args.split_whitespace().map(PathBuf::from)).err().unwrap();
            assert_eq!(error.to_string(), "Usage: map diff FIRST SECOND");
        }
    }

    #[test]
    fn only_a_leading_literal_diff_is_a_command() {
        let paths = ["./diff", "diff", "second.tif"].map(PathBuf::from);
        assert!(matches!(startup_input(paths.clone()), Ok(StartupInput::Paths(files)) if files == paths));
    }

    #[test]
    fn startup_resolves_file_urls_before_expanding_directories() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let raster = directory.path().join("raster space #%.tif");
        crate::raster_source::test_support::write_raster(&raster, 4326, 1)?;
        let urls = [raster.as_path(), directory.path()].map(|path| PathBuf::from(url::Url::from_file_path(path).unwrap().as_str()));

        assert!(matches!(startup_input(urls), Ok(StartupInput::Paths(files)) if files == [raster.clone(), raster]));
        Ok(())
    }

    #[test]
    fn diff_steps_through_multiband_inputs_with_a_fixed_reference() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let single = directory.path().join("single.tif");
        let multi = directory.path().join("multi band.tif");
        crate::raster_source::test_support::write_raster(&single, 4326, 1)?;
        crate::raster_source::test_support::write_raster(&multi, 4326, 2)?;
        let multi_url = PathBuf::from(url::Url::from_file_path(multi).unwrap().as_str());
        for (first, second) in [(&single, &multi_url), (&multi_url, &single)] {
            let StartupInput::Diff(bands) = startup_input([PathBuf::from("diff"), first.clone(), second.clone()])? else {
                panic!("expected a diff dataset");
            };
            assert_eq!(bands.len(), 2);
            assert_ne!(bands[0].metadata().id, bands[1].metadata().id);
            assert_eq!(bands[1].metadata().band_nr, Some(if first == &multi_url { 2 } else { 1 }));
            assert_eq!(
                bands[1].diff.as_ref().unwrap().metadata().band_nr,
                Some(if second == &multi_url { 2 } else { 1 })
            );
        }
        Ok(())
    }

    #[test]
    fn command_line_directories_add_supported_files_in_sorted_order_without_recursing() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let raster = directory.path().join("a-raster.TIF");
        crate::raster_source::test_support::write_raster(&raster, 4326, 1)?;
        let vector = directory.path().join("b-vector.geojson");
        std::fs::write(&vector, r#"{"type":"FeatureCollection","features":[]}"#)?;
        std::fs::write(directory.path().join("notes.txt"), "Not a dataset")?;
        std::fs::create_dir(directory.path().join("nested"))?;
        crate::raster_source::test_support::write_raster(&directory.path().join("nested/hidden.tif"), 4326, 1)?;
        std::fs::create_dir(directory.path().join("looks-like-a-file.tif"))?;

        assert_eq!(command_line_paths([directory.path().to_path_buf()]), [raster, vector]);
        Ok(())
    }

    #[test]
    fn command_line_paths_preserve_explicit_files_and_expand_multiple_directories_in_place() -> anyhow::Result<()> {
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let first_raster = first.path().join("first.tif");
        let second_raster = second.path().join("second.tif");
        for path in [&first_raster, &second_raster] {
            crate::raster_source::test_support::write_raster(path, 4326, 1)?;
        }
        let explicit = first.path().join("explicit.unknown");
        let missing = first.path().join("missing.tif");
        std::fs::write(&explicit, "Explicit inputs still go through the normal loader")?;
        let paths = command_line_paths([explicit.clone(), first.path().to_path_buf(), missing.clone(), second.path().to_path_buf()]);
        assert_eq!(paths, [explicit, first_raster, missing, second_raster]);
        Ok(())
    }

    #[test]
    fn command_line_directories_ignore_empty_and_unsupported_only_directories() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        assert!(command_line_paths([directory.path().to_path_buf()]).is_empty());
        std::fs::write(directory.path().join("notes.txt"), "Not a dataset")?;
        assert!(command_line_paths([directory.path().to_path_buf()]).is_empty());
        assert!(command_line_paths([]).is_empty());
        Ok(())
    }

    #[test]
    fn command_line_directories_detect_content_without_requiring_a_known_extension() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("raster.unusual");
        crate::raster_source::test_support::write_raster(&path, 4326, 1)?;
        assert_eq!(command_line_paths([directory.path().to_path_buf()]), std::slice::from_ref(&path));
        assert_eq!(crate::raster_source::RasterSource::open(&path)?.len(), 1);
        Ok(())
    }

    #[test]
    fn command_line_directories_include_csv_sources_but_not_shapefile_sidecars() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let shapefile = directory.path().join("shape.shp");
        let mut layer = terrio::Layer::new("shape").with_epsg(4326).with_geom_type(terrio::GeometryType::Point);
        layer.add_feature(Some(terrio::Geometry::point(4., 51.)), &[])?;
        terrio::write_vector(&[layer], shapefile.to_str().unwrap(), &Default::default())?;
        let csv = directory.path().join("points.csv");
        std::fs::write(&csv, "lat,lon,value\n51,4,12\n")?;
        assert_eq!(command_line_paths([directory.path().to_path_buf()]), [csv, shapefile]);
        Ok(())
    }

    #[test]
    fn directory_read_errors_include_the_requested_path() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let error = directory_source_paths(&missing).unwrap_err();
        assert!(error.to_string().contains(&missing.display().to_string()));
    }

    #[test]
    fn console_logging_defaults_to_info_for_map_and_geo_and_warn_for_infra_and_maplibre() {
        let logger = logging_builder().parse_filters(DEFAULT_LOG_FILTER).build();
        for (target, max_level) in [
            ("map", Level::Info),
            ("map::map_renderer", Level::Info),
            ("map::vector_load", Level::Info),
            ("geo", Level::Info),
            ("geo::raster", Level::Info),
            ("inf", Level::Warn),
            ("tiler::tileio", Level::Warn),
            ("mln_engine::render", Level::Warn),
            ("mln_style", Level::Warn),
        ] {
            for level in [Level::Error, Level::Warn, Level::Info, Level::Debug, Level::Trace] {
                let metadata = log::Metadata::builder().target(target).level(level).build();
                assert_eq!(logger.enabled(&metadata), level <= max_level, "Unexpected default for {target} at {level}");
            }
        }
    }

    #[test]
    fn console_logging_silences_other_crates_by_default_including_prefix_collisions() {
        let logger = logging_builder().parse_filters(DEFAULT_LOG_FILTER).build();
        for target in [
            "geojson",
            "geo_types",
            "geos",
            "geos_sys",
            "wgpu_core",
            "gpui",
            "image",
            "reqwest",
            "raster_tile",
            "sqlite",
        ] {
            let metadata = log::Metadata::builder().target(target).level(Level::Error).build();
            assert!(!logger.enabled(&metadata), "Other crates must be off by default: {target}");
        }
    }

    #[test]
    fn console_logging_off_override_disables_map_and_infra_too() {
        let logger = logging_builder().parse_filters("off").build();
        for target in ["map", "geo", "inf", "raster_tile", "sqlite", "tiler", "mln_engine"] {
            let metadata = log::Metadata::builder().target(target).level(Level::Error).build();
            assert!(!logger.enabled(&metadata), "The off override must disable {target}");
        }
    }

    #[test]
    fn console_logging_accepts_module_filters_and_can_be_disabled() {
        let logger = logging_builder().parse_filters("off,map=debug,mln_engine=trace").build();
        for (target, level, enabled) in [
            ("map::map_renderer", Level::Debug, true),
            ("map::map_renderer", Level::Trace, false),
            ("mln_engine::render", Level::Trace, true),
            ("wgpu_core", Level::Error, false),
        ] {
            let metadata = log::Metadata::builder().target(target).level(level).build();
            assert_eq!(logger.enabled(&metadata), enabled, "Unexpected filter for {target} at {level}");
        }
    }

    #[gpui_kit::test]
    fn controls_start_with_the_system_appearance(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            appearance::setup_test(None, cx);
            Theme::change(ThemeMode::Dark, None, cx);
        });
        cx.add_window(|window, cx| {
            follow_system_appearance(window, cx);
            assert_eq!(cx.theme().mode, ThemeMode::from(window.appearance()));
            gpui_kit::Empty
        });
    }
}
