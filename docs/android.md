# Android 客户端

Sockrocket 使用 GPUI CE 绘制手机界面，通过 Android `VpnService` 把设备流量交给 Rust 核心。支持 Android 8.0 及以上的 ARM64 设备。

## 第一次连接

1. 在首页点「导入节点」。可读取系统剪贴板、用系统文件选择器打开本地配置，或手动输入。文件须为 UTF-8 文本，大小上限为 8 MiB。
2. 导入订阅时，先核对来源域名。点「确认导入」后才会访问订阅地址。HTTP 链接会显示未加密提示。也可以一次粘贴多条节点链接，或导入核心支持的 Clash、sing-box、Shadowrocket 配置。文件导入只提取节点，保留现有分流设置。
3. 首次导入成功后自动回到首页，默认选中第一个可用节点。可以点节点名称重新选择。选择「规则」「全局」或「直连」，再点底部连接按钮，按系统提示授予 VPN 权限。
4. 「VPN 已建立」表示隧道已启动。应用会单独检查出口，成功后显示延迟。若提示「出口未验证」，隧道仍在运行，可重新验证、换节点或断开。
5. 在首页可以取消连接或断开 VPN。允许通知后，也可直接从常驻通知断开。拒绝通知权限不影响 VPN 授权。

| 模式 | 处理方式 |
| --- | --- |
| 规则 | 按分流规则处理，默认国内地址直连，其他流量使用选中节点 |
| 全局 | 交给 VPN 的流量使用选中节点 |
| 直连 | 流量直接访问网络，可以不选节点，首页明确显示直连状态 |

应用自身通过 `addDisallowedApplication` 排除在隧道外，核心对出站套接字使用 `VpnService.protect`。系统授权成功后才启动本地代理，HTTP 和 SOCKS 只监听 `127.0.0.1`。

## 管理节点

- 在「节点」页按名称或协议搜索，支持 HY2、SS 等简称。「全部测速」最多同时测试 6 个节点，可随时停止。点「原始顺序」可切换到延迟排序，测速不会更改所选节点。
- 测速和出口验证使用核心的 HTTP HEAD 探测，目标为 `www.gstatic.com`，超时为 5 秒，含代理握手时间。连接验证只代表该探测是否成功，无法保证所有网站可访问。
- 连接时切换节点或模式，新连接使用新设置。已有连接可能继续使用原出口，需要全部切换时请断开后重连。
- 在「导入」页更新订阅。重复节点会合并。移除订阅会保留已导入节点。移除节点和清空日志均需确认。
- 应用只在主动点「从剪贴板导入」后读取剪贴板。配置及备份保存在应用私有目录，默认禁用系统备份。日志页只保留本次运行最近 120 条事件，时间从启动时算起。

## 构建和验证

需要 JDK 17、Android SDK Platform 35、Build Tools 35.0.0、Android NDK 和 cargo-ndk。CI 使用 NDK 27.2.12479018。

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
cargo test --locked -p sockrocket-android --lib
./tools/build-android.sh
```

构建脚本先生成并检查 ARM64 原生库，再由 Gradle 生成 `android/app/build/outputs/apk/debug/app-debug.apk`。版本号来自工作区 Cargo.toml。调试包用于测试，覆盖安装需要相同的签名。

```bash
# 依赖和 Gradle 发行版均已缓存时可离线构建
./tools/build-android.sh --offline

# 仅构建原生库
./tools/build-android.sh --native-only

# 检查签名、包名、最低 SDK、ABI、ZIP 和 ELF 对齐
./tools/build-android.sh --verify android/app/build/outputs/apk/debug/app-debug.apk
```

## 设备回归清单

- 首次启动、空列表、无效文件、重复导入、取消文件选择和拒绝 VPN 权限后重试。
- 窄屏、横屏、深色模式、长节点名、大订阅滚动、搜索后选择和停止测速。
- 授权后检查 IPv4、IPv6、DNS 和实际出口，切换节点后以新连接复测。检查直连、规则和全局三种模式。
- 切到后台、重新打开、从通知断开、系统撤销授权、快速连接与取消，确认状态与实际 VPN 一致。
