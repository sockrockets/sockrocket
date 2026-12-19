#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
export ANDROID_HOME
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_HOME"/ndk/* 2>/dev/null | sort | tail -1)}"
if [[ -d /opt/homebrew/opt/openjdk@17/bin ]]; then
  export PATH="/opt/homebrew/opt/openjdk@17/bin:$PATH"
fi
export PATH="$HOME/.cargo/bin:$PATH"

if [[ -z "${ANDROID_NDK_HOME}" || ! -d "${ANDROID_NDK_HOME}" ]]; then
  echo "Android NDK not found. Set ANDROID_NDK_HOME." >&2
  exit 1
fi

rustup target add aarch64-linux-android >/dev/null
mkdir -p "$ROOT/android/app/src/main/jniLibs"

cd "$ROOT"
cargo ndk -t arm64-v8a -P 26 -o android/app/src/main/jniLibs build -p sockrocket-android --release
# boringtun also emits a cdylib; the Android app only loads sockrocket_android.
rm -f "$ROOT/android/app/src/main/jniLibs/"*/libboringtun.so

cd "$ROOT/android"
if [[ ! -x ./gradlew ]]; then
  gradle wrapper --gradle-version 8.11.1
fi
./gradlew assembleDebug

echo "APK: $ROOT/android/app/build/outputs/apk/debug/app-debug.apk"
