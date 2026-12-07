// Hide the console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod archive;
mod config;
mod entries;
mod icons;
mod launch;
mod ops;
mod pane;
mod quickview;
mod theme;
mod viewer;

use eframe::egui;

fn main() -> eframe::Result {
    let (config, config_error) = config::Config::load_checked();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OmegaCommander")
            .with_app_id("omegacommander")
            .with_inner_size([1200.0, 750.0])
            .with_min_inner_size([640.0, 400.0]),
        // Pane settings live in config.toml; egui's own memory is not needed.
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "OmegaCommander",
        options,
        Box::new(move |cc| Ok(Box::new(app::OmegaApp::new(cc, config, config_error)))),
    )
}
