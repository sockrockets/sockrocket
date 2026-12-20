#!/usr/bin/env bash
# Exercise both Linux installation layouts without changing the user's desktop.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/sockrocket-install.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT
export HOME="$scratch/test home"
export XDG_DATA_HOME="$HOME/menu data"
export XDG_CONFIG_HOME="$HOME/config"
unset PREFIX
mkdir -p "$XDG_CONFIG_HOME/sockrocket"
cfg="$XDG_CONFIG_HOME/sockrocket/gui-state.yaml"
printf 'preserve\n' >"$cfg"

for arch in x86_64 aarch64; do
  bash "$root/tools/linux_package.sh" /bin/echo 0.1.0 "$arch" "$scratch/$arch.tar.gz"
  tar -xzf "$scratch/$arch.tar.gz" -C "$scratch"
  app="$scratch/Sockrocket-0.1.0-linux-$arch"
  if [[ "$arch" == aarch64 ]]; then
    export PREFIX="$HOME/100% custom & local"
    data="$PREFIX/share"
  else
    data="$XDG_DATA_HOME"
  fi
  binary="${PREFIX:-$HOME/.local}/bin/sockrocket"
  entry="$data/applications/Sockrocket.desktop"
  icon="$data/icons/hicolor/256x256/apps/sockrocket.png"
  for run in 1 2; do
    "$app/install.sh"
    [[ -x "$binary" && -s "$icon" && -s "$app/LICENSE" ]]
    cmp /bin/echo "$binary"
    grep -Fx "Exec=\"${binary//%/%%}\"" "$entry"
  done
  "$app/uninstall.sh"
  [[ ! -e "$binary" && ! -e "$entry" && ! -e "$icon" ]]
  grep -qx preserve "$cfg"
  if PREFIX=relative "$app/install.sh"; then
    echo "Installer accepted relative path" >&2
    exit 1
  fi
done
