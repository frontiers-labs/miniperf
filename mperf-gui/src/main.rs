mod allocations;
mod charts;
mod gallery;
mod memory;
mod model;
mod profile;
mod profile_analysis;
mod recent;
mod regions;
mod roofline;
mod shell;
mod snapshot;
mod source;
mod sql;
mod ui;

use std::{borrow::Cow, path::PathBuf};

use anyhow::Result;
use clap::Parser;
use gpui::{
    App, Application, AssetSource, Bounds, SharedString, TitlebarOptions, WindowBounds, point,
    prelude::*, px, size,
};

#[derive(Parser)]
#[command(about = "GPU-accelerated viewer for mperf result directories")]
struct Cli {
    /// Directory containing info.json and perf.db.
    result_directory: Option<PathBuf>,

    /// Open a recorded source file on startup.
    #[arg(long, requires = "result_directory", conflicts_with_all = ["gallery", "tour"])]
    source_file: Option<PathBuf>,

    /// Open the widget gallery (design reference for the UI kit).
    #[arg(long)]
    gallery: bool,

    /// Open the recording, visit every tab, then exit. Reports what the window
    /// showed and fails if it could not show it.
    #[arg(long)]
    tour: bool,

    /// Wait for a newline after each rendered view so a capture driver can
    /// inspect the real window before the tour advances.
    #[arg(long, requires = "tour", hide = true)]
    tour_step: bool,

    /// Print physical DWARF type layouts from a local object as JSON.
    #[arg(long, conflicts_with_all = ["result_directory", "gallery", "tour"])]
    inspect_types: Option<PathBuf>,
}

struct MperfAssets;

