#!/usr/bin/env bash
# Build the ARM64 native library and a locally signed debug APK.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ABI=arm64-v8a
LIB=libsockrocket_android.so
fail() { echo "Android build: $*" >&2; exit 1; }
usage() {
  echo "Usage: tools/build-android.sh [--offline] [--native-only] | --verify APK"
}
offline=false
native_only=false
verify=
while [[ $# -gt 0 ]]; do
  case "$1" in
    --offline) offline=true ;;
    --native-only) native_only=true ;;
    --verify)
      [[ $# -eq 2 && -f "$2" ]] || fail "--verify requires an existing APK"
      verify="$2"
      shift ;;
    --help|-h) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
  shift
done

export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
if [[ -z "${JAVA_HOME:-}" && -d /opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home ]]; then
  export JAVA_HOME=/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home
fi
if [[ -n "${JAVA_HOME:-}" ]]; then
  export PATH="$JAVA_HOME/bin:$PATH"
fi
ANDROID_HOME="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [[ -z "$ANDROID_HOME" && -f "$ROOT/android/local.properties" ]]; then
  ANDROID_HOME="$(sed -n 's/^sdk\.dir=//p' "$ROOT/android/local.properties")"
fi
if [[ -z "$ANDROID_HOME" ]]; then
  ANDROID_HOME="$HOME/Android/Sdk"
  [[ ! -d "$HOME/Library/Android/sdk" ]] || ANDROID_HOME="$HOME/Library/Android/sdk"
fi
export ANDROID_HOME
[[ -d "$ANDROID_HOME" ]] || fail "Set ANDROID_HOME to the Android SDK directory."
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-${ANDROID_NDK:-}}}"
if [[ -z "$ANDROID_NDK_HOME" ]]; then
  for candidate in "$ANDROID_HOME"/ndk/*; do
    [[ ! -e "$candidate/source.properties" ]] || ANDROID_NDK_HOME="$candidate"
  done
fi
[[ -d "$ANDROID_NDK_HOME" ]] || fail "Install the NDK or set ANDROID_NDK_HOME."
readelf=("$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin/llvm-readelf)
[[ -x "${readelf[0]}" ]] || fail "NDK llvm-readelf not found in $ANDROID_NDK_HOME."
stage="$(mktemp -d "${TMPDIR:-/tmp}/sockrocket-android.XXXXXX")"
trap 'rm -rf "$stage"' EXIT

# cargo-ndk 4.1.2 sets the 16 KiB linker option on NDK 27 and earlier.
# Check the built ELF, including builds using a different linker or toolchain.
check_library() {
  local info align
  [[ -s "$1" ]] || fail "Missing $LIB"
  info="$("${readelf[0]}" -h -l -W --dyn-syms "$1")"
  grep -Eq 'Machine:[[:space:]]+AArch64' <<< "$info" || fail "Expected ARM64 ELF"
  grep -Eq 'FUNC.*GLOBAL.* ANativeActivity_onCreate$' <<< "$info" || fail "Missing NativeActivity entry point"
  grep -Eq '^[[:space:]]*LOAD[[:space:]]' <<< "$info" || fail "No loadable ELF segments"
  while read -r align; do
    (( align >= 16384 )) || fail "ELF LOAD alignment $align is below 16 KiB"
  done < <(awk '$1 == "LOAD" { print $NF }' <<< "$info")
}

check_apk() {
  local apk="$1" libraries badging
  [[ -s "$apk" ]] || fail "Missing APK: $apk"
  "$build_tools/apksigner" verify "$apk"
  "$build_tools/zipalign" -c -P 16 4 "$apk"
  badging="$("$build_tools/aapt" dump badging "$apk")"
  grep -q "^package: name='app.sockrocket' " <<< "$badging" || fail "Unexpected application ID"
  grep -q "^sdkVersion:'26'$" <<< "$badging" || fail "Unexpected minimum SDK"
  libraries="$(unzip -Z1 "$apk" | awk '/\.so$/')"
  [[ "$libraries" == "lib/$ABI/$LIB" ]] || fail "Expected exactly lib/$ABI/$LIB in the APK, got: $libraries"
  unzip -p "$apk" "$libraries" > "$stage/packaged.so"
  check_library "$stage/packaged.so"
  printf 'Verified %s\n%s\n' "$apk" "${badging%%$'\n'*}"
}

if ! $native_only || [[ -n "$verify" ]]; then
  build_tools="$ANDROID_HOME/build-tools/${ANDROID_BUILD_TOOLS_VERSION:-35.0.0}"
  for tool in java unzip; do
    command -v "$tool" >/dev/null || fail "Install $tool (the build uses JDK 17)."
  done
  for tool in aapt zipalign apksigner; do
    [[ -x "$build_tools/$tool" ]] || fail "Missing $build_tools/$tool. Install Android Build Tools 35 or set ANDROID_BUILD_TOOLS_VERSION."
  done
  if [[ -n "$verify" ]]; then
    check_apk "$verify"
    exit 0
  fi
  [[ -f "$ANDROID_HOME/platforms/android-35/android.jar" ]] || fail "Install Android SDK Platform 35."
fi

cd "$ROOT"
for tool in cargo cargo-ndk rustup; do
  command -v "$tool" >/dev/null || fail "Install $tool before building Android."
done
if $offline; then
  export CARGO_NET_OFFLINE=true
fi
if ! rustup target list --installed | grep -qx aarch64-linux-android; then
  ! $offline || fail "Run rustup target add aarch64-linux-android before building offline."
  rustup target add aarch64-linux-android
fi

# Stage cargo-ndk output separately. It may include other cdylibs, notably
# libboringtun.so and libboringtun-*.so, which are already linked into the app.
cargo ndk -t "$ABI" -P 26 -o "$stage" build --locked -p sockrocket-android --release
check_library "$stage/$ABI/$LIB"
jni="$ROOT/android/app/src/main/jniLibs/$ABI"
mkdir -p "$jni"
install -m 755 "$stage/$ABI/$LIB" "$jni/$LIB"
echo "Native library: $jni/$LIB"
if $native_only; then exit 0; fi

cd "$ROOT/android"
if $offline; then
  # A cold Gradle wrapper downloads its distribution even with --offline.
  version="$(sed -n 's/^distributionUrl=.*gradle-\([0-9.]*\)-bin.zip$/\1/p' gradle/wrapper/gradle-wrapper.properties)"
  cached=("${GRADLE_USER_HOME:-$HOME/.gradle}/wrapper/dists/gradle-$version-bin"/*/"gradle-$version/bin/gradle")
  [[ -x "${cached[0]}" ]] || fail "Gradle $version is not cached. Run the build once online."
  "${cached[0]}" --offline :app:assembleDebug
else
  bash ./gradlew :app:assembleDebug
fi
check_apk "$ROOT/android/app/build/outputs/apk/debug/app-debug.apk"
