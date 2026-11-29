#![cfg(target_os = "android")]
#![allow(unsafe_code)]

use eframe::egui;
use eframe::Frame;
use solidcraft_engine::Session;
use solidcraft_ui_egui::{gpu, view_windows, SolveApp, Services};
use winit::platform::android::activity::AndroidApp;

mod saf;

/// The entry point `android.app.NativeActivity` calls after loading `libsolidcraft_android.so`.
/// Matches eframe's `hello_android` example: `android-activity`'s native-activity glue calls this
/// with the Rust ABI, so no `extern "C"`.
#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    // Register the Storage Access Framework listener before the app starts so pick results can be
    // resolved as soon as they arrive.
    saf::register_activity_result_listener(&app);

    let session = Session::default();
    let services = saf::services(&app);
    let solve = SolveApp::new(session, services);

    let options = eframe::NativeOptions {
        android_app: Some(app),
        ..Default::default()
    };
    let _ = eframe::run_native(
        "SolidCraft",
        options,
        Box::new(move |_cc| {
            Ok(Box::new(SolidCraftAndroidApp {
                solve,
                gpu_ready: false,
                preferences_applied: false,
            }))
        }),
    );
}

struct SolidCraftAndroidApp {
    solve: SolveApp,
    gpu_ready: bool,
    preferences_applied: bool,
}

impl eframe::App for SolidCraftAndroidApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut Frame) {
        if !self.preferences_applied {
            self.solve.apply_preferences(ctx);
            self.preferences_applied = true;
        }
        self.solve.logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame) {
        // Build the wgpu viewport synchronously when the render state first becomes available.
        if !self.gpu_ready {
            if let Some(rs) = frame.wgpu_render_state() {
                self.solve.set_wgpu_split(rs, 24, 8, 4);
                gpu::install_picture_renderer(rs);
                self.gpu_ready = true;
                ui.ctx().request_repaint();
                return;
            }
        }

        view_windows::prepare(&mut self.solve, ui.ctx());
        self.solve.ui(ui);
        view_windows::show(&mut self.solve, ui.ctx(), frame.wgpu_render_state());
        self.solve.retain_view_pictures(frame.wgpu_render_state());
    }
}
