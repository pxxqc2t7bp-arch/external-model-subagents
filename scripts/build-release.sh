#!/usr/bin/env bash
# Keep the installer and the size gate on the same single-file release build.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Only the compact distribution needs Cargo's unstable build-std flag.
toolchain=nightly-2026-11-25
if ! root=$(rustup run "$toolchain" rustc --print sysroot 2>/dev/null) ||
   [[ ! -f "$root/lib/rustlib/src/rust/library/Cargo.toml" ]]; then
  echo "Installing $toolchain with rust-src for the compact release build" >&2
  rustup toolchain install "$toolchain" --profile minimal --component rust-src --no-self-update >&2
fi

host=$(rustup run "$toolchain" rustc -vV | awk '/^host:/ {print $2}')
std=( -Zbuild-std=std,panic_unwind -Zbuild-std-features=optimize_for_size,panic-unwind )
if [[ "$host" == x86_64-unknown-linux-gnu ]]; then
  # ELF unwinding tables exceed the 1 MiB budget on this target.
  export CARGO_PROFILE_RELEASE_PANIC=abort
  std=( -Zbuild-std=std,panic_abort -Zbuild-std-features=optimize_for_size )
fi

target_dir="${CARGO_TARGET_DIR:-target}"
[[ "$target_dir" = /* ]] || target_dir="$PWD/$target_dir"
rustup run "$toolchain" cargo build --release --locked --bin ext-models-mcp \
  --target-dir "$target_dir" --target "$host" "${std[@]}" >&2
printf '%s\n' "$target_dir/$host/release/ext-models-mcp"
