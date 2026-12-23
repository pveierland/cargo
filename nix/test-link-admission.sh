#!/usr/bin/env bash
# Exercise publication hints with the same immutable tool suite as the
# observed-link proof. The application must always run in its own checkout.
set -euo pipefail
cargo=$(realpath "${1:?expected the path to Cargo}")
root=$(mktemp -d --tmpdir="$PWD")
trap 'rm -rf "$root"' EXIT
export CARGO_HOME="$root/home" CARGO_TERM_COLOR=never
export CARGO_LOG=cargo::build_cache_report=debug
export CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS=true
unset CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID CARGO_STORAGE_ENDPOINT CARGO_STORAGE_PROVIDER CARGO_STORAGE_DIR
mkdir -p "$root/source/src" "$root/lib/src" "$CARGO_HOME"
cat > "$root/source/Cargo.toml" <<'MANIFEST'
[package]
name = "reader"
version = "1.0.0"
edition = "2024"
[profile.dev]
trim-paths = "all"
[dependencies]
answer = { path = "../lib" }
MANIFEST
cat > "$root/lib/Cargo.toml" <<'MANIFEST'
[package]
name = "answer"
version = "1.0.0"
edition = "2024"
MANIFEST
echo 'pub const VALUE: u32 = 42;' > "$root/lib/src/lib.rs"
cat > "$root/source/build.rs" <<'RS'
use std::{env, fs, path::PathBuf};
fn main() {
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let path = env::var("CARGO_MANIFEST_DIR").unwrap();
    fs::write(dir.join("config.log"), &path).unwrap();
    // This file sorts before the resource in dep-info but its comment is
    // not embedded in the program. Never let it mask a changed resource.
    let mode = fs::read_to_string("mode").unwrap();
    let expression = if mode.trim() == "indirect" && !std::path::Path::new("../portable-flag").exists() { r#"env!("CARGO_MANIFEST_DIR")"# } else { r#""""# };
    // The same generalized resource can be path-dependent in one
    // checkout and portable in a shorter one. Exercise repair with a
    // live, matching hint by folding the path length at compile time.
    let limit = PathBuf::from(&path).parent().unwrap().as_os_str().len() + "/portable".len();
    let binding = if mode.trim() == "portable" {
        format!(r#"if {path:?}.len() > {limit} {{ {path:?} }} else {{ "" }}"#)
    } else {
        expression.to_owned()
    };
    fs::write(dir.join("bindings.rs"), format!("// {path}\nconst ROOT: &str = {binding};\n")).unwrap();
    let portable = matches!(mode.trim(), "portable" | "indirect");
    if mode.trim() == "native" {
        println!("cargo::rustc-link-search=native={}",dir.display());
    }
    if std::path::Path::new("../directives").exists() {
        println!("cargo::rustc-env=TEST_DIRECTIVE=new");
    }
    fs::write(dir.join("resource"), if portable { "portable" } else { &path }).unwrap();
    println!("cargo::rerun-if-changed=mode");
    println!("cargo::rerun-if-changed=../portable-flag");
    println!("cargo::rerun-if-changed=../directives");
    println!("cargo::rerun-if-changed=build.rs");
}
RS
cat > "$root/source/src/main.rs" <<'RS'
include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
fn main() {
    let resource = include_str!(concat!(env!("OUT_DIR"), "/resource"));
    println!("{} {}", if ROOT.is_empty() { resource } else { ROOT }, answer::VALUE);
}
RS
run() {
    local name=$1 mode=$2 status=$3 value=$4
    local expected="$root/$name"
    cp -R "$root/source" "$root/$name"
    echo "$mode" > "$root/$name/mode"
    if [[ $name == portable || ($mode == indirect && -f $root/portable-flag) ]]; then expected=portable; fi
    (cd "$root/$name" && "$cargo" build --offline -Zbuild-cache) > "$root/$name.log" 2>&1 || {
        cat "$root/$name.log"
        exit 1
    }
    [[ $("$root/$name/target/debug/reader") == "$expected $value" ]]
    grep '"target":"reader"' "$root/$name.log" | grep -q "\"publication\":\"$status\"" || {
        cat "$root/$name.log"
        exit 1
    }
}
# Only generated files have a size limit. Even large package sources
# enter the key through the digests of the complete package snapshot.
head -c 65536 /dev/zero > "$root/source/large.bin"
run first local embedded-path 42
run again local previously-embedded-path 42
# Keep the complete application source snapshot identical across
# directive and dependency changes. Only external inputs vary.
touch "$root/directives"
run settings local embedded-path 42
run still_set local previously-embedded-path 42
rm "$root/directives"
SOURCE_DATE_EPOCH=12345 run newer local embedded-path 42
LD_LIBRARY_PATH="$(dirname "$(command -v rustc)")" run search local embedded-path 42
run repeat local previously-embedded-path 42
# An unrelated log still names the checkout. An ordinary publication
# must be attempted as soon as the actual input stops including it.
run portable portable local 42
run portable_long portable embedded-path 42
run portable_repeat portable previously-embedded-path 42
# The generated file embeds a path despite only the comment containing
# a literal checkout name. Its other bytes must invalidate the hint.
run indirect indirect embedded-path 42
run matches indirect previously-embedded-path 42
# Restore a valid version while the hint for the other variant is live.
(cd "$root/portable" && "$cargo" clean --offline --quiet && "$cargo" build --offline -Zbuild-cache) > "$root/hit.log" 2>&1 || {
    cat "$root/hit.log"
    exit 1
}
grep '"target":"reader"' "$root/hit.log" | grep -q '"outcome":"installed"' || {
    cat "$root/hit.log"
    exit 1
}
[[ $("$root/portable/target/debug/reader") == "portable 42" ]]
# A missing manifest and a missing object both require publication.
for reason in manifest-unavailable stage-error; do
    python3 - "$CARGO_HOME/storage/v2" "$reason" <<'PYTHON'
import json, re, sys
from pathlib import Path
store = Path(sys.argv[1])
reader = [(p, entry["hash"]) for p in (store / "manifests").glob("*/*")
          for name, entry in json.loads(p.read_text())["payload"]["files"].items()
          if re.fullmatch("reader(-[0-9a-f]+)?", name)]
(manifest, digest), = reader
assert re.fullmatch("[0-9a-f]{64}", digest)
if sys.argv[2] == "manifest-unavailable":
    manifest.unlink()
else:
    (store / "objects" / digest[:2] / digest[2:]).unlink()
PYTHON
    (cd "$root/portable" && "$cargo" clean --offline --quiet && "$cargo" build --offline -Zbuild-cache) > "$root/$reason.log" 2>&1 || {
        cat "$root/$reason.log"
        exit 1
    }
    grep '"target":"reader"' "$root/$reason.log" | grep -F "\"reason\":\"$reason\"" | grep -q '"publication":"local"' || {
        cat "$root/$reason.log"
        exit 1
    }
    [[ $("$root/portable/target/debug/reader") == "portable 42" ]]
done
# Identical package inputs and script directives. Only a generated
# expression changes, leaving the local path comment in place.
touch "$root/portable-flag"
run no_longer_embedded indirect local 42
# Scripts with native search paths stay on the full observation path.
run archive_one native embedded-path 42
run archive_two native embedded-path 42
echo 'pub const VALUE: u32 = 43;' > "$root/lib/src/lib.rs"
run dependency local embedded-path 43
run seen local previously-embedded-path 43
echo '// changed source' >> "$root/source/src/main.rs"
run changed local embedded-path 43
echo 'const FLAG: bool = false;' >"$root/source/src/table.in"
echo 'include!("table.in");' >> "$root/source/src/main.rs"
echo 'const _: bool = FLAG;' >> "$root/source/src/main.rs"
run included local embedded-path 43
run included_again local previously-embedded-path 43
echo 'const FLAG: bool = true;' >"$root/source/src/table.in"
run included_edit local embedded-path 43
# A procedural macro may supply unreported inputs to generated code.
mkdir -p "$root/source/expand/src"
cat > "$root/source/expand/Cargo.toml" <<'MANIFEST'
[package]
name = "expand"
version = "1.0.0"
edition = "2024"
[lib]
proc-macro = true
MANIFEST
cat > "$root/source/expand/src/lib.rs" <<'RS'
use proc_macro::TokenStream;
#[proc_macro]
pub fn empty(_: TokenStream) -> TokenStream { TokenStream::new() }
RS
echo 'expand = { path = "expand" }' >> "$root/source/Cargo.toml"
echo 'expand::empty!();' >> "$root/source/src/main.rs"
run macro_one local embedded-path 43
run macro_two local embedded-path 43
echo 'Verified path-bound output, incidental and changed resources, environment, dependencies and cache repair.'

# After a hit, a private incremental edit can avoid link observation.
# The complete request still gets a chance to restore an earlier version.
(
    export CARGO_STORAGE_DIR="$root/destination"
    mkdir -p "$CARGO_STORAGE_DIR" "$root/producer/src"
    cat > "$root/producer/Cargo.toml" <<'MANIFEST'
[package]
name = "editor"
version = "0.1.0"
edition = "2024"
[profile.dev]
incremental = true
trim-paths = "all"
[profile.edit]
inherits = "dev"
MANIFEST
    mkdir "$root/producer/tests"
    cat > "$root/producer/tests/consumer.rs" <<'RS'
#[test]
fn current_program() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_editor"))
        .output().unwrap();
    assert_eq!(output.stdout, b"eleven\n");
}
RS
    cp -R "$root/producer" "$root/editing"
    cp -R "$root/producer" "$root/another"
    cp -R "$root/producer" "$root/remote"
    cp -R "$root/producer" "$root/custom"
    network_flags=(--offline)
    build_edit() {
        local tree=$1 value=$2 evidence=$3
        shift 3
        printf 'fn main() { println!("%s"); }\n' "$value" > "$root/$tree/src/main.rs"
        (cd "$root/$tree" && "$cargo" build "${network_flags[@]}" -Zbuild-cache "$@") > "$root/edit.log" 2>&1 || {
            cat "$root/edit.log"
            exit 1
        }
        grep '"target":"editor"' "$root/edit.log" | grep -Fq "$evidence" || {
            cat "$root/edit.log"
            exit 1
        }
        [[ $("$root/$tree/target/debug/editor") == "$value" ]]
    }
    # Local storage keeps sharing edits by default. Opting out must work
    # after either a local publication or an install, without preventing
    # lookups or changing decisions when the provider becomes available.
    (
        unset CARGO_STORAGE_DIR
        export CARGO_HOME="$root/builtin-home"
        mkdir "$CARGO_HOME"
        cp -R "$root/producer" "$root/builtin"
        cp -R "$root/producer" "$root/peer"
        private=(--config build-cache.publish-edits=false)
        build_edit builtin original '"publication":"local"' "${private[@]}"
        build_edit peer original '"outcome":"installed"' "${private[@]}"
        build_edit builtin changed '"publication":"private-edit"' "${private[@]}"
        build_edit peer changed '"publication":"private-edit"' "${private[@]}"
        (cd "$root/peer" && "$cargo" build --offline -Zbuild-cache \
            --config build-cache.publish-edits=true) > "$root/fresh.log" 2>&1
        grep -Fq 'is fresh and will not be published' "$root/fresh.log"
        build_edit builtin original '"outcome":"installed"' "${private[@]}"
        build_edit builtin default '"publication":"local"'
        build_edit peer default '"outcome":"installed"'
        build_edit builtin original '"outcome":"installed"' "${private[@]}"
        build_edit builtin shared '"publication":"local"' --config build-cache.publish-edits=true
        build_edit peer original '"outcome":"installed"' "${private[@]}"
        build_edit peer verified '"publication":"local"' "${private[@]}" --config 'build-cache.verify="macros"'
        # An offline service must never establish a built-in baseline.
        endpoint=(--config "storage.endpoint='$root/absent.sock'")
        build_edit peer offline '"publication":"local"' "${private[@]}" "${endpoint[@]}"
        build_edit peer still_offline '"publication":"local"' "${private[@]}" "${endpoint[@]}"
        build_edit peer original '"outcome":"installed"' "${private[@]}"
        build_edit peer enabled '"publication":"submitted"' "${private[@]}" --config "storage.dir='$root/destination'"
        # With a provider baseline, an unreachable socket still requires
        # ordinary publication. Only the local Unix socket is configured.
        (
            network_flags=()
            build_edit peer disconnected '"publication":"queue-error"' "${private[@]}" "${endpoint[@]}"
        )
        build_edit peer enabled '"outcome":"installed"' "${private[@]}" --config "storage.dir='$root/destination'"
        build_edit peer local_again '"publication":"local"' "${private[@]}"
        build_edit peer another '"publication":"private-edit"' "${private[@]}"
    )
    build_edit producer base '"publication":"submitted"'
    build_edit editing base '"outcome":"installed"'
    build_edit editing one '"publication":"private-edit"'
    build_edit editing two '"publication":"private-edit"'
    build_edit editing base '"outcome":"installed"'
    # A clean peer still publishes an edit first built privately.
    build_edit another one '"publication":"submitted"'
    build_edit editing one '"outcome":"installed"'
    build_edit editing three '"publication":"submitted"' --config build-cache.publish-edits=true
    build_edit editing four '"publication":"submitted"' --config storage.build-cache-wait=15
    build_edit editing five '"publication":"submitted"' --config 'build-cache.verify="macros"'
    fail_edit() {
        local tree=$1
        echo 'fn main() { broken }' > "$root/$tree/src/main.rs"
        if (cd "$root/$tree" && "$cargo" build --offline -Zbuild-cache) > "$root/fail.log" 2>&1; then
            echo "expected compilation failure" >&2
            exit 1
        fi
        grep -q 'cannot find value .*broken' "$root/fail.log"
    }
    fail_edit editing
    build_edit editing retry '"publication":"private-edit"'
    fail_edit editing
    build_edit editing retry '"publication":"private-edit"' --config build-cache.publish-edits=false
    # A duplicate request from a warmed target must recompile under
    # observation before a third request can install the edit.
    build_edit another retry '"publication":"submitted"'
    build_edit producer retry '"outcome":"installed"'
    # A fresh demand hint allows an identical rebuild to try sharing.
    build_edit editing live '"publication":"private-edit"'
    fail_edit editing
    build_edit editing live '"publication":"submitted"'
    # Expire these disposable hints without waiting for the real timeout.
    build_edit editing expired '"publication":"private-edit"'
    fail_edit editing
    expire_edits() {
        find "$CARGO_HOME" -type f -path '*/.rustc-edit-demand-v1/???' \
            -print -exec touch -t 200001010000 {} + > "$root/expired"
        test -s "$root/expired"
    }
    expire_edits
    build_edit editing expired '"publication":"private-edit"'
    build_edit editing local '"publication":"private-edit"'
    build_edit another local '"publication":"private-edit"' --config build-cache.publish-edits=false
    # The next observed retry embeds its own target directory. A later
    # distinct edit should still have the local incremental baseline.
    build_edit editing "$root/another/target" '"publication":"private-edit"'
    build_edit another "$root/another/target" '"publication":"embedded-path"'
    # A rejected capture is not a deliberate private edit. Suggesting
    # a clean on a fresh build cannot make this path portable.
    (cd "$root/another" && "$cargo" build --offline -Zbuild-cache --config build-cache.publish-edits=true) > "$root/fresh.log" 2>&1
    grep '"target":"editor"' "$root/fresh.log" | grep -Fq '"outcome":"fresh"'
    if grep -Fq 'is fresh and will not be published' "$root/fresh.log"; then
        cat "$root/fresh.log"
        exit 1
    fi
    # Undoing a compiler error retries the identical request. Even a
    # rejected capture must preserve the prior successful baseline.
    fail_edit another
    build_edit another "$root/another/target" '"publication":"embedded-path"'
    fail_edit another
    build_edit another "$root/another/target" '"publication":"private-edit"' --config build-cache.publish-edits=false
    # Another rejected retry can lose its demand signal before undo.
    build_edit editing "$root/another/target/b" '"publication":"private-edit"'
    build_edit another "$root/another/target/b" '"publication":"embedded-path"'
    expire_edits
    fail_edit another
    build_edit another "$root/another/target/b" '"publication":"private-edit"'
    build_edit another different '"publication":"private-edit"'
    # A generated resource can leave an embedded-path hint for other
    # warmed checkouts. Revisit it after a successful private request.
    for tree in local_a local_b; do
        mkdir -p "$root/$tree/src"
        cp "$root/producer/Cargo.toml" "$root/$tree/"
        cat > "$root/$tree/build.rs" <<'RS'
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(dir.join("local"), std::env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap();
}
RS
        build_edit "$tree" warm '"publication":"submitted"'
    done
    build_resource() {
        local tree=$1 evidence=$2
        echo 'fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/local"))); }' > "$root/$tree/src/main.rs"
        (cd "$root/$tree" && "$cargo" build --offline -Zbuild-cache) > "$root/edit.log" 2>&1 || {
            cat "$root/edit.log"
            exit 1
        }
        grep '"target":"editor"' "$root/edit.log" | grep -Fq "$evidence" || {
            cat "$root/edit.log"
            exit 1
        }
        [[ $("$root/$tree/target/debug/editor") == "$root/$tree" ]]
    }
    build_resource local_a '"publication":"private-edit"'
    build_edit local_a warm '"outcome":"installed"'
    build_resource local_a '"publication":"embedded-path"'
    build_resource local_b '"publication":"previously-embedded-path"'
    fail_edit local_b
    build_resource local_b '"publication":"previously-embedded-path"'
    build_edit local_b next '"publication":"private-edit"'
    # The local diagnostic table is empty after importing the program.
    # Use a separate empty home with the same compiler-visible path.
    # A different CARGO_HOME is itself an observable environment change.
    mv "$CARGO_HOME" "$root/producer-home"
    mkdir "$CARGO_HOME"
    build_edit remote four '"outcome":"installed"'
    build_edit remote six '"publication":"private-edit"'
    build_edit remote four '"outcome":"installed"'

    build_edit remote seven '"publication":"private-edit"' -v
    grep -Fq 'build-cache.publish-edits = true' "$root/edit.log"
    SOURCE_DATE_EPOCH=6789 build_edit another changed_env '"publication":"submitted"'
    build_edit remote eight '"publication":"private-edit"'
    SOURCE_DATE_EPOCH=1234 build_edit remote nine '"publication":"submitted"'
    build_edit remote ten '"publication":"submitted"' --config storage.build-cache-wait=15
    build_edit remote eleven '"publication":"private-edit"'

    # A change of cache policy alone cannot rebuild a fresh program.
    for policy in build-cache.publish-edits=true storage.build-cache-wait=15; do
        (cd "$root/remote" && "$cargo" build --offline -Zbuild-cache --config "$policy") > "$root/fresh.log" 2>&1
        grep -Fq 'is fresh and will not be published' "$root/fresh.log" || {
            cat "$root/fresh.log"
            exit 1
        }
    done
    # The binary is now a dependency of the integration test.
    (cd "$root/remote" && "$cargo" test --offline -Zbuild-cache --test consumer \
        --config storage.build-cache-wait=15) > "$root/consumer.log" 2>&1 || {
        cat "$root/consumer.log"
        exit 1
    }
    grep -Fq 'cargo clean -p editor' "$root/consumer.log" || {
        cat "$root/consumer.log"
        exit 1
    }
    (cd "$root/remote" && "$cargo" clean --offline -p editor)
    build_edit remote eleven '"publication":"submitted"' --config storage.build-cache-wait=15
    build_edit another eleven '"outcome":"installed"'

    # Cleaning and sharing must address the exact profile and target.
    (
        cd "$root/custom"
        host=$(rustc -vV | sed -n 's/^host: //p')
        layout=(--target "$host" --profile edit --target-dir "$root/custom-build")
        custom_build() {
            "$cargo" build --offline -Zbuild-cache "${layout[@]}" "$@" > "$root/custom.log" 2>&1 || {
                cat "$root/custom.log"
                exit 1
            }
        }
        echo 'fn main() { println!("first"); }' > src/main.rs
        custom_build
        grep -Fq '"publication":"submitted"' "$root/custom.log"
        echo 'fn main() { println!("second"); }' > src/main.rs
        custom_build
        grep -Fq '"publication":"private-edit"' "$root/custom.log"
        custom_build --config build-cache.publish-edits=true
        grep -Fq -- '--target, --profile and --target-dir' "$root/custom.log"
        "$cargo" clean --offline -p editor "${layout[@]}"
        custom_build --config build-cache.publish-edits=true
        grep -Fq '"publication":"submitted"' "$root/custom.log"
        [[ $("$root/custom-build/$host/edit/editor") == second ]]
    )

    # A workspace test uses an ordinary dependency. Only the terminal
    # harness is private when the library changes.
    mkdir -p "$root/harness/src" "$root/harness/tests" "$root/answer/src"
    cat > "$root/harness/Cargo.toml" <<'MANIFEST'
[package]
name = "harness"
version = "0.1.0"
edition = "2024"
[profile.dev]
incremental = true
trim-paths = "all"
[dependencies]
answer = { path = "../answer" }
MANIFEST
    printf '[package]\nname="answer"\nversion="0.1.0"\nedition="2024"\n' > "$root/answer/Cargo.toml"
    echo 'fn main() { println!("{}", answer::VALUE); }' > "$root/harness/src/main.rs"
    cat > "$root/harness/tests/integration.rs" <<'RS'
#[test]
fn app_output() {
    let output = std::process::Command::new(std::env::var_os("CARGO_BIN_EXE_harness").unwrap()).output().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), answer::VALUE.to_string());
}
RS
    for value in 1 2; do
        echo "pub const VALUE: u32 = $value;" > "$root/answer/src/lib.rs"
        (cd "$root/harness" && "$cargo" test --offline --test integration -Zbuild-cache) > "$root/harness.log" 2>&1 || {
            cat "$root/harness.log"
            exit 1
        }
        [[ $("$root/harness/target/debug/harness") == "$value" ]]
        # Cargo builds the binary for the integration test, so the
        # binary is a dependency even though the user selected its package.
        grep '"target":"harness"' "$root/harness.log" | grep -Fq '"publication":"submitted"' || {
            cat "$root/harness.log"
            exit 1
        }
    done
    grep '"target":"integration"' "$root/harness.log" | grep -Fq '"publication":"private-edit"' || {
        cat "$root/harness.log"
        exit 1
    }
)
echo 'Verified private edits, cross-worktree hits, explicit publication and failure recovery.'
