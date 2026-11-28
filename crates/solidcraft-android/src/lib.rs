use eframe::egui;
use winit::platform::android::activity::AndroidApp;

#[no_mangle]
pub fn android_main(app: AndroidApp) {
    let options = eframe::NativeOptions {
        android_app: Some(app),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "SolidCraft",
        options,
        Box::new(|_cc| Ok(Box::new(SolidCraftAndroidApp))),
    );
}

impl eframe::App for SolidCraftAndroidApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("SolidCraft on Android");
        });
    }
}
