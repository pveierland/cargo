# Cargo with a shared build cache

[pveierland/cargo](https://github.com/pveierland/cargo) is a fork of
[Cargo] that can reuse compiled crates across worktrees and projects.
It has a built-in content-addressed store. The Nix launcher adds a local
[Casita] provider.

[![Median CPU seconds and paired CPU ratios for a new worktree and its first edit](https://pveierland.github.io/cargo/summary.svg)](https://pveierland.github.io/cargo/#tier=weekly)

[Explore the weekly benchmarks](https://pveierland.github.io/cargo/#tier=weekly) ·
[How we measure](../ci/benchmarks/README.md)

## Try it

On Linux with Nix, start a shell with this Cargo, Casita and a Rust toolchain:

```sh
nix develop github:pveierland/cargo
```

Then use Cargo as usual. Nothing needs to be installed or started. To use your
own toolchain, put the package `github:pveierland/cargo#cargo-casita` before it
on `PATH`.

The fork uses your selected rustc and Cargo's usual LTO decisions. The
Casita launcher enables the build cache and native link observation.
Virtual layouts, rewriting inherited output paths, storing native build
outputs outside the target directory and restoring private incremental
sessions each require an explicit choice. See [Build cache] and
[Virtual paths] for the settings and compatibility limits.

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

## Use a build for a later check

Use only build directories and caches whose writers you trust. Choose
the flags before building, and pass the same flags to `cargo build` and
`cargo check` in the host dev profile.

- Use [`-Zcheck-reuse-build`] for eligible registry libraries.
- On Linux, add [`-Zcheck-reuse-workspace`] for eligible workspace
  libraries. This requires local builds without shared object storage,
  virtual paths or the build cache. Cargo still checks the selected
  packages.

For each trial, start with an empty build directory and use it for both
commands. With the Nix launcher, set `CARGO_UNSTABLE_BUILD_CACHE=false`
for both. Cargo records evidence when it compiles a library. An already
fresh library or a cache restore alone cannot supply missing evidence.

Keep the layout and cache settings the same. Cargo relies on registry
checksums and verifies local records from the flagged build. If verification
fails, Cargo checks the library as usual. Dependency diagnostics can change.

## Source freshness

On Unix, `-Zbuild-cache` also checks the inode change time (ctime) of live
workspace and path-package sources when using mtime freshness without
`-Zbinary-dep-depinfo`. This catches
edits that restore the old mtime. Metadata changes such as `chmod` and a
timestamp equal to the build start can also trigger a rebuild. Cargo records
source directory device and inode numbers, so a remount or a moved checkout
can also invalidate these fingerprints. The check applies to compiler
dep-info. When a compiler input explicitly tracks a directory, Cargo
checks nested links too. Dangling links, loops and unreadable entries
force a rebuild every time until the directory can be checked.
Whole-package scans (including default documentation builds and
build scripts without rerun directives) and `rerun-if-changed` still use
mtime. Keep the source tree stable during a build. Swapping directories
or retargeting intermediate links while rustc runs can evade these checks.
When filesystem clocks are unreliable, use `-Zchecksum-freshness` with
`build.fingerprint = "content"`. Sharing in content mode requires complete
compiler checksums for the inputs.

## Stable paths across worktrees

On Linux, try `cargo check -Zvirtual-paths` in each checkout. The Nix package
includes Bubblewrap. Your host must allow user, PID and mount namespaces.
Compilers, build scripts and native tools see `/cargo/source` and
`/cargo/build`.
Cargo can map external inputs under `/cargo/dependencies`, pin them by
content ID and reconstruct them using the existing object store. Inspect
the layout with `cargo vfs -Zvirtual-paths`. A locked workspace can also
be exported with `cargo vfs -Zvirtual-paths --export` and replayed from
its content ID without the original checkout.

Use `cargo run -Zvirtual-paths` or `cargo test -Zvirtual-paths` for programs
that open files using embedded build paths. Those paths can be unavailable
or refer to different files outside Cargo. See [Virtual paths] for the
mounts, requirements and effects on caching.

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
| `CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS=true` | Share host programs and macros when Cargo observes a trusted immutable native toolchain. The Casita launcher enables this. Set a closed environment below for reuse across shells. An explicit host link ID takes precedence. |
| `build-cache.publish-edits` | The built-in cache records edits by default. Set `false` from the first build to keep edits to unoptimized incremental programs and tests private when Cargo observes the link and no other targets depend on them. With a writable provider the default is to keep eligible edits private until another request arrives within five minutes. This includes binary checks when the check policy allows it. Set `true` to try sharing immediately or `false` to keep edits private. Use `config.toml` or `--config` to avoid changing compiler inputs. To share a fresh private edit, clean the package and repeat the command with the same target, profile and target directory. |
| `CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID=<id>` | Share procedural macros, programs, tests and compiled build scripts. The value must change with the native compiler, linker and libraries. |
| `CARGO_STORAGE_IMMUTABLE_ROOTS=<directories>` | Trust that entries of these directories never change. The default is `/nix/store`. |
| `CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK=<names>` | Track extra caller inputs on Unix, including names assembled at runtime. Separate names with spaces. Programs still inherit the environment. Use this separately from the restricted environment below. |
| `CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_PATH=<directories>` and `…_PASS=<names>` | Hide everything else in the shell from compilers and build scripts, so that it cannot keep results apart. `…_SCRIPT_PATH` and `…_SCRIPT_PASS` add what only build scripts see. |
| `share = false` in `[workspace.build-cache.package.<name>]` | Never share this package. |
| `CARGO_STORAGE_PROVIDER=` | Use the built-in store without a provider when running the launcher. |

Cargo can reuse a build script that wrote only to `OUT_DIR` if its observed
inputs still match. Shared results normally use a read-only folder. With
[Virtual paths], a registry package that declares `links` can also embed its
own output path. A script can also embed a dependency's output path
received through Cargo metadata. Cargo can restore a private writable
copy at the same logical path in a fresh worktree. Existing output stays
available to reruns.

Pass `-v` to see why a script runs again or why a package is not shared.
If another build is running the same script, Cargo can wait for its result.
See [Build cache] for the details.

## Branches

`master` is a stack of branches on top of upstream Cargo. The `standalone`
branches are independent of each other. After `standalone/integration`,
each branch builds on the one before it in the table. For the complete
Cargo changes without the Nix package, use `build-cache/integration`.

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
| `build-cache/environment` | Select what builds see, and share links between different `PATH`s. |
| `build-cache/virtual-paths` | Give Linux worktrees stable paths, capture source graphs and verify repeated checks. |
| `build-cache/startup` | Reduce work during command startup, dependency resolution and compiler discovery. |
| `build-cache/restoration` | Check source freshness, restore debug files and support private incremental sessions. |
| `build-cache/scheduling` | Prioritize prerequisites, share concurrent registry builds and recheck build script inputs. |
| `build-cache/native-links` | Observe native tools, support stable output folders and avoid waits between nested builds. |
| `build-cache/virtual-outputs` | Map selected output paths, restore private native outputs, check macro inputs and show host paths in diagnostics. |
| `build-cache/compatibility` | Check rustc support for split metadata and track Clippy configuration changes. |
| `build-cache/registry-fetch` | Allow bounded parallel archive extraction for offline fetches. |
| `build-cache/publication` | Keep transient edits private, share repeated requests and stream verified uploads. |
| `build-cache/tracked-inputs` | Track user-declared environment inputs and reuse scans of immutable programs. |
| `build-cache/check-replay` | Replay verified binary checks in sealed workspaces and parallelize executable verification. |
| `build-cache/check-reuse` | Let `cargo check` reuse verified library builds on request. |
| `build-cache/native-objects` | Recover matching object files from a static library the build already needs. |
| `build-cache/registry-headers` | Recover copies of header files from verified registry archives. |
| `build-cache/manifest-prefetch` | Skip prefetching workspace binaries when their recorded manifest paths cannot match. |
| `build-cache/workspace-lease` | Coordinate concurrent local builds of workspace libraries with symlinks to files in the workspace. |
| **Packaging** | **Ready to use** |
| `packaging/nix` | Package Cargo with the Casita launcher and Bubblewrap. |
| `packaging/benchmarks` | Compare fork configurations, upstream Cargo and other tools in CI and publish the results on GitHub Pages. |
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

[Virtual paths]: ../doc/book/src/reference/unstable.md#virtual-paths
[Build cache]: ../doc/book/src/reference/unstable.md#build-cache
[`-Zcheck-reuse-build`]: ../doc/book/src/reference/unstable.md#check-reuse-build
[`-Zcheck-reuse-workspace`]: ../doc/book/src/reference/unstable.md#check-reuse-workspace
[Cargo]: https://github.com/rust-lang/cargo
[Casita]: https://github.com/pveierland/casita
[compare]: https://github.com/pveierland/cargo/compare/locking/admission...locking/concurrent-builds
