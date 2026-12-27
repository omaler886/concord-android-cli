#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
ndk=${ANDROID_NDK_ROOT:?Set ANDROID_NDK_ROOT to the Linux Android NDK 28.2.13676358}
tc="$ndk/toolchains/llvm/prebuilt/linux-x86_64"
target=aarch64-linux-android
api=24
RUSTUP_TOOLCHAIN=$(python3 -c 'import tomllib; print(tomllib.load(open("rust-toolchain.toml", "rb"))["toolchain"]["channel"])')
export RUSTUP_TOOLCHAIN
export ANDROID_NDK_HOME="$ndk"
export CC_aarch64_linux_android="$tc/bin/${target}${api}-clang"
export CXX_aarch64_linux_android="${CC_aarch64_linux_android}++"
export AR_aarch64_linux_android="$tc/bin/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-lc++abi -C link-arg=-Wl,-z,max-page-size=16384"
resource=$("$CC_aarch64_linux_android" -print-resource-dir)
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="--sysroot=$tc/sysroot --target=$target$api -isystem $resource/include"
export BORING_BSSL_RUST_CPPLIB=c++_static
export CFLAGS_aarch64_linux_android=-DNDEBUG CXXFLAGS_aarch64_linux_android=-DNDEBUG
export CMAKE_TOOLCHAIN_FILE_aarch64_linux_android="$PWD/android-cli/toolchain.cmake"
CONCORD_VERSION=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
export CONCORD_VERSION
variant=CLI
if [[ -f android-cli/SMART-NOTICES.txt ]]; then variant=Smart; fi
export ANDROID_CLI_LABEL="$variant-$(git rev-parse --short=12 HEAD)"
test -x "$CC_aarch64_linux_android"
test -s assets/ca-certificates.crt || { echo "Install the pinned CA bundle first" >&2; exit 1; }
echo "a41b5d356aea97a529fe27e0f7316d2f9d946d75927476cf9cf1b90637d00505  assets/ca-certificates.crt" | sha256sum -c -
cargo build --release --locked --target "$target" -p concord-desktop --bin concord
binary="${CARGO_TARGET_DIR:-target}/$target/release/concord"
out="${OUT_DIR_CLI:-dist-android-cli}"
mkdir -p "$out"
install -m 755 "$binary" "$out/concord"
python3 android-cli/verify_elf.py "$out/concord"
git rev-parse HEAD > "$out/SOURCE_COMMIT"
docs=(LICENSE THIRD_PARTY_NOTICES.md android-cli/example.yaml android-cli/USAGE.md)
if [[ -f android-cli/SMART-NOTICES.txt ]]; then docs+=(android-cli/SMART-NOTICES.txt); fi
cp "${docs[@]}" "$out/"
(cd "$out" && sha256sum concord SOURCE_COMMIT "${docs[@]##*/}" > SHA256SUMS)
