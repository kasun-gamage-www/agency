#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod board;
mod columns;
mod db;
mod filter;
mod git;
mod store;
mod terminal;
mod theme;
mod toast;
mod ticket_list;
mod ticket_panel;
mod widgets;
mod worktree;
mod worktree_graph;
mod worktree_ops;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Agency Desktop")
            // Window geometry and egui layout are saved to %APPDATA%\agency-desktop\data\app.ron.
            .with_app_id("agency-desktop")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([900.0, 560.0]),
        persistence_path: store::data_dir_override().map(|d| d.join("app.ron")),
        ..Default::default()
    };
    eframe::run_native(
        "Agency Desktop",
        options,
        Box::new(|cc| Ok(Box::new(app::AgencyApp::new(cc)))),
    )
}
