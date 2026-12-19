//! JNI bridge between the Rust runtime and Android VpnService.

use std::sync::Arc;

use jni::objects::{JClass, JObject, JValue};
use jni::{JNIEnv, JavaVM};
use sockrocket_core::set_socket_protector;

use crate::runtime;

pub fn install_protector() {
    set_socket_protector(Some(Arc::new(|fd| {
        if protect_fd(fd) {
            Ok(())
        } else {
            Err(std::io::Error::other("VpnService.protect failed"))
        }
    })));
}

fn java_vm() -> anyhow::Result<JavaVM> {
    let ctx = ndk_context::android_context();
    unsafe { JavaVM::from_raw(ctx.vm().cast()) }.map_err(|error| anyhow::anyhow!("{error}"))
}

fn with_env<T>(f: impl FnOnce(&mut JNIEnv) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let vm = java_vm()?;
    let mut env = vm.attach_current_thread()?;
    f(&mut env)
}

fn app_class<'a>(env: &mut JNIEnv<'a>, name: &str) -> anyhow::Result<JClass<'a>> {
    let ctx = ndk_context::android_context();
    let activity = unsafe { JObject::from_raw(ctx.context().cast()) };
    let class_loader = env
        .call_method(
            &activity,
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        )?
        .l()?;
    let class_name = env.new_string(name.replace('/', "."))?;
    let class = env
        .call_method(
            class_loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&class_name)],
        )?
        .l()?;
    Ok(JClass::from(class))
}

fn protect_fd(fd: i32) -> bool {
    with_env(|env| {
        let class = app_class(env, "app.sockrocket.SockrocketVpnService")?;
        let result = env.call_static_method(class, "protectFd", "(I)Z", &[JValue::Int(fd)])?;
        Ok(result.z()?)
    })
    .unwrap_or(false)
}

pub fn request_vpn_start() {
    if let Err(error) = with_env(|env| {
        let class = app_class(env, "app.sockrocket.VpnBridge")?;
        env.call_static_method(class, "requestStart", "()V", &[])?;
        Ok(())
    }) {
        tracing::error!("request VPN start failed: {error:#}");
    }
}

pub fn request_vpn_stop() {
    if let Err(error) = with_env(|env| {
        let class = app_class(env, "app.sockrocket.VpnBridge")?;
        env.call_static_method(class, "requestStop", "()V", &[])?;
        Ok(())
    }) {
        tracing::error!("request VPN stop failed: {error:#}");
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_SockrocketVpnService_nativeOnVpnReady(
    _env: JNIEnv,
    _class: JClass,
) {
    runtime::notify_vpn_ready();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_SockrocketVpnService_nativeOnTunReady(
    _env: JNIEnv,
    _class: JClass,
    fd: i32,
) {
    runtime::deliver_tun_fd(fd);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_sockrocket_SockrocketVpnService_nativeOnTunStopped(
    _env: JNIEnv,
    _class: JClass,
) {
    runtime::notify_tun_stopped();
}
