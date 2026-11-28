use eframe::egui;
use winit::platform::android::activity::AndroidApp;

#[unsafe(no_mangle)]
pub extern "C" fn android_main(app: AndroidApp) {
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

struct SolidCraftAndroidApp;

impl eframe::App for SolidCraftAndroidApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.label("SolidCraft on Android");
    }
}
