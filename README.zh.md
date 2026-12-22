# Sockrocket 梅林路由器插件

<p align="center">
  <img src="crates/sockrocket-gui/assets/logo-banner.svg" alt="Sockrocket" width="320" />
</p>

## 开源 Rust · 小安装包 · 低内存占用

离线安装包实测约 6.4 MiB。RT-AX86U Pro 在 153–172 个活跃会话下，代理进程常驻内存实测为 29–37 MiB。装在路由器上，全家设备共用节点、规则和 DNS。

<p align="center">
   <a href="README.vi.md">Tiếng Việt</a> · <strong>中文</strong>
</p>
<p align="center">
  <a href="https://sockrockets.github.io/sockrocket/">网站</a> · <a href="https://t.me/sockrocket">Telegram · @sockrocket</a> ·
  <a href="https://github.com/sockrockets/sockrocket/releases/latest">下载最新版</a> ·
  <a href="docs/getting-started.md">使用指南</a> ·
  <a href="docs/routing.md">分流</a> ·
  <a href="docs/merlin.md">Merlin 路由器</a> ·
  <a href="https://github.com/sockrockets/sockrocket/issues">反馈问题</a>
</p>

## 从安装到设备分流

1. 按完整型号及硬件修订选择下方安装包，在梅林软件中心离线安装。
2. 打开 Sockrocket，导入节点或订阅，选择可用出口并启动服务。
3. 在「分流规则」创建规则组，或从常用预设添加 AI、视频、游戏等规则。新建预设组默认启用。在「设备分流策略」中将它关联到「全局设备」、指定设备或网段。
4. 为关联的规则组分别指定优先级和出口。
5. 在流程图选择设备，输入目标网站并检查分流，核对命中的规则和出口。

多台设备可以复用同一份规则组。已设专属策略的设备先查自己的规则和关联组，再查内置国内直连，最后走设备兜底。其余设备依次检查全局规则、内置国内直连和全局兜底。建议在固件中为设备保留 DHCP 地址。

