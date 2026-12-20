//! JNI bridge between the Rust runtime and Android VpnService.

use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, ensure};
use jni::objects::{GlobalRef, JByteArray, JClass, JString, JValue};
use jni::sys::{jboolean, jint, jlong};
use jni::{JNIEnv, JavaVM};
use sockrocket_core::config::subscription::MAX_SUBSCRIPTION_BYTES;
use sockrocket_core::set_socket_protector;

use crate::runtime;

struct Bridge {
    vm: JavaVM,
    class: GlobalRef,
}

static BRIDGE: OnceLock<Bridge> = OnceLock::new();

/// Capture the app's own class loader once. A VPN socket can be opened on a
/// Tokio thread while the NativeActivity is paused or has been destroyed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_VpnBridge_nativeRegister(env: JNIEnv, class: JClass) {
    if let (Ok(vm), Ok(class)) = (env.get_java_vm(), env.new_global_ref(class)) {
        let _ = BRIDGE.set(Bridge { vm, class });
    }
}

fn with_bridge<T>(f: impl FnOnce(&mut JNIEnv, &GlobalRef) -> Result<T>) -> Result<T> {
    let bridge = BRIDGE.get().context("Android 服务尚未就绪")?;
    // Tokio workers protect many sockets. Attach once per thread and bound
    // local JNI references to this invocation.
    let mut env = bridge.vm.attach_current_thread_as_daemon()?;
    let result = env.with_local_frame(12, |env| f(env, &bridge.class));
    // A pending exception must not leak into the next socket on this worker.
    if env.exception_check()? {
        env.exception_clear()?;
        anyhow::bail!("Android 系统调用失败");
    }
    result
}

pub fn install_protector() {
    set_socket_protector(Some(Arc::new(|fd| {
        let protected = with_bridge(|env, bridge| {
            Ok(env
                .call_static_method(bridge, "protectFd", "(I)Z", &[JValue::Int(fd)])?
                .z()?)
        });
        if matches!(protected, Ok(true)) {
            Ok(())
        } else {
            Err(std::io::Error::other("VpnService.protect failed"))
        }
    })));
}

pub fn request_vpn_start(session: u64, mtu: u16) -> Result<()> {
    with_bridge(|env, bridge| {
        let queued = env
            .call_static_method(
                bridge,
                "requestStart",
                "(JI)Z",
                &[JValue::Long(session as jlong), JValue::Int(i32::from(mtu))],
            )?
            .z()?;
        ensure!(queued, "无法启动 VPN 服务");
        Ok(())
    })
}

pub fn request_vpn_stop(session: u64) {
    if with_bridge(|env, bridge| {
        env.call_static_method(
            bridge,
            "requestStop",
            "(J)V",
            &[JValue::Long(session as jlong)],
        )?;
        Ok(())
    })
    .is_err()
    {
        tracing::error!("Could not stop Android VPN service");
    }
}

pub fn request_import_file() -> Result<()> {
    request_dialog("requestImportFile")
}

pub fn request_import_text() -> Result<()> {
    request_dialog("requestImportText")
}

fn request_dialog(method: &str) -> Result<()> {
    with_bridge(|env, bridge| {
        let queued = env.call_static_method(bridge, method, "()Z", &[])?.z()?;
        ensure!(queued, "请在前台打开应用后重试");
        Ok(())
    })
}

pub fn request_search(initial: &str) -> Result<()> {
    with_bridge(|env, bridge| {
        let initial = env.new_string(initial)?;
        let queued = env
            .call_static_method(
                bridge,
                "requestSearch",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&initial)],
            )?
            .z()?;
        ensure!(queued, "请在前台打开应用后重试");
        Ok(())
    })
}

pub fn read_clipboard() -> Result<String> {
    with_bridge(|env, bridge| {
        let data = env
            .call_static_method(bridge, "readClipboard", "()[B", &[])?
            .l()?;
        let text = read_text(env, JByteArray::from(data))?;
        ensure!(!text.trim().is_empty(), "剪贴板中没有文本");
        Ok(text)
    })
}

fn read_text(env: &JNIEnv<'_>, data: JByteArray<'_>) -> Result<String> {
    ensure!(
        !data.is_null() && env.get_array_length(&data)? as usize <= MAX_SUBSCRIPTION_BYTES,
        "导入内容不能超过 8 MiB"
    );
    String::from_utf8(env.convert_byte_array(data)?)
        .map_err(|_| anyhow::anyhow!("请选择 UTF-8 编码的文本"))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_VpnBridge_nativeOnFile(
    env: JNIEnv,
    _class: JClass,
    data: JByteArray,
    failure: jint,
) {
    let result = match failure {
        0 => read_text(&env, data).map_err(|e| e.to_string()),
        1 => Err("已取消导入".into()),
        2 => Err("导入内容不能超过 8 MiB".into()),
        _ => Err("无法读取导入内容，请重试".into()),
    };
    runtime::deliver_import_file(result);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_VpnBridge_nativeOnSearch(
    mut env: JNIEnv,
    _class: JClass,
    query: JString,
) {
    if let Ok(value) = env.get_string(&query) {
        let value: String = value.into();
        runtime::set_search(value.trim().chars().take(128).collect());
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_VpnBridge_nativeOnTunReady(
    _env: JNIEnv,
    _class: JClass,
    session: jlong,
    fd: jint,
) -> jboolean {
    runtime::deliver_tun_fd(session as u64, fd).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_VpnBridge_nativeOnTunStopped(
    _env: JNIEnv,
    _class: JClass,
    session: jlong,
    reason: jint,
) {
    runtime::notify_tun_stopped(session as u64, reason);
}
