#!/usr/bin/env bash
# Build the two Linux binaries used by tests/lan.py from a macOS checkout.
set -eu
cd "$(dirname "$0")/.."

host=$(rustc -vV | awk '/^host:/ { print $2 }')
ar=${LLVM_AR:-"$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-ar"}
if [ ! -x "$ar" ]; then
    ar=$(command -v llvm-ar || true)
fi
if [ -z "$ar" ]; then
    echo "Install rustup component llvm-tools-preview or set LLVM_AR to the llvm-ar executable." >&2
    exit 1
fi

# ring uses standalone C/assembly without a glibc or macOS SDK on Linux.
export CC_x86_64_unknown_linux_musl=clang AR_x86_64_unknown_linux_musl="$ar"
export CC_aarch64_unknown_linux_musl=clang AR_aarch64_unknown_linux_musl="$ar"
export CFLAGS_x86_64_unknown_linux_musl="-ffreestanding -U__musl__ -nostdlibinc -DRING_CORE_NOSTDLIBINC=1"
export CFLAGS_aarch64_unknown_linux_musl="-ffreestanding -U__musl__"
cargo build --release --locked -p kura
cargo build --release --locked -p kura \
    --target aarch64-unknown-linux-musl --target x86_64-unknown-linux-musl \
    --config 'target.aarch64-unknown-linux-musl.linker="rust-lld"' \
    --config 'target.x86_64-unknown-linux-musl.linker="rust-lld"'
