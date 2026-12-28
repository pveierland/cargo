#!/usr/bin/env bash
# Linux x86-64 release assets. Verify before unpacking. Keep helper binaries together.
set -euo pipefail
release() {
    local name=$1 repo=$2 version=$3 asset=$4 digest=$5
    curl --fail --silent --show-error --location --retry 3 \
        "https://github.com/$repo/releases/download/v$version/$asset.tar.gz" -o "$name.tar.gz"
    echo "$digest  $name.tar.gz" | sha256sum -c -
    mkdir -p "tools/$name"
    tar -xzf "$name.tar.gz" -C "tools/$name"
    # GNU release executables expect /lib64/ld-linux*, which NixOS lacks.
    # Leave static binaries and the compiler plugins byte-for-byte intact.
    while IFS= read -r -d '' file; do
        if patchelf --print-interpreter "$file" >/dev/null 2>&1; then
            patchelf --set-interpreter "$BENCH_LOADER" --add-rpath "$BENCH_LIBS" "$file"
        fi
    done < <(find "tools/$name" -type f -executable -print0)
    echo "$version" > "tools/$name/version"
}

release kache kunobi-ninja/kache 2.6.1 kache-x86_64-unknown-linux-musl \
    3a7632357b7eaa6f470bd6ed157cab92be81681c56999d5a966d721c390a9e03
release trucker alfredjeanlab/trucker 1.0.3 trucker-linux-x86_64 \
    c6ca7c03c1d6780fb7e67cdc1afed07f35624b3f7e22076affa6c1b932ddee6f
release mbx jdx/mr-boxington 2.6.1 mbx-x86_64-unknown-linux-gnu \
    312a9c80a47797055e9f6ceea6cc714dc4e649a0ff835ca004abac51fe2fe53b
release mitts alex09x/mitts 0.6.13 mitts-v0.6.13-x86_64-unknown-linux-gnu \
    0f0995e60f36b6cce9d2c4fc925aff7a60cf9e698a8e9d999382f1dab2036263
release sccache mozilla/sccache 0.23.0 sccache-v0.23.0-x86_64-unknown-linux-musl \
    14a7dbbc66390341a5107c442d01e2c79b384d9730eaa5e480c7fbb75133fecb
release forge 0xtlt/forge 0.2.4 forge-v0.2.4-x86_64-unknown-linux-gnu \
    6b0e6654b2be9ce35cd112b078bda54972a7f4a0f5c24d34181b5aef10d503fd
release whizzler WhizzleWhizzle/whizzler 1.0.5 whizzler-v1.0.5-x86_64-unknown-linux-gnu \
    a252aa1b5144cb8497926ba37b3545a371c562b97fbae0b320273f4fc1116dfa
