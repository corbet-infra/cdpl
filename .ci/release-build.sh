#!/usr/bin/env bash
# The files of a cdpl release, made by the release run (`cidr release build`; the tests ran on the commit):
#   nixdeploy-v<version>-x86_64-unknown-linux-musl   one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld)
#   nixdeploy-publisher-v<version>.py                the publisher's queue worker (python3, standard library only)
#   nixdeploy-publication-v<version>.sh              the build side's descriptor helpers (POSIX sh + jq), sourced by the builder
#   fleet-wait-v<version>                            the wait tool (bash, git, curl, jq)
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages: map every local prefix to a neutral one, so the binary names no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"
# ring compiles C for the musl target: the host C compiler does (the release run passes no CC_* and the runner need not
# carry a musl cross compiler); its objects name no build path either.
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo"
cargo build --locked --release --target "$target"

out="$CIDR_RELEASE_DIR/nixdeploy-v${CIDR_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/nixdeploy" "$out"
# The release must be a static binary that runs anywhere and answers with the released version.
kind=$(file -b "$out")
grep -q 'static' <<< "$kind" || { echo "nixdeploy is not statically linked: $kind" >&2; exit 1; }
[ "$(env -i "$out" --version)" = "nixdeploy $CIDR_RELEASE_VERSION" ] || { echo "nixdeploy --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in the binary" >&2; exit 1; fi

install -m 0644 publisher/nixdeploy-publisher.py "$CIDR_RELEASE_DIR/nixdeploy-publisher-v${CIDR_RELEASE_VERSION}.py"
install -m 0644 publisher/nixdeploy-publication.sh "$CIDR_RELEASE_DIR/nixdeploy-publication-v${CIDR_RELEASE_VERSION}.sh"
install -m 0755 fleet-wait/fleet-wait "$CIDR_RELEASE_DIR/fleet-wait-v${CIDR_RELEASE_VERSION}"
