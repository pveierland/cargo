#!/usr/bin/env bash
# Build both Cargos with the same compiler, flags and system libraries.
set -euo pipefail
source_root=$(cd "$(dirname "$0")/../.." && pwd)
work=$PWD
export CFG_RELEASE_CHANNEL=nightly
export CARGO_HOME="$PWD/registry"
export HOME="$PWD/home"
mkdir -p "$HOME" tools

checkout() {
    git init -q "$2"
    git -C "$2" fetch -q --depth=1 "https://github.com/$1.git" "$3"
    git -C "$2" checkout -q --detach FETCH_HEAD
    test "$(git -C "$2" rev-parse HEAD)" = "$3"
}

# Do not share target directories between different sources of Cargo.
build() {
    local src=$1 binary=$2 dest=$3
    (cd "$src" && cargo build --release --locked -p "$binary" --bin "$binary" --target-dir "$work/build-$dest")
    install -D "build-$dest/release/$binary" "tools/$dest/$binary"
}

if [[ ${1-all} == upstream || ${1-all} == all ]]; then
    checkout rust-lang/cargo upstream 547f5f31a464845475af9b51faf3260e3c292762
    build upstream cargo upstream
    tools/upstream/cargo -V
fi
if [[ ${1-all} == fork || ${1-all} == all ]]; then
    bwrap_path="$(command -v bwrap)"
    CFG_BWRAP="$bwrap_path" build "$source_root" cargo fork
    tools/fork/cargo -V
    if [[ -n ${GITHUB_SHA:-} ]]; then
        # Check the revision embedded by build.rs before packaging. Strip
        # workspace outputs so CI only saves compiled dependencies.
        tools/fork/cargo -Vv | grep -Fx "commit-hash: $GITHUB_SHA"
        (cd "$source_root" && cargo clean --release --workspace --locked --target-dir "$work/build-fork")
    fi
fi
if [[ ${1-all} != provider && ${1-all} != all ]]; then
    exit 0
fi

provider=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["nodes"]["casita"]["locked"]["rev"])' "$source_root/flake.lock")
checkout pveierland/casita casita "$provider"
cp casita/nix/Cargo.lock casita/Cargo.lock
# Casita's locked branches crate uses an intrinsic removed on nightly.
nix build --no-write-lock-file "$source_root#benchmark-stable" -o stable
export PATH="$PWD/stable/bin:$PATH"
build casita casita-cargo-storage provider
printf '%s\n' "$provider" > tools/provider/revision

# Use the same launcher as the Nix package, with paths inside the runner.
LAUNCHER_CARGO=/tools/fork/cargo \
LAUNCHER_INSTALL="$(command -v install)" \
LAUNCHER_PROVIDER=/tools/provider/casita-cargo-storage \
    rustc --edition=2024 -O "$source_root/nix/cargo-casita.rs" -o tools/cargo-casita
bash "$source_root/nix/test-cargo-casita.sh" "$source_root/nix/cargo-casita.rs"
