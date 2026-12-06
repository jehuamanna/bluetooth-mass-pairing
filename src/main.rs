mod app;
mod audio;
mod bt;
mod cmd;
mod worker;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("BT Audio Hub")
            .with_app_id("bt-audio-hub")
            .with_inner_size([900.0, 620.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native("BT Audio Hub", options, Box::new(|cc| Ok(Box::new(app::HubApp::new(cc)))))
}
