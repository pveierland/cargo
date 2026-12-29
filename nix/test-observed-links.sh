#!/usr/bin/env bash
# Exercise the real Nix compiler, its linker and seccomp in a clean Cargo
# home. Run on an x86_64-linux Nix host with the fork as the argument.
set -euo pipefail
cargo=$(realpath "${1:?expected the path to Cargo}")
cc=$(command -v cc)
shell=$(command -v bash)
[[ "$cc" == /nix/store/* && "$shell" == /nix/store/* ]]
env=$(command -v env)
cat=$(command -v cat)
root=$(mktemp -d --tmpdir="$PWD")
trap 'chmod -R u+w "$root/store" 2>/dev/null || true; rm -rf "$root"' EXIT
export CARGO_HOME="$root/home"
unset CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS
export __CARGO_CASITA_OBSERVE_LINKS=1
export CARGO_TERM_COLOR=never
unset CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID CARGO_STORAGE_ENDPOINT CARGO_STORAGE_PROVIDER CARGO_STORAGE_DIR
mkdir -p "$root/store/driver/bin" "$root/search" "$root/lib" "$CARGO_HOME"
# Keep the driver's own contents fixed. The configuration it probes in
# one of the search directories is absent until the final build.
cat > "$root/store/driver/bin/cc" <<DRIVER
#!$shell
if [[ -e "$root/search/native-settings" ]]; then
    echo 'native settings appeared' >&2
    exit 1
fi
if [[ \$* == *libderive-* ]]; then
    case \$TEST_LINK_INPUT in
        direct) value=\$(<"\$TEST_PROJECT_ROOT/result") ;;
        chdir) value=\$("$env" -C "\$TEST_PROJECT_ROOT/result" "$cat" settings) || exit 1 ;;
        missing) [[ ! -e \$TEST_PROJECT_ROOT/result ]] || value=deny ;;
    esac
fi
if [[ \$value == deny ]]; then
    echo 'different workspace link input' >&2
    exit 1
fi
if [[ -n \$TEST_OUTPUT_INPUT && \$(<"\$CARGO_TARGET_DIR/settings") == deny ]]; then
    echo 'different output link input' >&2
    exit 1
fi
if [[ -n \$TEST_MOVING_CWD && -e bin/settings ]]; then
    echo 'member has new linker settings' >&2
    exit 1
fi
exec "$cc" "\$@"
DRIVER
chmod +x "$root/store/driver/bin/cc"
chmod -R a-w "$root/store/driver"
export PATH="$root/store/driver/bin:$root/search:$PATH"
printf '[storage]\nimmutable-roots = ["/nix/store", "%s/store"]\n' "$root" > "$CARGO_HOME/config.toml"
# Bubblewrap changes directory before it starts rustc. A tracked driver
# changing its own directory is different and must remain observable.
(
    export CARGO_STORAGE_BUILD_CACHE_SEED_BYTES=268435456
    for tree in seed_first seed_fresh; do
        mkdir -p "$root/$tree/src"
        cd "$root/$tree"
        printf '[package]\nname="seeded"\nversion="1.0.0"\nedition="2024"\n[profile.dev]\ntrim-paths="all"\nincremental=true\n' > Cargo.toml
        echo 'fn main() { println!("seeded"); }' > src/main.rs
        CARGO_LOG=cargo::build_cache_report=debug "$cargo" build -v --offline -Zbuild-cache > "$root/$tree.log" 2>&1 || { cat "$root/$tree.log"; exit 1; }
        [[ $(target/debug/seeded) == seeded ]]
    done
    grep -q 'Running .*bwrap .*--crate-name seeded ' "$root/seed_first.log" || { cat "$root/seed_first.log"; exit 1; }
    grep -q '"outcome":"installed"' "$root/seed_fresh.log" || { cat "$root/seed_fresh.log"; exit 1; }
)
# An unusable candidate before cc is part of the driver's own search.
# Resolving it to a new executable must still invalidate the old result.
(
    mkdir -p "$root/earlier" "$root/ahead/src"
    ln -s later "$root/earlier/cc"
    ahead() {
        PATH="$root/earlier:$PATH" CARGO_LOG=cargo::build_cache_report=debug "$cargo" build -v --offline -Zbuild-cache
    }
    printf '[package]\nname="ahead"\nversion="1.0.0"\nedition="2024"\n[profile.dev]\ntrim-paths="all"\n' > "$root/ahead/Cargo.toml"
    echo 'fn main() {}' > "$root/ahead/src/main.rs"
    for tree in ahead-first ahead-again ahead-changed; do
        cp -R "$root/ahead" "$root/$tree"
        cd "$root/$tree"
        if [[ $tree == ahead-changed ]]; then
            printf '#!%s\necho "used earlier driver" >&2\nexit 1\n' "$shell" > "$root/earlier/later"
            chmod +x "$root/earlier/later"
            if ahead > "$root/$tree.log" 2>&1; then
                cat "$root/$tree.log"
                exit 1
            fi
            grep -q 'used earlier driver' "$root/$tree.log" || { cat "$root/$tree.log"; exit 1; }
        else
            ahead > "$root/$tree.log" 2>&1 || { cat "$root/$tree.log"; exit 1; }
        fi
    done
    grep -q '"outcome":"installed"' "$root/ahead-again.log" || { cat "$root/ahead-again.log"; exit 1; }
)
# A linker can also probe relative to the workspace cwd. Its original
# search path stays valid after moving to a checkout with new settings.
# Use an equivalent spelling that isn't rewritten in the environment
# digest. The missing probe itself must prevent the cache hit.
for tree in cwd-first cwd-second; do
    mkdir -p "$root/$tree/member/src" "$root/$tree/bin"
    printf '[workspace]\nmembers=["member"]\nresolver="3"\n[profile.dev]\ntrim-paths="all"\n' > "$root/$tree/Cargo.toml"
    printf '[package]\nname="member"\nversion="1.0.0"\nedition="2024"\n' > "$root/$tree/member/Cargo.toml"
    echo 'fn main() {}' > "$root/$tree/member/src/main.rs"
done
touch "$root/cwd-second/bin/settings"
member() {
    (cd "$root/$1" && CARGO_LOG=cargo::build_cache_report=debug TEST_MOVING_CWD=1 PATH="$PATH:$root/./cwd-first/bin" "$cargo" build -v --offline -Zbuild-cache) > "$root/$1.log" 2>&1
}
member cwd-first || { cat "$root/cwd-first.log"; exit 1; }
grep -q '"publication":"local"' "$root/cwd-first.log" || { cat "$root/cwd-first.log"; exit 1; }
if member cwd-second; then
    cat "$root/cwd-second.log"
    echo 'failure: unexpected reuse of a missing linker configuration' >&2
    exit 1
fi
grep -q 'member has new linker settings' "$root/cwd-second.log" || { cat "$root/cwd-second.log"; exit 1; }
mkdir -p "$root/source/src" "$root/source/derive/src"
cat > "$root/source/Cargo.toml" <<'MANIFEST'
[package]
name = "consumer"
version = "0.0.1"
edition = "2024"
[dependencies]
derive = { path = "derive" }
[profile.dev]
incremental = true
trim-paths = "all"
MANIFEST
cat > "$root/source/derive/Cargo.toml" <<'MANIFEST'
[package]
name = "derive"
version = "0.0.1"
edition = "2024"
[lib]
proc-macro = true
MANIFEST
cat > "$root/source/derive/src/lib.rs" <<'RS'
use proc_macro::TokenStream;
#[proc_macro]
pub fn answer(_: TokenStream) -> TokenStream {
    // The driver and the macro both access this immutable store entry.
    let path = std::env::var_os("TEST_DRIVER").unwrap();
    assert!(!std::fs::read(path).unwrap().is_empty());
    "42".parse().unwrap()
}
RS
export TEST_DRIVER="$root/store/driver/bin/cc"
echo 'fn main() { println!("{}", derive::answer!()); }' > "$root/source/src/main.rs"
build() {
    cp -R "$root/source" "$root/$1"
    (cd "$root/$1" && "$cargo" build -v --offline -Zbuild-cache) > "$root/$1.log" 2>&1
}
for tree in first fresh; do
    build "$tree" || { cat "$root/$tree.log"; exit 1; }
    [[ $("$root/$tree/target/debug/consumer") == 42 ]]
done
for crate in derive consumer; do
    grep -q "Running .*--crate-name $crate " "$root/first.log"
    if grep -q "Running .*--crate-name $crate " "$root/fresh.log"; then
        cat "$root/fresh.log"
        exit 1
    fi
done
LD_LIBRARY_PATH="$root/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" build library || { cat "$root/library.log"; exit 1; }
grep -q 'Running .*--crate-name consumer ' "$root/library.log"
# A dependency outside the project has its own compiler cwd. An explicitly
# relative setting can still point to the root of the invoking workspace.
mv "$root/source/derive" "$root/derive"
sed -i 's@path = "derive"@path = "../derive"@' "$root/source/Cargo.toml"
mkdir "$root/source/.cargo"
printf '[env]\nTEST_PROJECT_ROOT = { value = "", relative = true }\n' > "$root/source/.cargo/config.toml"
for tree in project relocated; do
    build "$tree" || { cat "$root/$tree.log"; exit 1; }
    [[ $("$root/$tree/target/debug/consumer") == 42 ]]
done
grep -q 'Running .*--crate-name derive ' "$root/project.log"
if grep -q 'Running .*--crate-name derive ' "$root/relocated.log"; then
    cat "$root/relocated.log"
    exit 1
fi
printf '[env]\nTEST_PROJECT_ROOT = { value = ".", relative = true }\n' > "$root/source/.cargo/config.toml"
for tree in dot_project dot_relocated; do
    build "$tree" || { cat "$root/$tree.log"; exit 1; }
done
if grep -q 'Running .*--crate-name derive ' "$root/dot_relocated.log"; then
    cat "$root/dot_relocated.log"
    exit 1
fi
# An external dependency can consult its caller's workspace through that
# setting. The first workspace stays alive and its link remains valid.
mkdir "$root/store/allow" "$root/store/deny"
echo allow > "$root/store/allow/settings"
echo deny > "$root/store/deny/settings"
chmod -R a-w "$root/store/allow" "$root/store/deny"
printf '[env]\nTEST_PROJECT_ROOT = { value = "", relative = true }\n' > "$root/source/.cargo/config.toml"
export CARGO_LOG=cargo::build_cache_report=debug
derive_decision() {
    grep -F '"package":"derive"' "$1" | grep -F "$2" >/dev/null || { cat "$1"; exit 1; }
}
# A registry macro may embed its own fixed directory even when the caller
# supplies a relative setting. Embedding the workspace too must prevent reuse.
(
    vendor="$root/vendor/derive"
    mkdir -p "$vendor/src"
    cp "$root/derive/Cargo.toml" "$vendor/"
    printf '\n[features]\nembed-root = []\n' >> "$vendor/Cargo.toml"
    sed '/^pub fn answer/a\
    std::hint::black_box(env!("CARGO_MANIFEST_DIR"));\
    #[cfg(feature = "embed-root")]\
    std::hint::black_box(env!("TEST_PROJECT_ROOT"));' "$root/derive/src/lib.rs" > "$vendor/src/lib.rs"
    checksum() { sha256sum | cut -d ' ' -f 1; }
    printf '{"files":{"Cargo.toml":"%s","src/lib.rs":"%s"},"package":"%s"}\n' \
        "$(checksum < "$vendor/Cargo.toml")" "$(checksum < "$vendor/src/lib.rs")" \
        "$(cat "$vendor/Cargo.toml" "$vendor/src/lib.rs" | checksum)" > "$vendor/.cargo-checksum.json"
    for tree in registry-first registry-fresh registry-embedded; do
        cp -R "$root/source" "$root/$tree"
        sed -i 's@^derive = .*@derive = "=0.0.1"@' "$root/$tree/Cargo.toml"
        printf '\n[source.crates-io]\nreplace-with = "local"\n[source.local]\ndirectory = "%s/vendor"\n' \
            "$root" >> "$root/$tree/.cargo/config.toml"
        args=()
        if [[ $tree == registry-embedded ]]; then
            args=(--features derive/embed-root)
        fi
        # Keep the driver's previous working directory identical across builds.
        (cd "$root/$tree" && "$cargo" build -v --offline -Zbuild-cache "${args[@]}") > "$root/$tree.log" 2>&1 || {
            cat "$root/$tree.log"
            exit 1
        }
        [[ $("$root/$tree/target/debug/consumer") == 42 ]]
    done
    derive_decision "$root/registry-first.log" '"publication":"local"'
    derive_decision "$root/registry-fresh.log" '"outcome":"installed"'
    derive_decision "$root/registry-embedded.log" '"publication":"embedded-path"'
)
for mode in direct chdir missing; do
    (
        export TEST_LINK_INPUT=$mode
        probe_path=$PATH
        case $mode in
            direct) ln -s "$root/store/allow/settings" "$root/source/result" ;;
            chdir) ln -s "$root/store/allow" "$root/source/result" ;;
            missing) probe_path="$root/$mode-first:$PATH" ;;
        esac
        PATH="$probe_path" build "$mode-first" || { cat "$root/$mode-first.log"; exit 1; }
        grep -q 'Running .*--crate-name derive ' "$root/$mode-first.log"
        # Distinguish rechecking a recorded absence from refusing admission.
        case $mode in
            direct|missing) derive_decision "$root/$mode-first.log" '"publication":"local"' ;;
            chdir) derive_decision "$root/$mode-first.log" '"publication":"unverified-linker"' ;;
        esac
        case $mode in
            direct|missing) ln -sfn "$root/store/deny/settings" "$root/source/result" ;;
            chdir) ln -sfn "$root/store/deny" "$root/source/result" ;;
        esac
        if PATH="$probe_path" build "$mode-second"; then
            cat "$root/$mode-second.log"
            echo "failure: linker reused a $mode input from a different workspace" >&2
            exit 1
        fi
        grep -q 'different workspace link input' "$root/$mode-second.log" || { cat "$root/$mode-second.log"; exit 1; }
        unlink "$root/source/result"
    )
done
printf '[env]\nTEST_PROJECT_ROOT = { value = "subdir", relative = true }\n' > "$root/source/.cargo/config.toml"
build subdir || { cat "$root/subdir.log"; exit 1; }
grep -q 'Running .*--crate-name derive ' "$root/subdir.log"
# A subdirectory value keeps its exact spelling in the request. An external
# macro embedding it is reusable at that same location with a fresh target.
cp "$root/derive/src/lib.rs" "$root/original.rs"
sed -i '/^pub fn answer/a\    std::hint::black_box(env!("TEST_PROJECT_ROOT"));' "$root/derive/src/lib.rs"
build embedded_subdir || { cat "$root/embedded_subdir.log"; exit 1; }
derive_decision "$root/embedded_subdir.log" '"publication":"local"'
mv "$root/embedded_subdir/target" "$root/previous"
(cd "$root/embedded_subdir" && "$cargo" build -v --offline -Zbuild-cache) > "$root/subdir-repeat.log" 2>&1 || {
    cat "$root/subdir-repeat.log"
    exit 1
}
derive_decision "$root/subdir-repeat.log" '"outcome":"installed"'
build moved_subdir || { cat "$root/moved_subdir.log"; exit 1; }
grep -q 'Running .*--crate-name derive ' "$root/moved_subdir.log" || { cat "$root/moved_subdir.log"; exit 1; }
derive_decision "$root/moved_subdir.log" '"outcome":"miss"'
mv "$root/original.rs" "$root/derive/src/lib.rs"
printf '[env]\nTEST_PROJECT_ROOT = { value = "", relative = true }\n' > "$root/source/.cargo/config.toml"
echo 'const _: &str = env!("TEST_PROJECT_ROOT");' >> "$root/derive/src/lib.rs"
for tree in read_one read_two; do
    build "$tree" || { cat "$root/$tree.log"; exit 1; }
    grep -q 'Running .*--crate-name derive ' "$root/$tree.log"
done
# A host target override maps to one logical directory in both namespaces.
# The compiler must still observe the exact value via env!.
mkdir -p "$root/virtual/src"
printf '[package]\nname="simple"\nversion="1.0.0"\nedition="2024"\n' > "$root/virtual/Cargo.toml"
# A linker can violate the output-only contract by opening a host file.
# Do not reuse that result when a later command names a different target.
echo 'fn main() {}' > "$root/virtual/src/main.rs"
for state in allow deny; do
    destination="$root/host-$state"
    mkdir "$destination" "$root/store/host-$state"
    echo "$state" > "$root/store/host-$state/settings"
    chmod -R a-w "$root/store/host-$state"
    ln -s "$root/store/host-$state/settings" "$destination/settings"
    if (cd "$root/virtual" && TEST_OUTPUT_INPUT=1 CARGO_TARGET_DIR="$destination" "$cargo" build -v --offline -Zvirtual-paths -Zbuild-cache) > "$destination.log" 2>&1; then
        [[ $state == allow ]] || { cat "$destination.log"; exit 1; }
        grep -Fq '"publication":"unverified-linker"' "$destination.log" || { cat "$destination.log"; exit 1; }
    else
        if [[ $state != deny ]] || ! grep -q 'different output link input' "$destination.log"; then
            cat "$destination.log"
            exit 1
        fi
    fi
done
for kind in ordinary embedded length; do
    case "$kind" in
        ordinary) echo 'fn main() { println!("42"); }' ;;
        length) echo 'fn main() { const LEN: usize = env!("CARGO_TARGET_DIR").len(); println!("{LEN}"); }' ;;
        embedded) echo 'fn main() { println!("{}", env!("CARGO_TARGET_DIR")); }' ;;
    esac > "$root/virtual/src/main.rs"
    for pass in first another; do
        name="$kind-$pass"
        cp -R "$root/virtual" "$root/$name"
        destination="$root/output-$name"
        (cd "$root/$name" && CARGO_TARGET_DIR="$destination" "$cargo" build -v --offline -Zvirtual-paths -Zbuild-cache) > "$root/$name.log" 2>&1 || {
            cat "$root/$name.log"
            exit 1
        }
        actual=$("$destination/debug/simple")
        if [[ $kind == embedded ]]; then
            [[ $actual == "$destination" ]]
        elif [[ $kind == length ]]; then
            [[ $actual == "${#destination}" ]]
            if [[ $pass == first ]]; then
                grep -Eq '"publication":"(local|submitted)"' "$root/$name.log" || { cat "$root/$name.log"; exit 1; }
            fi
        else
            [[ $actual == 42 ]]
            if [[ $pass == another ]] && grep -q 'Running .*--crate-name simple ' "$root/$name.log"; then
                cat "$root/$name.log"
                exit 1
            fi
        fi
    done
done
# Check the other Cargo overrides. Non-selected paths, macro consumers
# and user-selected environments must still retain exact comparisons.
for case in alias configured macro closed target build; do
    for pass in first second; do
        name="$case-$pass"
        cp -R "$root/virtual" "$root/$name"
        destination="$root/output-$name"
        (
            cd "$root/$name"
            echo "// $case" > src/main.rs
            echo 'fn main() { println!("42"); }' >> src/main.rs
            export CARGO_TARGET_DIR="$destination"
            args=()
            case "$case" in
                alias)
                    export CARGO_TARGET_DIR="$destination/."
                    args=(--target-dir "$destination")
                    ;;
                configured)
                    # Keep the package snapshot identical across passes.
                    printf '[env]\nCARGO_TARGET_DIR = { value = "%s", force = true }\n' "$destination" > "$root/forced.toml"
                    args=(--config "$root/forced.toml")
                    ;;
                macro)
                    mkdir -p helper/src
                    printf '[package]\nname="helper"\nversion="0.1.0"\nedition="2024"\n[lib]\nproc-macro=true\n' > helper/Cargo.toml
                    echo '#[proc_macro] pub fn val(_: proc_macro::TokenStream) -> proc_macro::TokenStream { "42".parse().unwrap() }' > helper/src/lib.rs
                    printf '[dependencies]\nhelper = { path = "helper" }\n' >> Cargo.toml
                    echo 'fn main() { println!("{}", helper::val!()); }' > src/main.rs
                    ;;
                closed)
                    export CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH="$PATH"
                    export CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PASS=CARGO_TARGET_DIR
                    ;;
                target)
                    unset CARGO_TARGET_DIR
                    export CARGO_BUILD_TARGET_DIR="$destination"
                    ;;
                build)
                    export CARGO_BUILD_BUILD_DIR="$root/intermediate-$name"
                    ;;
            esac
            "$cargo" build -v --offline -Zvirtual-paths -Zbuild-cache "${args[@]}"
        ) > "$root/$name.log" 2>&1 || { cat "$root/$name.log"; exit 1; }
        [[ $("$destination/debug/simple") == 42 ]]
        if [[ $pass == first ]]; then
            grep '"target":"simple"' "$root/$name.log" | grep -q '"publication":"local"' || { cat "$root/$name.log"; exit 1; }
        elif [[ $case == target || $case == build ]]; then
            grep '"target":"simple"' "$root/$name.log" | grep -q '"outcome":"installed"' || { cat "$root/$name.log"; exit 1; }
        else
            grep '"target":"simple"' "$root/$name.log" | grep -q '"outcome":"miss","reason":"environment-mismatch"' || { cat "$root/$name.log"; exit 1; }
        fi
    done
done
touch "$root/search/native-settings"
if build changed; then
    echo 'failure: observed absence did not invalidate the link' >&2
    exit 1
fi
grep -q 'native settings appeared' "$root/changed.log"
echo 'Verified program and proc-macro reuse, library search changes and native configuration probes.'
