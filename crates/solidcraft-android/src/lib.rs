#![cfg(target_os = "android")]
#![allow(unsafe_code)]

use eframe::egui;
use winit::platform::android::activity::AndroidApp;

/// The entry point `android.app.NativeActivity` calls after loading `libsolidcraft_android.so`.
/// Matches eframe's `hello_android` example: `android-activity`'s native-activity glue calls this
/// with the Rust ABI, so no `extern "C"`.
#[unsafe(no_mangle)]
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

struct SolidCraftAndroidApp;

impl eframe::App for SolidCraftAndroidApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.label("SolidCraft on Android");
    }
}