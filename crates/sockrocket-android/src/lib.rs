//! Android client: GPUI CE mobile UI plus VpnService TUN.

mod catalog;
#[cfg(any(target_os = "android", test))]
mod presentation;
mod probe;
pub mod runtime;

#[cfg(target_os = "android")]
mod ui;
#[cfg(target_os = "android")]
mod vpn;

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    gpui_mobile::init_logger();
    if let Some(dir) = app.internal_data_path() {
        runtime::init_paths(dir);
    }
    vpn::install_protector();

    gpui_mobile::android::jni::run_native_activity(app, |cx| {
        ui::open_main_window(cx);
    });
}