static STATIC_ASSETS: &[(&str, &[u8])] = &[
    (
        "icons/arrow-down.svg",
        include_bytes!("../assets/icons/arrow-down.svg"),
    ),
    (
        "icons/arrow-up.svg",
        include_bytes!("../assets/icons/arrow-up.svg"),
    ),
    (
        "icons/arrow-up-down.svg",
        include_bytes!("../assets/icons/arrow-up-down.svg"),
    ),
    (
        "icons/boxes.svg",
        include_bytes!("../assets/icons/boxes.svg"),
    ),
    (
        "icons/chart-no-axes-column-increasing.svg",
        include_bytes!("../assets/icons/chart-no-axes-column-increasing.svg"),
    ),
    (
        "icons/chart-line.svg",
        include_bytes!("../assets/icons/chart-line.svg"),
    ),
    ("icons/file.svg", include_bytes!("../assets/icons/file.svg")),
    (
        "icons/folder.svg",
        include_bytes!("../assets/icons/folder.svg"),
    ),
    (
        "icons/panel-left.svg",
        include_bytes!("../assets/icons/panel-left.svg"),
    ),
    (
        "icons/rotate-ccw.svg",
        include_bytes!("../assets/icons/rotate-ccw.svg"),
    ),
    (
        "icons/zoom-in.svg",
        include_bytes!("../assets/icons/zoom-in.svg"),
    ),
    (
        "icons/zoom-out.svg",
        include_bytes!("../assets/icons/zoom-out.svg"),
    ),
    (
        "icons/move-left.svg",
        include_bytes!("../assets/icons/move-left.svg"),
    ),
    (
        "icons/move-right.svg",
        include_bytes!("../assets/icons/move-right.svg"),
    ),
    (
        "icons/file-code.svg",
        include_bytes!("../assets/icons/file-code.svg"),
    ),
    (
        "fonts/geist-variable.ttf",
        include_bytes!("../assets/fonts/geist-variable.ttf"),
    ),
    (
        "icons/arrow-left.svg",
        include_bytes!("../assets/icons/arrow-left.svg"),
    ),
    (
        "icons/arrow-right.svg",
        include_bytes!("../assets/icons/arrow-right.svg"),
    ),
    (
        "icons/check.svg",
        include_bytes!("../assets/icons/check.svg"),
    ),
    (
        "icons/chevron-down.svg",
        include_bytes!("../assets/icons/chevron-down.svg"),
    ),
    (
        "icons/chevron-left.svg",
        include_bytes!("../assets/icons/chevron-left.svg"),
    ),
    (
        "icons/chevron-right.svg",
        include_bytes!("../assets/icons/chevron-right.svg"),
    ),
    (
        "icons/chevron-up.svg",
        include_bytes!("../assets/icons/chevron-up.svg"),
    ),
    (
        "icons/chevrons-up-down.svg",
        include_bytes!("../assets/icons/chevrons-up-down.svg"),
    ),
    (
        "icons/circle-dot.svg",
        include_bytes!("../assets/icons/circle-dot.svg"),
    ),
    (
        "icons/circle.svg",
        include_bytes!("../assets/icons/circle.svg"),
    ),
    (
        "icons/clock.svg",
        include_bytes!("../assets/icons/clock.svg"),
    ),
    (
        "icons/command.svg",
        include_bytes!("../assets/icons/command.svg"),
    ),
    ("icons/cpu.svg", include_bytes!("../assets/icons/cpu.svg")),
    (
        "icons/ellipsis.svg",
        include_bytes!("../assets/icons/ellipsis.svg"),
    ),
    (
        "icons/file-code-2.svg",
        include_bytes!("../assets/icons/file-code-2.svg"),
    ),
    (
        "icons/flame.svg",
        include_bytes!("../assets/icons/flame.svg"),
    ),
    (
        "icons/folder-open.svg",
        include_bytes!("../assets/icons/folder-open.svg"),
    ),
    (
        "icons/gauge.svg",
        include_bytes!("../assets/icons/gauge.svg"),
    ),
    (
        "icons/git-fork.svg",
        include_bytes!("../assets/icons/git-fork.svg"),
    ),
    (
        "icons/grid-3x3.svg",
        include_bytes!("../assets/icons/grid-3x3.svg"),
    ),
    ("icons/info.svg", include_bytes!("../assets/icons/info.svg")),
    (
        "icons/layers.svg",
        include_bytes!("../assets/icons/layers.svg"),
    ),
    (
        "icons/layout-dashboard.svg",
        include_bytes!("../assets/icons/layout-dashboard.svg"),
    ),
    (
        "icons/line-chart.svg",
        include_bytes!("../assets/icons/line-chart.svg"),
    ),
    (
        "icons/memory-stick.svg",
        include_bytes!("../assets/icons/memory-stick.svg"),
    ),
    (
        "icons/minus.svg",
        include_bytes!("../assets/icons/minus.svg"),
    ),
    ("icons/moon.svg", include_bytes!("../assets/icons/moon.svg")),
    (
        "icons/mountain.svg",
        include_bytes!("../assets/icons/mountain.svg"),
    ),
    (
        "icons/panel-right-close.svg",
        include_bytes!("../assets/icons/panel-right-close.svg"),
    ),
    (
        "icons/panel-right-open.svg",
        include_bytes!("../assets/icons/panel-right-open.svg"),
    ),
    ("icons/play.svg", include_bytes!("../assets/icons/play.svg")),
    ("icons/plus.svg", include_bytes!("../assets/icons/plus.svg")),
    (
        "icons/search.svg",
        include_bytes!("../assets/icons/search.svg"),
    ),
    (
        "icons/server.svg",
        include_bytes!("../assets/icons/server.svg"),
    ),
    (
        "icons/square.svg",
        include_bytes!("../assets/icons/square.svg"),
    ),
    ("icons/sun.svg", include_bytes!("../assets/icons/sun.svg")),
    (
        "icons/table-2.svg",
        include_bytes!("../assets/icons/table-2.svg"),
    ),
    (
        "icons/terminal.svg",
        include_bytes!("../assets/icons/terminal.svg"),
    ),
    ("icons/x.svg", include_bytes!("../assets/icons/x.svg")),
];

impl AssetSource for MperfAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = STATIC_ASSETS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        Ok(roofline::roofline_label_svg(path).map(Cow::Owned))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

/// How long the tour waits for the asynchronous load before giving up.
const TOUR_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long each tab is left on screen so its derived data is built and drawn.
const TOUR_TAB_DWELL: std::time::Duration = std::time::Duration::from_millis(250);

