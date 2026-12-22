# Getting started

## Install

### Pre-built binaries

Download from [GitHub Releases](https://github.com/sockrockets/sockrocket/releases):

| Platform | CLI | GUI |
|----------|-----|-----|
| Linux x86_64 | `sockrocket-cli-linux-x86_64` | `sockrocket-linux-x86_64.tar.gz` |
| Linux aarch64 | `sockrocket-cli-linux-aarch64` | `sockrocket-linux-aarch64.tar.gz` |
| macOS x86_64 | `sockrocket-cli-macos-x86_64` | `sockrocket-macos-x86_64.dmg` |
| macOS arm64 | `sockrocket-cli-macos-aarch64` | `sockrocket-macos-aarch64.dmg` |
| Windows x86_64 | `sockrocket-cli-windows-x86_64.exe` | `sockrocket-windows-x86_64.zip` |

---

## Desktop app

Quit any older instance before upgrading so it releases the proxy ports and TUN routes.

| Platform | Start the app | System proxy and optional TUN |
| --- | --- | --- |
| macOS | Open the DMG, drag Sockrocket to Applications and launch it there. | System proxy settings apply to supported active network services. TUN may prompt for administrator approval and restart the app. |
| Windows | Extract the ZIP and open `Sockrocket.exe`. | The system proxy uses the current user's WinINet settings. TUN requires administrator approval and uses the bundled Wintun driver. |
| Linux | Extract the archive and run `./sockrocket` in a graphical session with a Vulkan driver. Run `./install.sh` for a menu entry. | Automatic proxy setup uses GNOME `gsettings`. On other desktops, configure apps manually. TUN needs `/dev/net/tun`, `ip` from iproute2 and permission to change routes. |

### First connection

1. In **Subscriptions**, paste your subscription URL and choose **Import subscription**. For individual node links, use **Import text**, **Import file…** or **Import from clipboard**. Local imports accept up to 8 MiB of UTF-8 text and add usable nodes without replacing your list. A subscription URL read from the clipboard still needs confirmation.
2. Choose a node in **Nodes**, then select **Connect** in **Overview**.
3. Wait for verification and check the system proxy status separately. If verification fails, choose **Retry verification** or switch nodes. The local ports can be listening even when the check fails.

By default, Sockrocket sets the system proxy after verification. To configure an app manually, click **HTTP** or **SOCKS5** in the status bar while the listener is running to copy its URL. Enable **TUN** only if you need broader traffic coverage. On macOS and Windows, approve or cancel the permission request in the system dialog.

**Settings** also enables **Restore connection on launch** by default. Disconnect before quitting to start offline next time. See [desktop preferences and state files](./configuration.md#desktop-preferences-and-state-files).

Open the command palette with `Cmd+K` on macOS or `Ctrl+K` on Windows and Linux. Use `Cmd+Shift+C` or `Ctrl+Shift+C` to connect or disconnect.

In rule mode, a rule exit can be the global node, one node, or a node group. See [Routing](./routing.md).

---

## Command line

The desktop app creates its own state file. The following steps are for the CLI. Stop the desktop connection before using the same ports in the CLI.

### Generate a default config

```bash
sockrocket-cli --init config.yaml
```

### Minimal example

```yaml
listen_addr: "127.0.0.1"
socks_port: 1080
http_port: 1087

subscriptions:
  - name: "My subscription"
    url: "https://example.com/subscribe?token=xxx"
    format: "auto"

nodes:
  - name: "My-SS"
    server: "your-server.com"
    port: 8388
    protocol:
      type: shadowsocks
      cipher: aes-256-gcm
      password: "your-password"

active_node: 0
```

### Run the CLI

```bash
sockrocket-cli config.yaml
```

Listens on:

- **SOCKS5** — `127.0.0.1:1080`
- **HTTP proxy** — `127.0.0.1:1087`

Stop with `Ctrl+C`.

---

## Verify connectivity

With either client running, test the default listeners separately. Use `curl.exe` in Windows PowerShell. Substitute your configured addresses and ports if they differ.

```bash
curl -x socks5h://127.0.0.1:1080 https://example.com -I
curl -x http://127.0.0.1:1087 https://example.com -I
```

---

## Next steps

- [Configuration](./configuration.md)
- [Protocols](./protocols.md)
- [Development](./development.md)
