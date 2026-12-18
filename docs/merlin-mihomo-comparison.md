# 梅林节点导入与 Mihomo 的协议对照

对照版本为 Mihomo（Clash Meta）v1.19.31。使用同一份含九个节点的 Clash YAML，Mihomo 通过 `-t` 配置校验，Sockrocket 自动识别全部节点，保存并重新读取后节点身份一致，九种协议均可构建出站。测试使用合成凭据和示例地址。逐项联网覆盖另见[协议互通记录](protocols.md#local-interoperability-tests)。

| 协议 | 核对的配置行为 | 使用边界 |
| --- | --- | --- |
| Hysteria2 | 支持独立 SNI、ECH、认证、证书指纹、Salamander、Gecko 和跳端口。Clash 的 `ports` 优先于 `port`，支持范围和分隔列表。Clash 导入默认允许 UDP。 | Realms、客户端证书认证和独立证书校验名不在当前支持范围。证书固定使用叶子证书指纹。 |
| Shadowsocks | 支持普通 AEAD、SS2022、原生 UDP 和 UDP-over-TCP v1/v2。启用 UDP-over-TCP 且未指定版本时，Clash 使用 v1，sing-box 使用 v2。 | ShadowTLS 包装仅支持 TCP。支持 simple-obfs 的 HTTP/TLS 模式，以及 v2ray-plugin 的 WebSocket 和 Mux.Cool。ShadowTLS v3 不能与 UDP-over-TCP 一起使用。 |
| VMess | AEAD（`alterId: 0`）、WebSocket、TLS 和 TCP REALITY。WSS 可从不区分大小写的 Host 请求头取得默认 SNI。 | 保留旧版非零 `alterId`。普通 VMess 的 UDP 编码仍有差异。 |
| VLESS | 核对了原生 TLS、WebSocket、WSS 的 Host 与 SNI。显式 `servername` 优先。支持普通 UDP、XUDP 和 PacketAddr。 | 支持 Xray 的 `mlkem768x25519plus` 加密配置。PacketAddr 只接受 IP 目标。Vision 使用 XUDP 并拒绝 UDP/443。 |
| Trojan | 未显式填写 `tls: true` 时也会保留 TLS、SNI 与 ALPN。另测了 gRPC。 | REALITY 限原始 TCP。显式启用 Trojan-Go 的 `ss-opts.enabled` 会跳过。 |
| TUIC | 核对 v5 的 UUID、密码、UDP、QUIC relay 和固定目标 IP。指定 IP 时仍保留用于 TLS 的服务名。 | 不支持 v4 token 和关闭 SNI。 |
| AnyTLS | 原生 TLS、SNI、空闲会话检查与超时、最少空闲会话数。Mihomo 配置中的时间单位为秒。 | 每节点会话池上限 64；不支持 Mihomo 可选的 `client-metadata`。 |
| Mieru | 核对固定端口、TCP、用户名和密码。节点使用标准握手。 | 实验性支持。每条 TCP 连接建立独立会话，不支持 UDP 载体、端口范围或显式要求的多路复用模式。 |
| WireGuard | 核对单 peer 和多 peer，后者按各自的端点、密钥、网段和 reserved 字节处理。 | 支持在原生配置中分行填写 `Address`、`DNS` 和 `AllowedIPs`。AmneziaWG 未实现，隧道 DNS 策略也有差异。 |

HY2 另有运行层回归：在内存传输上运行真实 QUIC、TLS 与 HTTP/3。首个 ALPN 的认证返回 404 后，客户端会尝试下一个候选；收到 233 后保持控制流，TCP 和 UDP 均完成回声测试。供应商节点的证书、认证和路由器网络仍需用实际线路验证。

AnyTLS、Hysteria2、VMess、VLESS、Trojan 和 TUIC v5 支持 X25519 ECH。ECH 要求有效的 TLS 域名，不兼容 REALITY。Sockrocket 的 Base64 订阅能保留这些 ECH 设置。其他客户端对分享字段的支持可能不同。

Clash `dialer-proxy` 和 sing-box WireGuard `detour` 依赖多跳转发，导入器会跳过这些节点。混合订阅会显示跳过的条数。刷新部分成功时会保留未匹配的旧节点，完整刷新时才清理该订阅已移除的节点。旧版若已丢弃前置代理信息，请对照原始订阅核查。

## 复现

```sh
SOCKROCKET_REFERENCE_MIHOMO=/path/to/mihomo \
  cargo test --locked -p sockrocket-core --test mihomo_subscription -- --include-ignored
```

[共同测试配置](../crates/sockrocket-core/tests/fixtures/mihomo-nine-protocols.yaml) · [Mihomo 出站配置手册](https://wiki.metacubex.one/config/proxies/) · [HY2 跳端口](https://wiki.metacubex.one/config/proxies/hysteria2/) · [Mieru 会话模式](https://wiki.metacubex.one/config/proxies/mieru/)