/// Drives the real window through every tab and exits non-zero if it could not
/// display the recording.
///
/// This is the GUI's test surface, and it is deliberately the production path:
/// the same `ShellView` a user gets, loading through the same code, switching
/// tabs through the same function the click handler calls. Nothing here can
/// pass while the window itself is broken.
fn run_tour(handle: gpui::WindowHandle<shell::ShellView>, step: bool, cx: &mut App) {
    cx.spawn(async move |cx: &mut gpui::AsyncApp| {
        let deadline = std::time::Instant::now() + TOUR_LOAD_TIMEOUT;
        loop {
            let state = handle
                .update(cx, |view, _, _| {
                    (
                        view.load_error().map(str::to_owned),
                        view.has_session(),
                        view.view_names(),
                    )
                })
                .ok();
            match state {
                Some((Some(error), _, _)) => {
                    eprintln!("tour: the viewer failed to load the recording: {error}");
                    std::process::exit(1);
                }
                Some((None, true, views)) if !views.is_empty() => {
                    println!("tour: {} views: {}", views.len(), views.join(", "));
                    for (ix, name) in views.iter().enumerate() {
                        if handle
                            .update(cx, |view, _, cx| view.activate_tab(ix, cx))
                            .is_err()
                        {
                            eprintln!("tour: the window closed while visiting {name}");
                            std::process::exit(1);
                        }
                        cx.background_executor().timer(TOUR_TAB_DWELL).await;
                        if let Ok(Some(error)) =
                            handle.update(cx, |view, _, _| view.load_error().map(str::to_owned))
                        {
                            eprintln!("tour: {name} reported an error: {error}");
                            std::process::exit(1);
                        }
                        println!("tour: rendered {name}");
                        if step {
                            let acknowledgement = cx
                                .background_executor()
                                .spawn(async {
                                    use std::io::Read;
                                    let mut byte = [0];
                                    std::io::stdin().read_exact(&mut byte)
                                })
                                .await;
                            if let Err(error) = acknowledgement {
                                eprintln!("tour: capture driver disconnected: {error}");
                                std::process::exit(1);
                            }
                        }
                    }
                    let name_frames =
                        match handle.update(cx, |view, _, _| view.function_name_tour_frames()) {
                            Ok(Ok(frames)) => frames,
                            result => {
                                eprintln!("tour: function inventory failed: {result:?}");
                                std::process::exit(1);
                            }
                        };
                    for frame_id in name_frames {
                        match handle.update(cx, |view, _, cx| view.tour_function_name(frame_id, cx))
                        {
                            Ok(Ok(())) => {}
                            result => {
                                eprintln!("tour: function selection failed: {result:?}");
                                std::process::exit(1);
                            }
                        }
                        let deadline = std::time::Instant::now() + TOUR_LOAD_TIMEOUT;
                        loop {
                            cx.background_executor().timer(TOUR_TAB_DWELL).await;
                            match handle
                                .update(cx, |view, _, _| view.function_name_tour_ready(frame_id))
                            {
                                Ok(Ok(true)) => break,
                                Ok(Ok(false)) if std::time::Instant::now() < deadline => {}
                                result => {
                                    eprintln!("tour: function inspection failed: {result:?}");
                                    std::process::exit(1);
                                }
                            }
                        }
                    }
                    let deadline = std::time::Instant::now() + TOUR_LOAD_TIMEOUT;
                    loop {
                        cx.background_executor().timer(TOUR_TAB_DWELL).await;
                        match handle.update(cx, |view, _, cx| view.allocation_tour_ready(cx)) {
                            Ok(true) => break,
                            Ok(false) if std::time::Instant::now() < deadline => {}
                            result => {
                                eprintln!("tour: allocation summaries failed: {result:?}");
                                std::process::exit(1);
                            }
                        }
                    }
                    match handle.update(cx, |view, _, cx| view.tour_allocations(cx)) {
                        Ok(Ok(None)) => {}
                        Ok(Ok(Some((stack, id)))) => {
                            let deadline = std::time::Instant::now() + TOUR_LOAD_TIMEOUT;
                            loop {
                                cx.background_executor().timer(TOUR_TAB_DWELL).await;
                                match handle.update(cx, |view, _, _| {
                                    view.allocation_source_ready(stack, id)
                                }) {
                                    Ok(Ok(true)) => break,
                                    Ok(Ok(false)) if std::time::Instant::now() < deadline => {}
                                    result => {
                                        eprintln!("tour: allocation source failed: {result:?}");
                                        std::process::exit(1);
                                    }
                                }
                            }
                        }
                        result => {
                            eprintln!("tour: allocations failed: {result:?}");
                            std::process::exit(1);
                        }
                    }
                    let region_count =
                        match handle.update(cx, |view, _, _| view.region_tour_summary()) {
                            Ok(Ok(count)) => count,
                            result => {
                                eprintln!("tour: region loading failed: {result:?}");
                                std::process::exit(1);
                            }
                        };
                    if let Some(events) = views.iter().position(|name| name == "Events") {
                        let _ = handle.update(cx, |view, _, cx| view.activate_tab(events, cx));
                    }
                    for index in 0..region_count {
                        match handle.update(cx, |view, _, cx| view.tour_region(index, cx)) {
                            Ok(Ok(())) => {}
                            result => {
                                eprintln!("tour: region selection failed: {result:?}");
                                std::process::exit(1);
                            }
                        }
                        cx.background_executor().timer(TOUR_TAB_DWELL).await;
                    }
                    let _ = handle.update(cx, |view, _, cx| view.finish_region_tour(cx));
                    let visit = match handle.update(cx, |view, _, cx| view.tour_code(cx)) {
                        Ok(Ok(path)) => path,
                        result => {
                            eprintln!("tour: code inventory failed: {result:?}");
                            std::process::exit(1);
                        }
                    };
                    if let Some(path) = visit {
                        let deadline = std::time::Instant::now() + TOUR_LOAD_TIMEOUT;
                        loop {
                            cx.background_executor().timer(TOUR_TAB_DWELL).await;
                            match handle.update(cx, |view, _, _| view.tour_code_ready(&path)) {
                                Ok(Ok(true)) => break,
                                Ok(Ok(false)) if std::time::Instant::now() < deadline => {}
                                result => {
                                    eprintln!("tour: code display failed: {result:?}");
                                    std::process::exit(1);
                                }
                            }
                        }
                    }
                    println!("tour: ok");
                    std::process::exit(0);
                }
                Some(_) => {}
                None => {
                    eprintln!("tour: the window closed before the recording loaded");
                    std::process::exit(1);
                }
            }
            if std::time::Instant::now() > deadline {
                eprintln!("tour: the recording did not load within 60s");
                std::process::exit(1);
            }
            cx.background_executor()
                .timer(std::time::Duration::from_millis(100))
                .await;
        }
    })
    .detach();
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(path) = cli.inspect_types {
        let object = symbolize::type_layout::load(&path)?;
        let types: Vec<_> = object
            .types
            .iter()
            .map(|layout| {
                let fields: Vec<_> = layout
                    .fields
                    .iter()
                    .map(|field| {
                        serde_json::json!({
                            "name": field.name, "type": field.type_name, "offset": field.offset,
                            "size": field.size, "bit_size": field.bit_size,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "name": layout.name, "source": layout.source, "line": layout.line, "language": layout.language,
                    "size": layout.size, "alignment": layout.alignment,
                    "padding": layout.padding(), "fields": fields,
                })
            })
            .collect();
        serde_json::to_writer_pretty(
            std::io::stdout(),
            &serde_json::json!({
                "path": object.path, "architecture": object.architecture,
                "build_id": object.build_id, "types": types,
            }),
        )?;
        return Ok(());
    }
    let gallery = cli.gallery;
    let tour = cli.tour;
    let tour_step = cli.tour_step;
    let initial_directory = cli.result_directory;

    if tour && initial_directory.is_none() {
        anyhow::bail!("--tour needs a result directory");
    }

    Application::new()
        .with_assets(MperfAssets)
        .run(move |cx: &mut App| {
            let geist = STATIC_ASSETS
                .iter()
                .find(|(name, _)| *name == "fonts/geist-variable.ttf")
                .map(|(_, bytes)| Cow::Borrowed(*bytes))
                .expect("bundled Geist font");
            if let Err(error) = cx.text_system().add_fonts(vec![geist]) {
                eprintln!("failed to register bundled Geist font: {error}");
            }
            ui::text_input::init(cx);
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            if !gallery {
                shell::init(cx);
            }

            let bounds = Bounds::centered(None, size(px(1240.0), px(800.0)), cx);
            let options = gpui::WindowOptions {
                app_id: Some("mperf-gui".into()),
                titlebar: Some(TitlebarOptions {
                    title: Some(if gallery { "mperf gallery" } else { "miniperf" }.into()),
                    appears_transparent: !gallery,
                    traffic_light_position: cfg!(target_os = "macos")
                        .then(|| point(px(-100.0), px(11.0))),
                }),
                window_decorations: (cfg!(target_os = "linux") && !gallery)
                    .then_some(gpui::WindowDecorations::Client),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.0), px(600.0))),
                ..Default::default()
            };
            if gallery {
                cx.open_window(options, |window, cx| {
                    cx.set_global(ui::Theme::from_appearance(window.appearance()));
                    cx.new(|cx| gallery::Gallery::new(window, cx))
                })
                .expect("failed to open gallery window");
            } else {
                let initial_directory = initial_directory.clone();
                let handle = cx
                    .open_window(options, |window, cx| {
                        cx.set_global(ui::Theme::from_appearance(window.appearance()));
                        cx.new(|cx| {
                            shell::ShellView::new(
                                initial_directory,
                                cli.source_file.clone(),
                                window,
                                cx,
                            )
                        })
                    })
                    .expect("failed to open shell window");
                if tour {
                    run_tour(handle, tour_step, cx);
                }
            }
            cx.activate(true);
        });

    Ok(())
}