规则模式会自动为完整域名、域名后缀和 IPv4 / IPv6 网段建立前缀树索引。关联优先级越高越先匹配，同级按规则优先级和配置顺序匹配。导入大列表后无需调整配置，详见[匹配示例与性能测试](docs/routing.md#matching-large-rule-lists)。

「删除设备配置」清理该来源的组绑定、专属规则、默认出口和自定义名称。仍在线的设备会继续由 DHCP 或邻居表发现，之后可以重新配置；更大网段的策略仍可覆盖该设备。

## 内置预设与链接导入

| 场景 | 可选预设 |
| --- | --- |
| AI | AI 服务（ChatGPT、Claude、Gemini）、AI 扩展（Perplexity、Poe、Grok、Mistral、Hugging Face、创作工具） |
| 视频 | YouTube / Netflix、Disney+、Prime Video、Twitch / TikTok / Hulu / Max / Crunchyroll / Vimeo |
| 音乐 | Spotify、Tidal、SoundCloud、Deezer |
| 游戏 | Steam、Epic / Fortnite、PlayStation / Xbox / Nintendo、EA / Ubisoft / Battle.net / Riot / Rockstar |
| 社区 | Telegram、Discord / TeamSpeak / Reddit |
| 其他 | 开发工具、Apple、Microsoft、国内常用网站、Emby 日本 / 美国 / 直连域名 |

预设适合按场景选择出口。服务会调整域名和 CDN，游戏对战还可能直接访问动态 IP，并使用 UDP；这些域名规则不能保证所有游戏连接或地区解锁。可用连接列表和分流检查补充个别规则。

选中具名规则组，点击「添加规则 → 从链接导入」。粘贴可信的 HTTP(S) 规则直链，选择「读取并预览」后确认添加。支持完整域名、域名后缀、关键词、IP 网段、GeoIP 和端口。同组重复条目会跳过，保存后按组绑定生效。

梅林插件默认保留链接，服务开启时每天按路由器本地时间 04:30 更新。也可选择仅手动更新或仅导入一次。更新只替换该链接导入的规则，失败时保留原规则。在「本组远程规则」中解除关联也会保留已导入的规则。链接可能包含访问令牌，分享配置前请先移除。详见[远程规则更新](docs/routing.md#update-remote-rules)。

默认「规则模式 → 国内直连」支持自动优先 CN。对尚未单独配置的域名，如果主 DNS 只返回境外地址，Sockrocket 会向配置的直连 DNS 查询同一域名、同一地址族。查到国内 IP 就优先直连；没有国内结果或探测超时，则沿用原分流。这个查询会把域名发给直连 DNS。按完整域名、域名后缀或关键词设置的规则只让匹配域名沿用原 DNS 策略，其他域名仍可优先使用国内地址。透明代理启用时，匹配代理、节点、分组或拒绝规则的域名可通过 Fake-IP 保留身份。即使与其他域名共用同一个国内 CDN 地址，Sockrocket 也能按域名分流。全局代理、设备专用策略，以及按目的 IP、地区或端口设置的代理或拒绝规则，会对所有域名关闭这项额外查询。

## 日常维护

- 更新前查看插件状态与磁盘空间，使用软件中心离线包或插件更新入口。升级失败时查看诊断与更新状态。
- 修改规则后以「检查分流」核对新连接判定。已有连接可能仍使用建立时的出口。
- 网络异常时先检查节点可用性、DNS 和设备来源 IP，再核对组是否启用、是否绑定、绑定优先级以及默认出口。
- 提交问题时附固件版本、路由器完整型号、插件版本和脱敏诊断。订阅 URL、访问令牌、节点密码及设备标识应先移除。

详细安装与架构说明见 [梅林安装指南](merlin/README.md)，规则工作方式见 [分流说明](docs/routing.md)。下面的功能描述对应当前源码，已发布安装包以发布说明为准。

## 按路由器型号下载安装包

在表中查找机身完整型号和硬件修订版，下载对应文件，再进入软件中心离线安装。表中列出打包目标，固件用户空间决定架构。

| 路由器型号 | 固件架构 | 离线安装包 |
| --- | --- | --- |
| RT-AC68U、RT-AC68U V4、RT-AC66U B1、RT-AC1900、RT-AC1900P、RT-AC87U、Netgear R6300 V2、RT-AC88U、RT-AC3100、RT-AC3200、RT-AC5300 | ARMv7 软浮点 | [sockrocket-merlin-arm.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-arm.tar.gz) |
| RT-BE92U、RT-BE82U、RT-BE58 Go、GS7 Pro、GS7 Pro Max、TUF-BE3600、TUF-BE3600 V2、TUF-AX5400 V2、ZenWiFi ET8、ZenWiFi XD6、ZenWiFi XT9、TUF-AX3000、TUF-AX3000 V2、TUF-AX5400、RT-AX58U、RT-AX58U V2、RAX70、RT-AX1800、RAX50、RT-AX82U、RT-AX82U V2、ZenWiFi XT8、ZenWiFi XT8 V2、ZenWiFi XD4、ZenWiFi XD4 Plus、RT-AX56U、RT-AX56U V2、RT-AX57、RT-AX55 | ARMv7 硬浮点 | [sockrocket-merlin-hnd.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-hnd.tar.gz) |
| RT-AC86U、GT-AC2900、GT-AC5300、RT-AX88U、RT-AX88U PRO、RAX80、GT-AX11000、GT-AX11000 PRO、RT-AX92U、RT-AX68U、RT-AX86U、RT-AX86U PRO、RT-AX86S、GT-AXE11000、GT-AXE16000、GT-AX6000、ZenWiFi Pro XT12、RT-BE88U、RT-BE7200、RT-BE86U、RT-BE96U、GT-BE96、GT-BE98、GT-BE98 Pro、GT-BE19000AI | AArch64 | [sockrocket-merlin-hnd_v8.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-hnd_v8.tar.gz) |
| RT-AX89X | ARMv7 硬浮点 | [sockrocket-merlin-qca.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-qca.tar.gz) |
| GS7、GS7 Air、GS-BE7200X、TX-AX6000、ZenWiFi BT8P、RT-AX57 Go、TUF-AX4200Q、TUF-AX4200、TUF-AX6000、RT-AX59U | AArch64 | [sockrocket-merlin-mtk.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-mtk.tar.gz) |
| ZenWiFi BD4 | ARMv7 硬浮点 | [sockrocket-merlin-ipq32.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-ipq32.tar.gz) |
| TUF-BE6500 | AArch64 | [sockrocket-merlin-ipq64.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-merlin-ipq64.tar.gz) |

![Merlin 实际管理界面：已隐藏节点、地址、SSID 与凭据](docs/images/readme/merlin.jpg)

## 主要能力

| 能力 | 用途 |
| --- | --- |
| 原生协议 | Shadowsocks、VMess、VLESS、Trojan、TUIC、Hysteria2、AnyTLS、WireGuard、Mieru v3（实验性，仅 TCP） |
| 节点与订阅 | 导入节点链接或 Clash / V2Ray / sing-box 订阅，更新、搜索、去重与延迟测试 |
| 分流 | 规则、全局、直连。出口是全局节点、单个节点，或节点分组。见[分流](docs/routing.md) |
| 流量接管 | 系统代理适合常用应用；TUN 用于需要接管更多流量的场景 |
| 连接与用量 | 概览统计本次进程启动以来的流量。订阅页按节点和订阅显示最近三个自然月 |
| 多端复用 | 桌面 GUI、CLI 与 Merlin WebUI，共用 Rust 内核 |
| 多语言 | 中文、English、Tiếng Việt |

## 协议与传输

以下功能由桌面端、CLI 和 Merlin 共用的 Rust 内核提供。安装包支持范围请查阅对应版本的[发行说明](https://github.com/sockrockets/sockrocket/releases)。

| 协议或传输 | 支持范围 | 使用限制 |
| --- | --- | --- |
| [XHTTP](docs/protocols.md#vless-over-xhttp) | 仅 VLESS，支持 `auto`、`packet-up`、`stream-up`、`stream-one` 和 HTTP/1.1、HTTP/2、HTTP/3 | `stream-one` 需要 HTTP/2 或 HTTP/3，不能单独配置下载通道。REALITY 仅用 HTTP/2 |
| [gRPC](docs/protocols.md#grpc-over-http2) | VMess、VLESS 和 Trojan 支持 HTTP/2 上的 `Tun` 与 `TunMulti` | 服务名和模式需与服务端一致。Trojan 的 REALITY 仅用于原始 TCP |
| AnyTLS v2 | 原生 TLS、会话复用、TCP 与 UDP-over-TCP v2，支持分享链接、Clash 和 sing-box 导入 | 默认验证证书，UDP 通过 TCP 承载 |
| WireGuard | 用户态 TCP / UDP、预共享密钥、隧道内 DNS，支持配置文件、Clash 和 sing-box 导入 | 每节点最多 64 个 Peer，UDP 单包需符合 MTU，不支持 IP 分片或配置脚本 |

VLESS Vision 只适用于 TLS 1.3 或 REALITY 上的原始 TCP，不能与 XHTTP 或 gRPC 叠加。Vision 支持 XUDP，标准 flow 拒绝 UDP/443。ShadowTLS 仅支持 TCP，VMess 原生 UDP 有单包大小限制。

AnyTLS 和 WireGuard 均已通过独立服务端互通测试。WireGuard 不创建额外系统网卡，也不修改系统路由或 DNS。应用的 TUN 接管由独立设置控制。节点与订阅保存在本机，软件不提供代理节点或订阅服务。导入参数和测试范围见[协议说明](docs/protocols.md)。

## 界面预览：了解日常操作

### 节点与订阅，分开管理

订阅管理来源，节点决定当前出口。延迟测试通过代理执行；毫秒数表示测试时的响应延迟，不代表下载带宽。

![节点设计预览：示例节点、订阅来源和延迟](docs/images/readme/nodes.png)

### 规则可以查看，也可以逐条修改

按匹配条件、出口与启用状态检查规则。规则顺序和优先级会影响最终路由。规则分组是规则的文件夹；节点分组是出口。只有规则模式会看它们。

![规则列表设计预览：匹配条件、出口与编辑入口](docs/images/readme/rules.png)

### 多条规则，用文本批量处理

批量粘贴与分组编辑适合迁移已有规则。先检查解析结果、目标出口与冲突处理方式，再保存。示例域名使用保留的 `example.com`，不指向个人服务。

![批量规则设计预览：文本编辑、校验与确认](docs/images/readme/rules-bulk.png)

## 一条规则走哪里

全局模式走页面顶部当前选中的节点。直连不走代理。只有规则模式会看规则。

| 出口 | 跟着谁走 |
| --- | --- |
| 全局节点 | 顶部当前节点，包括健康检查自动切换 |
| 单个节点 | 只走这一个。换顶部节点时它不动 |
| 节点分组 | 这个分组的成员和策略。分组里换成员，不改变全局节点 |

手动分组只用一个节点。备用按列表顺序尝试，五分钟内新建 TCP 连接从上次连上的成员开始。新 UDP 会话按顺序尝试支持 UDP 的成员。测速把更快的握手保留五分钟，列表顺序不决定用哪一个。分组要生效，规则的出口必须选成它。步骤见[分流](docs/routing.md)。

## Merlin 页面上

桌面端共用这一套内核。下面这些操作在路由器 WebUI 里。

| 页面 | 能做什么 |
| --- | --- |
| 概览 | 启动会同时打开 DNS 接管和透明代理。运行中可以分别关掉。这里的用量是本次进程启动以来的 |
| 节点 | 使用一个节点，或建节点分组。钉住的节点不存在时直接失败，不会改走全局节点。健康检查自动切换只移动全局节点 |
| 订阅 | 更新订阅。近三个月包含手动节点和直连。订阅合计是当前属于它的节点之和。不显示订阅地址 |
| 分流规则 | 给一组规则选出口，从链接预览并追加规则，检查某个网站会命中哪里（不发起连接），或添加预设。常用预设涵盖 AI、海外视频、Telegram 网页、开发工具、Apple、Microsoft 和国内站点。再次导入只补缺项。组内规则原先全部停用时，新增规则也保持停用。名单是常见域名，不是全部地址 |
| 设备兜底 | 给一台设备或一个网段单独的最终出口。其余设备仍走共用规则。请用固定 DHCP 地址。继承全局会删掉这个来源的最终规则，目的例外还在 |
| 网络与 DNS | 默认 IPv4 兼容，不要求运营商开通 IPv6。双栈只在固件已经有 IPv6 地址和 LAN 前缀时再开。保存会就地重做防火墙，不重启正在运行的代理 |

## 下载与第一次连接

下面每个文件名都是[最新发行版](https://github.com/sockrockets/sockrocket/releases/latest)里的那个文件。[网站下载表](https://sockrockets.github.io/sockrocket/#download)用同样的文件名，打开页面时会落到当前版本。路由器安装包按固件平台列在那里。

| 系统 | 桌面安装包 |
| --- | --- |
| macOS · Apple Silicon | [sockrocket-macos-aarch64.dmg](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-macos-aarch64.dmg) |
| macOS · Intel | [sockrocket-macos-x86_64.dmg](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-macos-x86_64.dmg) |
| Windows · x86_64 | [sockrocket-windows-x86_64.zip](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-windows-x86_64.zip) |
| Linux · x86_64 | [sockrocket-linux-x86_64.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-linux-x86_64.tar.gz) |
| Linux · ARM64 | [sockrocket-linux-aarch64.tar.gz](https://github.com/sockrockets/sockrocket/releases/latest/download/sockrocket-linux-aarch64.tar.gz) |

1. macOS 打开 DMG，将 Sockrocket 拖入「应用程序」后启动。Windows 解压 ZIP 后运行 `Sockrocket.exe`。Linux 解压后在支持 Vulkan 的图形会话中运行 `./sockrocket`，也可用 `./install.sh` 添加应用菜单入口。
2. 在「订阅」粘贴自己的订阅地址，点击「导入订阅」。也可在同一页从文本、文件或剪贴板导入节点。
3. 在「节点」选择节点，到「概览」点击「连接」。验证失败时可点「重新验证」或切换节点。验证通过后，请单独确认系统代理状态。

「设置」中的「自动设置系统代理」和「启动时恢复上次连接」默认开启。前者在验证成功后生效。若希望下次打开时保持离线，请先断开再退出。Linux 的自动代理设置依赖 GNOME 的 `gsettings`，其他桌面可在连接后点击状态栏的 HTTP 或 SOCKS5 端口，复制地址并手动配置应用。

TUN 默认关闭。macOS 和 Windows 可能需要管理员授权并重启客户端，Windows 使用内置 Wintun。Linux 需要 `/dev/net/tun`、iproute2 和修改路由的权限。详见[桌面端指南](docs/getting-started.md#desktop-app)。

升级时先退出旧版本及其管理员后台实例。两个版本同时运行会争用监听端口，也可能重复接管 TUN 路由。

## AsusWRT-Merlin

**梅林插件：小安装包，低内存占用**

v0.0.19 本地打包对照中，移除重复程序后，ARMv7 离线包为 6.36 MiB，ARM64 为 6.43 MiB，下载体积约减半。另一次 RT-AX86U Pro 实测中，153–172 个活跃会话下，代理进程的常驻内存（RSS）为 29–37 MiB。发行包大小随构建而异，内存占用随负载变化。 [内存实测记录](docs/architecture/tls-failure-investigation-2026-11-06.md)

路由器插件提供 WebUI、透明代理、DNS 接管和运行状态检查，让局域网设备共用代理内核。


1. 菜单里还没有软件中心时，先到 [fw.koolcenter.com](https://fw.koolcenter.com/) 按机型下载梅林改版或官改固件并刷入。原版 Merlin 没有软件中心。
2. 在[型号与安装包对照表](docs/merlin-models.md)按完整型号和固件架构查找文件名。打包产物附带同一份 `merlin-models.md`。
3. 按[Merlin 安装指南](docs/merlin.md)配置 JFFS 与自定义脚本，并安装对应软件包。
4. 在路由器本机页面配置订阅，先验证节点可用，再开启所需的 DNS / 透明代理功能。要让节点分组接管一部分流量，保持规则模式，并把对应规则的出口选成这个分组。
5. 更新前备份配置；确认手动停止与网络恢复正常后再投入使用。

```sh
/jffs/addons/sockrocket/scripts/sockrocket.sh status
/jffs/addons/sockrocket/scripts/sockrocket.sh stop
/jffs/addons/sockrocket/scripts/sockrocket.sh start
```

平台差异、服务控制与故障恢复见 [Merlin 指南](docs/merlin.md)和[技术参考](docs/merlin-reference.md)。

## 系统代理与 TUN 怎么选

| 方式 | 适用场景 | 注意事项 |
| --- | --- | --- |
| 系统代理 | 浏览器及遵循系统代理设置的应用 | 不保证所有应用都使用它 |
| TUN | 需要接管更多应用流量 | 需要管理员权限和可用的 TUN 环境；先关闭其他 TUN / VPN |
| CLI 本地监听 | 终端或手动配置代理的应用 | 默认仅监听本机；按需要配置调用方 |

默认本地端口：SOCKS5 `127.0.0.1:1080`，HTTP `127.0.0.1:1087`。这些是本机监听地址，不是远端节点。

## 命令行

CLI 文件与桌面安装包在同一发布页，名称以 `sockrocket-cli-` 开头。

```sh
sockrocket-cli --init config.yaml
# 在本机编辑配置，填入你自己的订阅或节点
sockrocket-cli config.yaml
```

用 `Ctrl+C` 停止。完整字段与安全示例见[配置参考](docs/configuration.md)。不要把填入真实凭据后的配置提交到仓库。

## 常见问题

| 现象 | 先检查 |
| --- | --- |
| 点击连接后启动失败 | 是否有旧版后台进程；本地端口是否被占用；查看日志中的错误 |
| TUN 无法开启 | 管理员授权、驱动环境，以及是否已有其他 TUN 占用默认路由 |
| 显示已连接但网页打不开 | 分别检查节点连通性、系统代理 / TUN、DNS 与路由规则 |
| 订阅失败或没有节点 | 在本机核对地址、格式、服务器响应与解析结果 |
| 只有部分网站不可达 | 检查命中的规则、直连出口及 DNS，避免多个客户端同时接管 |
| 分组建了但流量没走它 | 概览要停在规则模式，并且某条规则的出口是「分组 · 名字」。全局和直连不看分组 |
| 重启后用量像是清空了 | 概览从这次进程启动重新累计。近三个月在订阅页 |

## 社区与联系方式

| | |
| --- | --- |
| [Telegram · @sockrocket](https://t.me/sockrocket) | 发布公告与项目动态 |
| [GitHub Discussions](https://github.com/sockrockets/sockrocket/discussions) | 使用问答、功能建议与交流 |
| [GitHub Issues](https://github.com/sockrockets/sockrocket/issues) | 可复现的缺陷反馈 |
| [网站](https://sockrockets.github.io/sockrocket/) | 产品介绍、下载与文档 |

## 隐私与反馈

配置、备份和运行日志默认只保存在本机，并使用私有文件权限。管理接口只监听本机。默认日志是 info，只有设置了诊断日志文件时才升到 debug。完整说明见 [隐私保护](docs/privacy-protection.md)。

桌面设计配图使用虚构数据；Merlin 实际界面截图在导出前脱敏。提交 Issue、日志或截图前，请移除订阅完整 URL、查询参数、节点地址、密码、UUID、令牌、二维码、个人路径和账户信息。二维码与分享链接也可能包含完整凭据。提交和标签使用项目身份；`noreply` 地址不是个人信息。

- [Issues](https://github.com/sockrockets/sockrocket/issues)：报告缺陷。
- [Discussions](https://github.com/sockrockets/sockrocket/discussions)：使用讨论。
- [文档目录](docs/README.md)：分流、配置、协议、架构和开发说明。

## 许可

[Apache License 2.0](LICENSE)。本项目关于 AI / ML 训练使用的声明见 [ai.txt](ai.txt)、[robots.txt](robots.txt)和 [TDM 声明](.well-known/tdmrep.json)。
