# Architecture

## Stack

| Area | Choice | Notes |
|------|--------|-------|
| GUI | gpui + gpui-component | GPU UI, cross-platform |
| Async | tokio | Network I/O |
| Shadowsocks | shadowsocks crate | AEAD ciphers |
| VMess / VLESS / Trojan | In-tree | Shared HTTP/2 gRPC transport, VLESS XHTTP |
| TUIC v5 | quinn + protocol layer | QUIC |
| TLS | rustls / craftls | No OpenSSL for TCP paths |
| Config | serde_yaml / serde_json | Clash, V2Ray, subscriptions |
| Subscriptions | reqwest | HTTP fetch |
| System proxy | sysproxy-rs | User-level OS proxy |

## Crate layout

```
sockrocket/
├── sockrocket-core/
│   ├── config/       # model, clash, v2ray, subscription, watch
│   ├── proxy/        # socks5, http, outbounds, tun, transport
│   ├── router/       # rules, geoip
│   └── dns/          # resolver, fake-ip
├── sockrocket-gui/   # GPUI app
└── sockrocket-cli/   # Headless / router daemon
```

## Layer diagram

```
┌──────────────── UI ────────────────┐
│  sockrocket-gui    sockrocket-cli  │
└──────────────┬─────────────────────┘
               ▼
┌────────── sockrocket-core ─────────┐
│ Config │ Local SOCKS5/HTTP │ Router│
│        └──── Outbound factory ────┤
│              SS VMess VLESS TUIC Hy2│
│              TLS WS QUIC gRPC XHTTP │
└────────────────────────────────────┘
               ▼
         Remote proxy nodes
```

## Design notes

### No admin by default

SOCKS5/HTTP on `127.0.0.1` plus optional system proxy. TUN mode needs elevated privileges and is opt-in.

### Upstream compatibility

VMess, VLESS and Trojan share the [HTTP/2 gRPC transport](protocols.md#grpc-over-http2). [XHTTP](protocols.md#vless-over-xhttp) is specific to VLESS. VLESS Vision requires raw TCP with TLS 1.3 or REALITY. See the [protocol matrix](protocols.md#protocols) for the full list of protocols and tested combinations.

### Config import

| Format | Detection |
|--------|-----------|
| Clash YAML | `proxies` |
| V2Ray JSON | `outbounds` |
| Base64 lines | URI per line |
| Single URIs | `ss://`, `vmess://`, etc. |

### Platforms

GPUI: Windows, macOS, Linux. CLI: servers and Merlin routers. rustls reduces native TLS deps.
