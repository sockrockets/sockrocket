# Android 客户端

Android 端使用 GPUI CE 做界面，系统流量走 `VpnService` TUN。桌面 GUI 仍使用原来的 GPUI，两边分开编译。

## 构建

需要 JDK 17、Android SDK 35、NDK，以及 `cargo-ndk`：

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk
./tools/build-android.sh
```

脚本会按 API 26 编译 `arm64-v8a` 的 `libsockrocket_android.so`，再打出：

`android/app/build/outputs/apk/debug/app-debug.apk`

## 使用

1. 安装 APK，打开后授予 VPN 权限。
2. 在导入页从剪贴板粘贴节点 URI 或订阅链接。
3. 选择节点后点连接。系统会把设备流量送进 TUN。应用自身通过 `VpnService.protect` 和 `addDisallowedApplication` 排除在隧道外。
