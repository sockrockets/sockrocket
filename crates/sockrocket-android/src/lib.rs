//! Android client: GPUI CE mobile UI plus VpnService TUN.

pub mod runtime;

#[cfg(target_os = "android")]
mod ui;
#[cfg(target_os = "android")]
mod vpn;

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    gpui_mobile::init_logger();
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| std::path::PathBuf::from("/data/local/tmp/sockrocket"));
    let _ = std::fs::create_dir_all(&data_dir);
    runtime::init_paths(data_dir);
    vpn::install_protector();

    gpui_mobile::android::jni::run_native_activity(app, |cx| {
        ui::open_main_window(cx);
    });
}
