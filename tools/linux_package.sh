#!/usr/bin/env bash
# Pack the Linux GUI into a portable/installable tar.gz with icons + .desktop.
#
# Usage:
#   tools/linux_package.sh <gui-binary> <version> <arch-label> <out-tar.gz>
#
# Example:
#   tools/linux_package.sh target/release/sockrocket 0.1.0 x86_64 \
#     dist/sockrocket-linux-x86_64.tar.gz
set -euo pipefail

BIN="${1:?gui binary path required}"
VERSION="${2:?version required}"
ARCH="${3:?arch label required (x86_64|aarch64)}"
OUT="${4:?output .tar.gz path required}"

if [[ ! "$VERSION" =~ ^[0-9][0-9A-Za-z.+-]*$ || ! "$ARCH" =~ ^(x86_64|aarch64)$ ]]; then
  echo "error: invalid version or architecture" >&2
  exit 1
fi
if [[ ! -s "$BIN" || ! -f "$BIN" ]]; then
  echo "error: binary not found: $BIN" >&2
  exit 1
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ASSETS="$ROOT/crates/sockrocket-gui/assets"
if [[ ! -d "$ASSETS" ]]; then
  echo "error: missing assets: $ASSETS" >&2
  exit 1
fi

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/sockrocket-linux.XXXXXX")"
cleanup() { rm -rf "$STAGE"; }
trap cleanup EXIT

DIR_NAME="Sockrocket-${VERSION}-linux-${ARCH}"
PKG="$STAGE/$DIR_NAME"
mkdir -p "$PKG/icons/hicolor"

cp "$BIN" "$PKG/sockrocket"
chmod +x "$PKG/sockrocket"
cp "$ROOT/LICENSE" "$ASSETS"/fonts/LICENSE-*.txt "$PKG/"

# Freedesktop icon theme layout
for size in 16 32 48 64 128 256 512; do
  src="$ASSETS/icon-${size}.png"
  mkdir -p "$PKG/icons/hicolor/${size}x${size}/apps"
  cp "$src" "$PKG/icons/hicolor/${size}x${size}/apps/sockrocket.png"
done

# Desktop entry — Icon=sockrocket resolves after install.sh copies into hicolor.
cat > "$PKG/Sockrocket.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Sockrocket
GenericName=Proxy Client
Comment=Cross-platform proxy client (Shadowsocks, VMess, VLess, Trojan, TUIC, Hysteria2)
Exec=sockrocket
Icon=sockrocket
Terminal=false
Categories=Network;
StartupNotify=false
Keywords=proxy;vpn;socks;shadowsocks;
EOF

# Shared path resolution is copied into both scripts so either can run alone.
cat > "$STAGE/common" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
# A custom PREFIX owns the entire install. Otherwise respect XDG_DATA_HOME.
if [[ -n "${PREFIX:-}" ]]; then
  DATA="$PREFIX/share"
else
  PREFIX="$HOME/.local"
  DATA="${XDG_DATA_HOME:-$PREFIX/share}"
fi
if [[ "$PREFIX" != /* || "$DATA" != /* || "$PREFIX" =~ [[:cntrl:]] || "$DATA" =~ [[:cntrl:]] ]]; then
  echo 'PREFIX and XDG_DATA_HOME must be absolute paths without control characters.' >&2
  exit 1
fi
BINARY="$PREFIX/bin/sockrocket"
DESKTOP="$DATA/applications/Sockrocket.desktop"
ICONS="$DATA/icons/hicolor"
refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DATA/applications" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$ICONS" >/dev/null 2>&1 || true
  fi
}
EOF

cp "$STAGE/common" "$PKG/install.sh"
cat >> "$PKG/install.sh" <<'EOF'
HERE="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$PREFIX/bin" "$DATA/applications"
# Quote the executable as one Exec argument. Desktop entries first decode
# backslashes, then parse Exec quoting and expand percent field codes.
exe=${BINARY//\\/\\\\}
exe=${exe//\"/\\\"}
exe=${exe//\$/\\\$}
exe=${exe//\`/\\\`}
exe=${exe//\\/\\\\}
exe=${exe//%/%%}
tmp_desktop="$(mktemp "$DESKTOP.XXXXXX")"
trap 'rm -f "$tmp_desktop"' EXIT
{
  while IFS= read -r line; do
    if [[ "$line" == Exec=* ]]; then
      printf 'Exec="%s"\n' "$exe"
    else
      printf '%s\n' "$line"
    fi
  done < "$HERE/Sockrocket.desktop"
} > "$tmp_desktop"
chmod 644 "$tmp_desktop"

install -m 755 "$HERE/sockrocket" "$BINARY"
for icon in "$HERE"/icons/hicolor/*/apps/sockrocket.png; do
  target="$ICONS/${icon#"$HERE/icons/hicolor/"}"
  mkdir -p "$(dirname "$target")"
  install -m 644 "$icon" "$target"
done
mv -f "$tmp_desktop" "$DESKTOP"
refresh_caches
echo "Installed Sockrocket to $BINARY"
echo "Desktop entry: $DESKTOP"
echo "Launch from the app menu, or run \"$BINARY\"."
EOF
chmod +x "$PKG/install.sh"

cp "$STAGE/common" "$PKG/uninstall.sh"
cat >> "$PKG/uninstall.sh" <<'EOF'
rm -f "$BINARY" "$DESKTOP"
for size in 16 32 48 64 128 256 512; do
  rm -f "$ICONS/${size}x${size}/apps/sockrocket.png"
done
refresh_caches
echo "Removed Sockrocket from $PREFIX. Your configuration was kept."
EOF
chmod +x "$PKG/uninstall.sh"

cat > "$PKG/README.txt" <<EOF
Sockrocket ${VERSION} (Linux ${ARCH})
====================================

Quick start (portable):
  ./sockrocket

Install for the current user (adds an app menu icon):
  ./install.sh

Uninstall (keeps your configuration):
  ./uninstall.sh

The executable goes into ~/.local/bin and the menu entry and icons into
XDG_DATA_HOME (default ~/.local/share). For a custom location set PREFIX
to the same absolute directory for both install and uninstall.

Start in a graphical session with a Vulkan driver. TUN additionally requires
/dev/net/tun, the ip command and network administration privileges.
Settings are in XDG_CONFIG_HOME/sockrocket (default ~/.config/sockrocket).
Do not share gui-state.yaml. It can contain subscription and node credentials.

Default listeners:
  SOCKS5  127.0.0.1:1080
  HTTP    127.0.0.1:1087

Docs: https://github.com/sockrockets/sockrocket
EOF

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
tar -C "$STAGE" -czf "$OUT" "$DIR_NAME"
echo "Built: $OUT"
