# Check the real exec boundary with a stand-in Cargo and a counting installer.
set -euo pipefail
testdir=$(mktemp -d)
printf '#!%s\n' "$BASH" > "$testdir/cargo"
cat >> "$testdir/cargo" <<'SCRIPT'
printf '%s\n' "${CARGO_UNSTABLE_BUILD_CACHE-unset}" "${CARGO_STORAGE_PROVIDER-unset}" \
    "${CARGO_STORAGE_PROVIDERS_CASITA_ENDPOINT-unset}" "${CARGO_STORAGE_PREFETCH_TIMEOUT_MS-unset}" \
    "${CARGO_STORAGE_REQUEST_TIMEOUT_MS-unset}" "$@"
SCRIPT
printf '#!%s\n' "$BASH" > "$testdir/install"
cat >> "$testdir/install" <<'SCRIPT'
echo install >> "$HOME/installs"
exec install "$@"
SCRIPT
chmod +x "$testdir/cargo" "$testdir/install"
LAUNCHER_CARGO="$testdir/cargo" LAUNCHER_INSTALL="$testdir/install" LAUNCHER_PROVIDER=/provider \
    rustc --edition=2024 -O --crate-name launcher "$1" -o "$testdir/launcher"

launch() {
    env -i HOME="$testdir" PATH="$PATH" "$@" "$testdir/launcher" check 'two words'
}

state="$testdir/.local/state/cargo-casita"
expected=$(cat <<EXPECTED
true
casita
$state/socket/cargo.sock
10000
5000
--config
storage.providers.casita.command = ["/provider", "--repository", "$state/repository", "--max-timeout-ms", "5000"]
check
two words
EXPECTED
)
[[ $(launch) == "$expected" ]]
[[ $(launch) == "$expected" ]]
[[ $(cat "$testdir/installs") == install ]]
chmod 755 "$state/socket"
[[ $(launch) == "$expected" ]]
[[ $(stat -c %a "$state/socket") == 700 ]]
[[ $(wc -l < "$testdir/installs") == 2 ]]
[[ $(launch CARGO_STORAGE_PROVIDER= CARGO_UNSTABLE_BUILD_CACHE=false) == $'false\nunset\nunset\nunset\nunset\ncheck\ntwo words' ]]
[[ $(launch CARGO_STORAGE_DIR=) == $'true\nunset\nunset\nunset\nunset\ncheck\ntwo words' ]]
[[ $(launch CARGO_STORAGE_ENDPOINT=/endpoint CARGO_STORAGE_PROVIDER=) == $'true\n\nunset\nunset\nunset\ncheck\ntwo words' ]]
[[ $(launch CARGO_STORAGE_PROVIDER=other) == $'true\nother\nunset\nunset\nunset\ncheck\ntwo words' ]]
[[ $(launch XDG_STATE_HOME="$testdir/path with spaces" CARGO_STORAGE_REQUEST_TIMEOUT_MS=9 CARGO_STORAGE_PREFETCH_TIMEOUT_MS=7) == *$'/socket/cargo.sock\n7\n9\n--config\n'* ]]
for invalid in relative "$testdir/\"" "$testdir/\\" "$testdir/"$'\n' "$testdir/cargo"; do
    actual=$(launch XDG_STATE_HOME="$invalid" 2>"$testdir/warning")
    [[ $actual == $'true\nunset\nunset\nunset\nunset\ncheck\ntwo words' ]]
    grep -q 'building without Casita' "$testdir/warning"
done
# A setgid parent can give private directories group inheritance. Keep
# that bit without repeatedly reinstalling directories. Nix's Linux
# sandbox can forbid setting it.
if chmod 2700 "$state/repository" 2>/dev/null && [[ $(stat -c %a "$state/repository") == 2700 ]]; then
    before=$(wc -l < "$testdir/installs")
    [[ $(launch) == "$expected" ]]
    [[ $(stat -c %a "$state/repository") == 2700 ]]
    [[ $(wc -l < "$testdir/installs") == "$before" ]]
fi
mkdir "$testdir/redirect"
chmod 755 "$testdir/redirect"
mv "$state/socket" "$testdir/original-socket"
ln -s "$testdir/redirect" "$state/socket"
[[ $(launch 2>"$testdir/warning") == $'true\nunset\nunset\nunset\nunset\ncheck\ntwo words' ]]
[[ $(stat -c %a "$testdir/redirect") == 755 ]]
