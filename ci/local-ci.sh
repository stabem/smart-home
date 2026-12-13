#!/usr/bin/env sh
set -eu
npm run typecheck
npm run lint
npm run test

# Rust. The app crate embeds the built renderer, so build it first.
# SMART_HOME_CARGO_SCOPE="-p smart-home-core" checks only the GUI-free crate (machines without WebView).
manifest=src-tauri/Cargo.toml
scope="${SMART_HOME_CARGO_SCOPE:---workspace}"
[ "$scope" != "--workspace" ] || npm run build:renderer
cargo fmt --manifest-path "$manifest" --all --check
# shellcheck disable=SC2086
cargo clippy --manifest-path "$manifest" $scope --all-targets -- -D warnings
# shellcheck disable=SC2086
cargo test --manifest-path "$manifest" $scope
