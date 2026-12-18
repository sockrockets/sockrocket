# Shared by the local and cross ARM64 builds.
# Optimize the CLI management code for size. Keep the core forwarding and
# protocol crates at the workspace optimization level.
merlin_arm64_cargo_flags=(
  --config 'profile.release.package.sockrocket-cli.opt-level="z"'
  --config 'profile.release.package.serde_yaml.opt-level="z"'
  --config 'profile.release.package.unsafe-libyaml.opt-level="z"'
  --config 'profile.release.package.regex-syntax.opt-level="z"'
  --config 'profile.release.package.regex-automata.opt-level="z"'
  # Configuration, subscription downloads, and diagnostics are off the relay path.
  --config 'profile.release.package.brotli-decompressor.opt-level="z"'
  --config 'profile.release.package.brotli.opt-level="z"'
  --config 'profile.release.package.url.opt-level="z"'
  --config 'profile.release.package.idna.opt-level="z"'
  --config 'profile.release.package.serde_json.opt-level="z"'
  --config 'profile.release.package.icu_normalizer.opt-level="z"'
  --config 'profile.release.package.tracing-subscriber.opt-level="z"'
  --config 'profile.release.package.chrono.opt-level="z"'
  --config 'profile.release.package.miniz_oxide.opt-level="z"'
  # Downloads and DNS-over-HTTPS use reqwest, separate from proxy forwarding.
  --config 'profile.release.package.reqwest.opt-level="z"'
  # Use the same virtual source root for cross builds and key the dependency
  # cache separately from a build with unmodified source paths.
  --config 'target.aarch64-unknown-linux-musl.rustflags=["--remap-path-prefix=/project=/src"]'
  --config 'build.rustc-wrapper="tools/merlin-rustc-paths.sh"'
)

# Keep O3 on the forwarding path and fold address-insignificant sections.
merlin_arm64_flags=(
  -C llvm-args=--inline-threshold=80
  # Share repeated AArch64 instruction sequences after inlining.
  -C llvm-args=--enable-machine-outliner=always
  # Each helper typically adds 20 bytes of unwind data and an 8-byte index
  # entry on ARM64 musl. Require enough code savings to cover both.
  -C llvm-args=--outliner-benefit-threshold=36
  -C llvm-args=--addrsig
  -C link-arg=--icf=safe
  -C link-self-contained=yes
  -C strip=none
)
