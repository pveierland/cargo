# Cargo with a shared build cache

This fork of [Cargo] shares compiled crates between worktrees and projects. A
crate that one worktree has compiled is restored in the next one. [Casita]
stores the results in a local, content-addressed repository.

## Try it

On Linux with Nix, start a shell with this Cargo, Casita and a Rust toolchain:

```sh
nix develop github:pveierland/cargo
```

Then use Cargo as usual. Nothing needs to be installed or started. To use your
own toolchain, put the package `github:pveierland/cargo#cargo-casita` before it
on `PATH`.

## Verify sharing

Build the same project in two worktrees and count the compiler runs:

```sh
git worktree add ../second
cargo build -v 2>&1 | grep -c 'Running.*rustc'
cd ../second
cargo build -v 2>&1 | grep -c 'Running.*rustc'
```

The second number is much lower. `Compiling` messages also appear for restored
crates, so only the `Running` lines count.

To confirm that the results come from Casita, repeat the second build with an
empty Cargo home and target directory:

```sh
CARGO_HOME=$(mktemp -d) cargo build -v --target-dir target/casita 2>&1 | grep -c 'Running.*rustc'
```

## Reports

Cargo records statistics if these variables are set during the build:

```sh
export CARGO_STORAGE_HISTORY=true CARGO_UNSTABLE_BUILD_ANALYSIS=true
```

| Command | Shows |
| --- | --- |
| `cargo report cache --all-projects --group-by worktree` | Reuse in each worktree |
| `cargo report cache --all-projects --misses` | Why crates were compiled |
| `cargo report cache --all-projects --health --storage --format html > cache.html` | A page with charts, storage use and integrity |

## Clean up

`cargo clean` leaves the cache alone. Results are kept in the Cargo home and in
Casita, and each has its own limit.

Cargo keeps the results in the Cargo home below 100 GiB. Once a day, it removes
those that were not used for the longest time. To change the limit, set
`CARGO_UNSTABLE_GC=true` and
`CARGO_CACHE_GLOBAL_CLEAN_MAX_SHARED_STORAGE_SIZE=200GiB`. Casita has no
automatic limit.

These commands clean up at once. As written, they only preview the removal.

```sh
# Cargo home. Remove --dry-run to apply.
cargo clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=10GiB --dry-run

# Casita. Add --apply to apply.
nix run github:pveierland/cargo#casita-cargo-storage -- \
  --repository ~/.local/state/cargo-casita/repository maintain --max-bytes 10000000000
```

Replace `maintain --max-bytes …` with `status` to see the size of the
repository, or with `health` to check its integrity.

## Share more

| Setting | Effect |
| --- | --- |
| `CARGO_PROFILE_DEV_TRIM_PATHS=all` | Share the crates of a workspace and its path dependencies, not only registry crates. The shell sets this. |
| `CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID=<id>` | Share procedural macros, programs, tests and compiled build scripts. The value must change with the native compiler, linker and libraries. |
| `CARGO_STORAGE_IMMUTABLE_ROOTS=<directories>` | Trust that entries of these directories never change. The default is `/nix/store`. |
| `share = false` in `[workspace.build-cache.package.<name>]` | Never share this package. |
| `CARGO_STORAGE_PROVIDER=` | Build without Casita. |

Cargo observes each build script. It reuses the result if the script only wrote
to `OUT_DIR` and everything that it read is the same. `OUT_DIR` is then a
read-only folder that all worktrees use. Pass `-v` to see why a script runs again
or why a package is not shared. If another build is running the same script, Cargo
waits for its result. See [Build cache] for the details.

## Branches

`master` is a stack of small branches on top of upstream Cargo. Each branch
builds on the one before it in this table. Only the `standalone` branches are
independent of each other.

| Branch | Change |
| --- | --- |
| **Standalone** | **Independent fixes and additions** |
| `standalone/output-dep-info` | Skip dep-info files that nothing uses or that did not change. |
| `standalone/download-progress` | Start the download progress timer only when needed. |
| `standalone/diagnostic-senders` | Do not hang when a build fails while messages are waiting. |
| `standalone/fingerprint-write-order` | A failed write cannot make a crate look up to date. |
| `standalone/config-root` | A `root` key stops the search for more config files. |
| `standalone/trim-paths-file-names` | Keep the location of a project out of file names. |
| `standalone/command-observation` | Record what a command reads, runs and changes. |
| **Locking** | **Several builds in one build directory** |
| `locking/write-protection` | Change files only while holding the write lock. |
| `locking/directory-exclusion` | Make locks of whole directories explicit. |
| `locking/read-protection` | Protect files that are in use. |
| `locking/admission` | Let the scheduler take all locks, without deadlocks. |
| `locking/concurrent-builds` | Continue past busy crates and use what other builds finish. |
| `locking/contention` | Wait less, release locks early and skip unused work. |
| **Storage** | **Verified files in the Cargo home** |
| `storage/object-store` | Store results, detect conflicts and remove old files. |
| `storage/providers` | Exchange results with a directory or a local service. |
| `storage/sources` | Share registry archives and Git sources. |
| **Build cache** | **Reuse of compiled results** |
| `build-cache/libraries` | Restore libraries, macros and compiled build scripts. |
| `build-cache/trusted-scripts` | Reuse build scripts that the user declares deterministic. |
| `build-cache/concurrent-builds` | Compile a crate once if several builds need it. |
| `build-cache/reports` | Record decisions and add `cargo report cache`. |
| `build-cache/workspace-crates` | Share the crates of a workspace. |
| `build-cache/generators` | Support build scripts that generate code. |
| `build-cache/macros` | Observe what macros read. |
| `build-cache/inputs` | Support native libraries and files outside a package. |
| `build-cache/programs` | Share linked programs and tests. |
| `build-cache/observed-scripts` | Observe build scripts and reuse their results. |
| **Packaging** | **Ready to use** |
| `packaging/nix` | The Nix package with Casita. |
| `packaging/readme` | This page. The same commit as `master`. |

`<group>/integration` is the end of a group. To see what a branch adds, compare
it with the one before it, for example
[`locking/admission...locking/concurrent-builds`][compare].

These rules keep the stack readable:

- A change goes into the branch it belongs to, and the later branches are
  rebased. No fixes are added at the end.
- Branches are rewritten and force-pushed. A commit that something else has to
  keep using gets a tag.
- Every commit should compile on its own.

To contribute, please prefer filing an issue over opening a pull request. The
branches are kept in a refactored state to simplify upkeep, so their history
changes often.

[Build cache]: ../doc/book/src/reference/unstable.md#build-cache
[Cargo]: https://github.com/rust-lang/cargo
[Casita]: https://github.com/pveierland/casita
[compare]: https://github.com/pveierland/cargo/compare/locking/admission...locking/concurrent-builds
