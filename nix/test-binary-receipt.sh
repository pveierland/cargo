#!/usr/bin/env bash
# Require real receipt support under the benchmark service's Nix tools.
set -euo pipefail
cargo=$(realpath "${1:?expected the path to Cargo}")
root=$(mktemp -d --tmpdir="$PWD")
trap 'rm -rf "$root"' EXIT
export HOME="$root" CARGO_HOME="$root/home"
export CARGO_LOG=cargo::context::virtual_paths::proof=debug
# Match the replay worker. The enclosing service still enforces its CPU quota.
unset CARGO_BUILD_JOBS CARGO_TERM_COLOR
mkdir -p "$CARGO_HOME" "$root/source/src" "$root/source/base/src"
cd "$root/source"
cat > Cargo.toml <<'MANIFEST'
[workspace]
members = ["base"]
[package]
name = "app"
version = "1.0.0"
edition = "2024"
[dependencies]
base = { path = "base" }
MANIFEST
printf '[package]\nname="base"\nversion="1.0.0"\nedition="2024"\n' > base/Cargo.toml
echo 'pub const VALUE: u8 = 42;' > base/src/lib.rs
echo 'fn main() { let _: u8 = base::VALUE; }' > src/main.rs
"$cargo" generate-lockfile --offline
graph=$("$cargo" -Zvirtual-paths vfs --export)
cd "$root"
for expected in 'recorded virtual command receipt' 'hit=true'; do
    if ! "$cargo" -Zvirtual-paths vfs --replay "$graph" --reuse-check -- check -q --frozen --bin app \
        >stdout 2>stderr || ! grep -Fq "$expected" stderr; then
        cat stderr >&2
        echo "Expected binary receipt trace: $expected" >&2
        exit 1
    fi
done
