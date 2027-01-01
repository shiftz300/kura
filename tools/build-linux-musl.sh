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
    --target x86_64-unknown-linux-musl \
    --config 'target.x86_64-unknown-linux-musl.linker="rust-lld"'

# The ARM NEON implementation uses standard C headers. Keep a portable
# cross-build available when the machine has only Apple's SDK installed.
arm_flags=(--target aarch64-unknown-linux-musl)
if [ -n "${MUSL_ARM64_INCLUDE:-}" ]; then
    test -f "$MUSL_ARM64_INCLUDE/bits/alltypes.h" || { echo "Expected AArch64 musl headers" >&2; exit 1; }
    export CFLAGS_aarch64_unknown_linux_musl="$CFLAGS_aarch64_unknown_linux_musl -isystem $MUSL_ARM64_INCLUDE"
else
    arm_flags+=(--features blake3/pure)
    echo "No MUSL_ARM64_INCLUDE set, using portable ARM64 BLAKE3." >&2
fi
cargo build --release --locked -p kura \
    --config 'target.aarch64-unknown-linux-musl.linker="rust-lld"' \
    "${arm_flags[@]}"
