# Unstable Features

Experimental Cargo features are only available on the [nightly channel]. You
are encouraged to experiment with these features to see if they meet your
needs, and if there are any issues or problems. Check the linked tracking
issues listed below for more information on the feature, and click the GitHub
subscribe button if you want future updates.

After some period of time, if the feature does not have any major concerns, it
can be [stabilized], which will make it available on stable once the current
nightly release reaches the stable channel (anywhere from 6 to 12 weeks).

There are three different ways that unstable features can be enabled based on
how the feature works:

* New syntax in `Cargo.toml` requires a `cargo-features` key at the top of
  `Cargo.toml`, before any tables. For example:

  ```toml
  # This specifies which new Cargo.toml features are enabled.
  cargo-features = ["test-dummy-unstable"]

  [package]
  name = "my-package"
  version = "0.1.0"
  im-a-teapot = true  # This is a new option enabled by test-dummy-unstable.
  ```

* New command-line flags, options, and subcommands require the `-Z
  unstable-options` CLI option to also be included. For example, the new
  `--artifact-dir` option is only available on nightly:

  ```cargo +nightly build --artifact-dir=out -Z unstable-options```

* `-Z` command-line flags are used to enable new functionality that may not
  have an interface, or the interface has not yet been designed, or for more
  complex features that affect multiple parts of Cargo. For example, the
  [mtime-on-use](#mtime-on-use) feature can be enabled with:

  ```cargo +nightly build -Z mtime-on-use```

  Run `cargo -Z help` to see a list of flags available.

  Anything which can be configured with a `-Z` flag can also be set in the
  cargo [config file] (`.cargo/config.toml`) in the `unstable` table. For
  example:

  ```toml
  [unstable]
  mtime-on-use = true
  build-std = ["core", "alloc"]
  ```

Each new feature described below should explain how to use it.

*For the latest nightly, see the [nightly version] of this page.*

[config file]: config.md
[nightly channel]: ../../book/appendix-07-nightly-rust.html
[stabilized]: https://doc.crates.io/contrib/process/unstable.html#stabilization
[nightly version]: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html

## List of unstable features

* Unstable-specific features
    * [-Z allow-features](#allow-features) --- Provides a way to restrict which unstable features are used.
* Build scripts and linking
    * [Metabuild](#metabuild) --- Provides declarative build scripts.
    * [Multiple Build Scripts](#multiple-build-scripts) --- Allows use of multiple build scripts.
    * [Any Build Script Metadata](#any-build-script-metadata) --- Allow any build script to specify env vars via `cargo::metadata=key=value`
* Resolver and features
    * [no-index-update](#no-index-update) --- Prevents cargo from updating the index cache.
    * [avoid-dev-deps](#avoid-dev-deps) --- Prevents the resolver from including dev-dependencies during resolution.
    * [minimal-versions](#minimal-versions) --- Forces the resolver to use the lowest compatible version instead of the highest.
    * [direct-minimal-versions](#direct-minimal-versions) — Forces the resolver to use the lowest compatible version instead of the highest.
    * [public-dependency](#public-dependency) --- Allows dependencies to be classified as either public or private.
    * [msrv-policy](#msrv-policy) --- MSRV-aware resolver and version selection
    * [prerelease](#prerelease) --- Allows pre-release versions to be selected with `update --precise`
    * [sbom](#sbom) --- Generates SBOM pre-cursor files for compiled artifacts
    * [feature-unification](#feature-unification) --- Enable new feature unification modes in workspaces
    * [lockfile-publish-time](#lockfile-publish-time) --- Limit resolver to packages older than the specified time
    * [version-availability](#version-availability) --- Consider availability during version selection.
* Output behavior
    * [artifact-dir](#artifact-dir) --- Adds a directory where artifacts are copied to.
    * [Different binary name](#different-binary-name) --- Assign a name to the built binary that is separate from the crate name.
    * [root-dir](#root-dir) --- Controls the root directory relative to which paths are printed
* Compile behavior
    * [mtime-on-use](#mtime-on-use) --- Updates the last-modified timestamp on every dependency every time it is used, to provide a mechanism to delete unused artifacts.
    * [build-std](#build-std) --- Builds the standard library instead of using pre-built binaries.
    * [build-std-features](#build-std-features) --- Sets features to use with the standard library.
    * [binary-dep-depinfo](#binary-dep-depinfo) --- Causes the dep-info file to track binary dependencies.
    * [check-reuse-build](#check-reuse-build) --- Reuse verified registry build outputs when checking a project.
    * [check-reuse-workspace](#check-reuse-workspace) --- Extend build output reuse to workspace libraries.
    * [checksum-freshness](#checksum-freshness) --- When passed, the decision as to whether a crate needs to be rebuilt is made using file checksums instead of the file mtime.
    * [panic-abort-tests](#panic-abort-tests) --- Allows running tests with the "abort" panic strategy.
    * [host-config](#host-config) --- Allows setting `[target]`-like configuration settings for host build targets.
    * [embed-metadata](#embed-metadata) --- If set to `no`, cargo will pass `-Cembed-metadata=no` to the compiler for dylib artifacts, to save disk space.
    * [target-applies-to-host](#target-applies-to-host) --- Alters whether certain flags will be passed to host build targets.
    * [gc](#gc) --- Global cache garbage collection.
    * [open-namespaces](#open-namespaces) --- Allow multiple packages to participate in the same API namespace
    * [panic-immediate-abort](#panic-immediate-abort) --- Passes `-Cpanic=immediate-abort` to the compiler.
    * [compile-time-deps](#compile-time-deps) --- Perma-unstable feature for rust-analyzer
    * [fine-grain-locking](#fine-grain-locking) --- Use fine grain locking instead of locking the entire build cache
    * [json-target-spec](#json-target-spec) --- Allows the use of `.json` custom target specs.
    * [hint-msrv](#hint-msrv) --- Allows Cargo to set `-Zhint-msrv`
    * [shared-object-storage](#shared-object-storage) --- Deduplicates build artifacts between workspaces
    * [virtual-paths](#virtual-paths) --- Give Linux builds stable paths across worktrees.
    * [build-cache](#build-cache) --- Reuses compiled libraries across build directories.
    * [build-cache-report](#exploring-and-sharing-a-report) --- Prints cache decisions and storage summaries without changing child environments.
    * [build-cache-script](#trusting-a-deterministic-build-script) --- Allows reuse of a trusted workspace build script's outputs.
    * [source-cache](#source-cache) --- Shares registry archives, offline index data and pinned Git sources.
* Configuration
    * [config-root](#config-root) --- Stops the search for config files at a chosen directory.
* rustdoc
    * [rustdoc-map](#rustdoc-map) --- Provides mappings for documentation to link to external sites like [docs.rs](https://docs.rs/).
    * [scrape-examples](#scrape-examples) --- Shows examples within documentation.
    * [output-format](#output-format-for-rustdoc) --- Allows documentation to also be emitted in the experimental [JSON format](https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc_json_types/).
    * [rustdoc-depinfo](#rustdoc-depinfo) --- Use dep-info files in rustdoc rebuild detection.
    * [rustdoc-mergeable-info](#rustdoc-mergeable-info) --- Use rustdoc mergeable cross-crate-info files.
* `Cargo.toml` extensions
    * [Profile `rustflags` option](#profile-rustflags-option) --- Passed directly to rustc.
    * [Profile `hint-mostly-unused` option](#profile-hint-mostly-unused-option) --- Hint that a dependency is mostly unused, to optimize compilation time.
    * [Package `min-opt-level` hint](#package-min-opt-level-hint) --- Request a numeric optimization floor for one package.
    * [codegen-backend](#codegen-backend) --- Select the codegen backend used by rustc.
    * [per-package-target](#per-package-target) --- Sets the `--target` to use for each individual package.
    * [artifact dependencies](#artifact-dependencies) --- Allow build artifacts to be included into other build artifacts and build them for different targets.
    * [path bases](#path-bases) --- Named base directories for path dependencies.
    * [feature-metadata](#feature-metadata) --- Table syntax for feature definitions.
    * [`unstable-editions`](#unstable-editions) --- Allows use of editions that are not yet stable.
    * [builtin-dependencies](#builtin-dependencies) --- Allow specifying dependencies on standard library crates.
* Information and metadata
    * [unit-graph](#unit-graph) --- Emits JSON for Cargo's internal graph structure.
    * [`cargo rustc --print`](#rustc---print) --- Calls rustc with `--print` to display information from rustc.
    * [Build analysis](#build-analysis) --- Record and persist detailed build metrics across runs, with new commands to query past builds.
    * [`rustc-unicode`](#rustc-unicode) --- Enables `rustc`'s unicode error format in Cargo's error messages
    * [`term-graphics`](#term-graphics) --- Controls  graphics in its terminal output
* Configuration
    * [`cargo config`](#cargo-config) --- Adds a new subcommand for viewing config files.
* Registries
    * [publish-timeout](#publish-timeout) --- Controls the timeout between uploading the crate and being available in the index
* Other
    * [gitoxide](#gitoxide) --- Use `gitoxide` instead of `git2` for a set of operations.
    * [script](#script) --- Enable support for single-file `.rs` packages.
    * [native-completions](#native-completions) --- Move cargo shell completions to native completions.
    * [Package message format](#package-message-format) --- Message format for `cargo package`.
    * [`fix-edition`](#fix-edition) --- A permanently unstable edition migration helper.
    * [Plumbing subcommands](https://github.com/crate-ci/cargo-plumbing) --- Low, level commands that act as APIs for Cargo, like `cargo metadata`

## allow-features

This permanently-unstable flag makes it so that only a listed set of
unstable features can be used. Specifically, if you pass
`-Zallow-features=foo,bar`, you'll continue to be able to pass `-Zfoo`
and `-Zbar` to `cargo`, but you will be unable to pass `-Zbaz`. You can
pass an empty string (`-Zallow-features=`) to disallow all unstable
features.

`-Zallow-features` also restricts which unstable features can be passed
to the `cargo-features` entry in `Cargo.toml`. If, for example, you want
to allow

```toml
cargo-features = ["test-dummy-unstable"]
```

where `test-dummy-unstable` is unstable, that features would also be
disallowed by `-Zallow-features=`, and allowed with
`-Zallow-features=test-dummy-unstable`.

The list of features passed to cargo's `-Zallow-features` is also passed
to any Rust tools that cargo ends up calling (like `rustc` or
`rustdoc`). Thus, if you run `cargo -Zallow-features=`, no unstable
Cargo _or_ Rust features can be used.

## version-availability

* Tracking Issue: [#17821](https://github.com/rust-lang/cargo/issues/17821)
* RFC: [#4016](https://rust-lang.github.io/rfcs/4016-registry-crate-unavailability.html)

The `-Z version-availability` flag considers the `availability` field for index entries.
Any value for this field besides `available` or unset will be treated as unavailable.
Unavailable versions are skipped during resolution. Resolution fails if no available
version satisfies the requirement, or an unavailable version is pinned in a `Cargo.lock`.

### Added to Registry Index

#### Unavailable versions

A registry may withhold a package version by setting the `availability` field
in its index entry to a value besides `available` and also setting `"yanked": true`,
so that tools unaware of `availability` avoid the version. Yanking a package directly
does not change the value of `availability`.

An unavailable package version's `.crate` file is not served. The endpoint should
respond 404 and serve a body explaining the status and linking to a webpage about
the crate's status and/or registry policies. The body should not not name an 
alternative  download location.

When a period of unavailability ends, the registry restores the author's requested
yank state. A yank or unyank requested while the package version is unavailable
is recorded and takes effect on release.

The value of `pubtime` is not impacted by changes to the `availability` field.

### Added to Dependency Resolution

#### Unavailable versions

Unavailable versions are those that a registry has marked as
not accessible for usage. When the resolver is building the graph, it will
ignore all unavailable versions, including those that already exist
in the `Cargo.lock` file, and report an error if no other
version satisfies the requirement.

### Edit to Index Format / JSON Schema

The JSON objects should not be modified after they are added, except for the
`yanked` and `availability` fields, whose value may change at any time.

## no-index-update
* Original Issue: [#3479](https://github.com/rust-lang/cargo/issues/3479)
* Tracking Issue: [#7404](https://github.com/rust-lang/cargo/issues/7404)

The `-Z no-index-update` flag ensures that Cargo does not attempt to update
the registry index. This is intended for tools such as Crater that issue many
Cargo commands, and you want to avoid the network latency for updating the
index each time.

## mtime-on-use
* Original Issue: [#6477](https://github.com/rust-lang/cargo/pull/6477)
* Cache usage meta tracking issue: [#7150](https://github.com/rust-lang/cargo/issues/7150)

The `-Z mtime-on-use` flag is an experiment to have Cargo update the mtime of
used files to make it easier for tools like cargo-sweep to detect which files
are stale. For many workflows this needs to be set on *all* invocations of cargo.
To make this more practical setting the `unstable.mtime_on_use` flag in `.cargo/config.toml`
or the corresponding ENV variable will apply the `-Z mtime-on-use` to all
invocations of nightly cargo. (the config flag is ignored by stable)

## avoid-dev-deps
* Original Issue: [#4988](https://github.com/rust-lang/cargo/issues/4988)
* Tracking Issue: [#5133](https://github.com/rust-lang/cargo/issues/5133)

When running commands such as `cargo install` or `cargo build`, Cargo
currently requires dev-dependencies to be downloaded, even if they are not
used. The `-Z avoid-dev-deps` flag allows Cargo to avoid downloading
dev-dependencies if they are not needed. The `Cargo.lock` file will not be
generated if dev-dependencies are skipped.

## minimal-versions
* Original Issue: [#4100](https://github.com/rust-lang/cargo/issues/4100)
* Tracking Issue: [#5657](https://github.com/rust-lang/cargo/issues/5657)

> [!WARNING]
> It is not recommended to use this feature. Because it enforces minimal
> versions for all transitive dependencies, its usefulness is limited since
> not all external dependencies declare proper lower version bounds. It is
> intended that it will be changed in the future to only enforce minimal
> versions for direct dependencies.

When a `Cargo.lock` file is generated, the `-Z minimal-versions` flag will
resolve the dependencies to the minimum SemVer version that will satisfy the
requirements (instead of the greatest version).

The intended use-case of this flag is to check, during continuous integration,
that the versions specified in Cargo.toml are a correct reflection of the
minimum versions that you are actually using. That is, if Cargo.toml says
`foo = "1.0.0"` that you don't accidentally depend on features added only in
`foo 1.5.0`.

## direct-minimal-versions
* Original Issue: [#4100](https://github.com/rust-lang/cargo/issues/4100)
* Tracking Issue: [#5657](https://github.com/rust-lang/cargo/issues/5657)

When a `Cargo.lock` file is generated, the `-Z direct-minimal-versions` flag will
resolve the dependencies to the minimum SemVer version that will satisfy the
requirements (instead of the greatest version) for direct dependencies only.

The intended use-case of this flag is to check, during continuous integration,
that the versions specified in Cargo.toml are a correct reflection of the
minimum versions that you are actually using. That is, if Cargo.toml says
`foo = "1.0.0"` that you don't accidentally depend on features added only in
`foo 1.5.0`.

Indirect dependencies are resolved as normal so as not to be blocked on their
minimal version validation.

## artifact-dir
* Original Issue: [#4875](https://github.com/rust-lang/cargo/issues/4875)
* Tracking Issue: [#6790](https://github.com/rust-lang/cargo/issues/6790)

This feature allows you to specify the directory where artifacts will be copied
to after they are built. Typically artifacts are only written to the
`target/release` or `target/debug` directories. However, determining the exact
filename can be tricky since you need to parse JSON output. The `--artifact-dir`
flag makes it easier to predictably access the artifacts. Note that the
artifacts are copied, so the originals are still in the `target` directory.
Example:

```sh
cargo +nightly build --artifact-dir=out -Z unstable-options
```

This can also be specified in `.cargo/config.toml` files.

```toml
[build]
artifact-dir = "out"
```

## root-dir
* Original Issue: [#9887](https://github.com/rust-lang/cargo/issues/9887)
* Tracking Issue: None (not currently slated for stabilization)

The `-Zroot-dir` flag sets the root directory relative to which paths are printed.
This affects both diagnostics and paths emitted by the `file!()` macro.

## Metabuild
* Tracking Issue: [rust-lang/rust#49803](https://github.com/rust-lang/rust/issues/49803)
* RFC: [#2196](https://github.com/rust-lang/rfcs/blob/master/text/2196-metabuild.md)

Metabuild is a feature to have declarative build scripts. Instead of writing
a `build.rs` script, you specify a list of build dependencies in the
`metabuild` key in `Cargo.toml`. A build script is automatically generated
that runs each build dependency in order. Metabuild packages can then read
metadata from `Cargo.toml` to specify their behavior.

Include `cargo-features` at the top of `Cargo.toml`, a `metabuild` key in the
`package`, list the dependencies in `build-dependencies`, and add any metadata
that the metabuild packages require under `package.metadata`. Example:

```toml
cargo-features = ["metabuild"]

[package]
name = "mypackage"
version = "0.0.1"
metabuild = ["foo", "bar"]

[build-dependencies]
foo = "1.0"
bar = "1.0"

[package.metadata.foo]
extra-info = "qwerty"
```

Metabuild packages should have a public function called `metabuild` that
performs the same actions as a regular `build.rs` script would perform.

## Multiple Build Scripts
* Tracking Issue: [#14903](https://github.com/rust-lang/cargo/issues/14903)
* Original Pull Request: [#15630](https://github.com/rust-lang/cargo/pull/15630)

Multiple Build Scripts feature allows you to have multiple build scripts in your package.

Include `cargo-features` at the top of `Cargo.toml` and add `multiple-build-scripts` to enable feature.
Add the paths of the build scripts as an array in `package.build`. For example:

```toml
cargo-features = ["multiple-build-scripts"]

[package]
name = "mypackage"
version = "0.0.1"
build = ["foo.rs", "bar.rs"]
```

**Accessing Output Directories**:  Output directory of each build script can be accessed by using `<script-name>_OUT_DIR`
  where the `<script-name>` is the file-stem of the build script, exactly as-is.
  For example, `bar_OUT_DIR` for script at `foo/bar.rs`. (Only set during compilation, can be accessed via `env!` macro)

## Any Build Script Metadata
* Tracking Issue: [#14903](https://github.com/rust-lang/cargo/issues/3544)

Allow any build script to specify env vars via `cargo::metadata=key=value`

Depedant build scripts can access these key/value pair by reading the `CARGO_DEP_<dep>_<key>` env variable at runtime.
For build scripts of crates with a `links`, both `DEP_<links>_<key>` and `CARGO_DEP_<dep>_<key>` will be set.

Note that `dep` and `key` in `CARGO_DEP_<dep>_<key>` are uppercased and hyphens (`-`) replaced with underscores (`_`).

## public-dependency
* Tracking Issue: [#44663](https://github.com/rust-lang/rust/issues/44663)

The 'public-dependency' feature allows marking dependencies as 'public'
or 'private'. When this feature is enabled, additional information is passed to rustc to allow
the [exported_private_dependencies](../../rustc/lints/listing/warn-by-default.html#exported-private-dependencies) lint to function properly.

To enable this feature, you can either use `-Zpublic-dependency`

```sh
cargo +nightly run -Zpublic-dependency
```

or `[unstable]` table, for example,

```toml
# .cargo/config.toml
[unstable]
public-dependency = true
```

`public-dependency` could also be enabled in `cargo-features`, **though this is deprecated and will be removed soon**.

```toml
cargo-features = ["public-dependency"]

[dependencies]
my_dep = { version = "1.2.3", public = true }
private_dep = "2.0.0" # Will be 'private' by default
```

Documentation updates:
- For workspace's "The `dependencies` table" section, include `public` as an unsupported field for `workspace.dependencies`
- Required MSRV for use of `public` is 1.83 (see [#14507](https://github.com/rust-lang/cargo/pull/14507))

## msrv-policy
- [RFC: MSRV-aware Resolver](https://rust-lang.github.io/rfcs/3537-msrv-resolver.html)
- [#9930](https://github.com/rust-lang/cargo/issues/9930) (MSRV-aware resolver)

Catch-all unstable feature for MSRV-aware cargo features under
[RFC 2495](https://github.com/rust-lang/rfcs/pull/2495).

### MSRV-aware cargo add

This was stabilized in 1.79 in [#13608](https://github.com/rust-lang/cargo/pull/13608).

### MSRV-aware resolver

This was stabilized in 1.84 in [#14639](https://github.com/rust-lang/cargo/pull/14639).

### Convert `incompatible_toolchain` error into a lint

Unimplemented

### `--update-rust-version` flag for `cargo add`, `cargo update`

Unimplemented

### `package.rust-version = "toolchain"`

Unimplemented

### Update `cargo new` template to set `package.rust-version = "toolchain"`

Unimplemented

## prerelease

* Tracking Issue: [#13290](https://github.com/rust-lang/cargo/issues/13290)
* RFC: [#3493](https://github.com/rust-lang/rfcs/pull/3493)

The `-Zprerelease` flag allows pre-release versions to be selected with `update --precise`
even when a pre-release is not specified by a projects `Cargo.toml`.

Take for example this `Cargo.toml`.

```toml
[dependencies]
my-dependency = "0.1.1"
```

It's possible to update `my-dependency` to a pre-release with `update -Zprerelease my-dependency --precise 0.1.2-pre.0`.
This is because `0.1.2-pre.0` is considered compatible with `0.1.1`.
It would not be possible to upgrade to `0.2.0-pre.0` from `0.1.1` in the same way.
Subsequent `cargo` commands must also pass `-Zprerelease` to keep the locked pre-release.
Without the flag, Cargo considers `0.1.2-pre.0` incompatible with `0.1.1` again
and may either downgrade `my-dependency` back to `0.1.1` or fail with a resolution error.

The same pre-release matching also applies when matching `[patch]` entries against dependency requirements.

## sbom
* Tracking Issue: [#13709](https://github.com/rust-lang/cargo/pull/13709)
* RFC: [#3553](https://github.com/rust-lang/rfcs/pull/3553)

The `sbom` build config allows to generate so-called SBOM pre-cursor files
alongside each compiled artifact. A Software Bill Of Material (SBOM) tool can
incorporate these generated files to collect important information from the cargo
build process that are difficult or impossible to obtain in another way.

To enable this feature either set the `sbom` field in the `.cargo/config.toml`

```toml
[unstable]
sbom = true

[build]
sbom = true
```

or set the `CARGO_BUILD_SBOM` environment variable to `true`. The functionality
is available behind the flag `-Z sbom`.

The generated output files are in JSON format and follow the naming scheme
`<artifact>.cargo-sbom.json`. The JSON file contains information about dependencies,
target, features and the used `rustc` compiler.

SBOM pre-cursor files are generated for all executable and linkable outputs
that are uplifted into the target or artifact directories.

### Environment variables Cargo sets for crates

* `CARGO_SBOM_PATH` -- a list of generated SBOM precursor files, separated by the platform PATH separator. The list can be split with `std::env::split_paths`.

### SBOM pre-cursor schema

```json5
{
  // Schema version.
  "version": 1,
  // Index into the crates array for the root crate.
  "root": 0,
  // Array of all crates. There may be duplicates of the same crate if that
  // crate is compiled differently (different opt-level, features, etc).
  "crates": [
    {
      // Fully qualified package ID specification
      "id": "path+file:///sample-package#0.1.0",
      // List of target kinds: bin, lib, rlib, dylib, cdylib, staticlib, proc-macro, example, test, bench, custom-build
      "kind": ["bin"],
      // Enabled feature flags.
      "features": [],
      // Dependencies for this crate.
      "dependencies": [
        {
          // Index in to the crates array.
          "index": 1,
          // Dependency kind:
          // Normal: A dependency linked to the artifact produced by this crate.
          // Build: A compile-time dependency used to build this crate (build-script or proc-macro).
          "kind": "normal"
        },
        {
          // A crate can depend on another crate with both normal and build edges.
          "index": 1,
          "kind": "build"
        }
      ]
    },
    {
      "id": "registry+https://github.com/rust-lang/crates.io-index#zerocopy@0.8.16",
      "kind": ["bin"],
      "features": [],
      "dependencies": []
    }
  ],
  // Information about rustc used to perform the compilation.
  "rustc": {
    // Compiler version
    "version": "1.86.0-nightly",
    // Compiler wrapper
    "wrapper": null,
    // Compiler workspace wrapper
    "workspace_wrapper": null,
    // Commit hash for rustc
    "commit_hash": "bef3c3b01f690de16738b1c9f36470fbfc6ac623",
    // Host target tuple
    "host": "x86_64-pc-windows-msvc",
    // Verbose version string: `rustc -vV`
    "verbose_version": "rustc 1.86.0-nightly (bef3c3b01 2025-02-04)\nbinary: rustc\ncommit-hash: bef3c3b01f690de16738b1c9f36470fbfc6ac623\ncommit-date: 2025-02-04\nhost: x86_64-pc-windows-msvc\nrelease: 1.86.0-nightly\nLLVM version: 19.1.7\n"
  }
}
```

## build-std
* Tracking Repository: <https://github.com/rust-lang/wg-cargo-std-aware>

The `build-std` feature enables Cargo to compile the standard library itself as
part of a crate graph compilation. This feature has also historically been known
as "std-aware Cargo". This feature is still in very early stages of development,
and is also a possible massive feature addition to Cargo. This is a very large
feature to document, even in the minimal form that it exists in today, so if
you're curious to stay up to date you'll want to follow the [tracking
repository](https://github.com/rust-lang/wg-cargo-std-aware) and its set of
issues.

The functionality implemented today is behind a flag called `-Z build-std`. This
flag indicates that Cargo should compile the standard library from source code
using the same profile as the main build itself. Note that for this to work you
need to have the source code for the standard library available, and at this
time the only supported method of doing so is to add the `rust-src` rust rustup
component:

```console
$ rustup component add rust-src --toolchain nightly
```

Usage looks like:

```console
$ cargo new foo
$ cd foo
$ cargo +nightly run -Z build-std --target x86_64-unknown-linux-gnu
   Compiling core v0.0.0 (...)
   ...
   Compiling foo v0.1.0 (...)
    Finished dev [unoptimized + debuginfo] target(s) in 21.00s
     Running `target/x86_64-unknown-linux-gnu/debug/foo`
Hello, world!
```

Here we recompiled the standard library in debug mode with debug assertions
(like `src/main.rs` is compiled) and everything was linked together at the end.

Using `-Z build-std` will implicitly compile the stable crates `core`, `std`,
`alloc`, and `proc_macro`. If you're using `cargo test` it will also compile the
`test` crate. If you're working with an environment which does not support some
of these crates, then you can pass an argument to `-Zbuild-std` as well:

```console
$ cargo +nightly build -Z build-std=core,alloc
```

The value here is a comma-separated list of standard library crates to build.

### Requirements

As a summary, a list of requirements today to use `-Z build-std` are:

* You must install libstd's source code through `rustup component add rust-src`
* You must use both a nightly Cargo and a nightly rustc
* The `-Z build-std` flag must be passed to all `cargo` invocations.

### Reporting bugs and helping out

The `-Z build-std` feature is in the very early stages of development! This
feature for Cargo has an extremely long history and is very large in scope, and
this is just the beginning. If you'd like to report bugs please either report
them to:

* Cargo --- <https://github.com/rust-lang/cargo/issues/new> --- for implementation bugs
* The tracking repository ---
  <https://github.com/rust-lang/wg-cargo-std-aware/issues/new> --- for larger design
  questions.

Also if you'd like to see a feature that's not yet implemented and/or if
something doesn't quite work the way you'd like it to, feel free to check out
the [issue tracker](https://github.com/rust-lang/wg-cargo-std-aware/issues) of
the tracking repository, and if it's not there please file a new issue!

### `build-std=always`

Build-std is currently in the process of migrating its implementation. The UI
will consist of cargo configuration keys that will replace `-Zbuild-std`:

```
[build]
build-std = { when = "always", crates = "std" }
```

See the [`build-std=always` RFC](https://rust-lang.github.io/rfcs/3874-build-std-always.html#standard-library-crate-stability) for more details.

## build-std-features
* Tracking Repository: <https://github.com/rust-lang/wg-cargo-std-aware>

This flag is a sibling to the `-Zbuild-std` feature flag. This will configure
the features enabled for the standard library itself when building the standard
library. The default enabled features, at this time, are `backtrace` and
`panic-unwind`. This flag expects a comma-separated list and, if provided, will
override the default list of features enabled.

## binary-dep-depinfo
* Tracking rustc issue: [#63012](https://github.com/rust-lang/rust/issues/63012)

The `-Z binary-dep-depinfo` flag causes Cargo to forward the same flag to
`rustc` which will then cause `rustc` to include the paths of all binary
dependencies in the "dep info" file (with the `.d` extension). Cargo then uses
that information for change-detection (if any binary dependency changes, then
the crate will be rebuilt). The primary use case is for building the compiler
itself, which has implicit dependencies on the standard library that would
otherwise be untracked for change-detection.

## check-reuse-build

Use `-Zcheck-reuse-build` on both commands to try reusing registry
dependencies from a previous build in the same build directory.

```console
$ cargo +nightly build --bin app -Zcheck-reuse-build
$ cargo +nightly check --bin app -Zcheck-reuse-build
```

The build records digests of eligible registry outputs in their local
fingerprints when it compiles them. It cannot add evidence to artifacts
that were already fresh from an earlier, unflagged build. Those dependencies
must be recompiled with the flag before a check can reuse them. If you
used an earlier version of this experiment, a fresh compilation is also
required when the recorded input policy changes. A cache restore alone
cannot upgrade an older record.
Set `CARGO_LOG=cargo::check_reuse=debug` to see why a check declined reuse.

Select local binaries or ordinary libraries for the check. This experiment
supports the host dev profile without an explicit target, custom rustflags,
compiler wrappers or fine-grained locking. It requires exclusive access
to the build directory. Use the same virtual layout and build cache mode
for the build and the check.

In every layout, Cargo reuses only ordinary registry libraries whose
library dependencies are also eligible. A procedural macro can observe
whether the compiler was asked to emit linked code. Cargo checks libraries
that use procedural macros and their dependents as usual, even when the
macro itself is fresh. A compiler output that depends on
`CARGO_PRIMARY_PACKAGE` or the dynamic library search path is also
ineligible. Those inputs can differ between invocations.

Cargo checks compiler inputs even for libraries without a build script.
An input outside the package and its own scripts’ output directories
prevents reuse. This includes a file from another package’s `OUT_DIR`,
even if a macro supplies its path. Links below these roots can also
prevent reuse. Cargo relies on the registry checksum for package sources
and verifies the contents of any package files retained in local dep-info,
such as when `CARGO_HOME` is inside the build directory.

For ordinary local build scripts, Cargo verifies the saved script output
and the contents of generated files listed in compiler dep-info. It also
checks that each script’s recorded output directory still matches its
current location. If the target directory moved, a library could still
contain the old value of `OUT_DIR`. Cargo checks it again.

On Linux, a flagged build can also recover evidence for a registry library
without a build script when it restores both compiler outputs into another
target directory. Cargo keeps a bounded record in the local build cache
after a flagged compilation. The entry, fingerprint, installed files,
dep-info and diagnostics must match. This record stays local. Importing
an entry from a provider alone cannot supply it. If the record is absent
or no longer matches, Cargo checks the affected libraries as usual.

On x86-64 Linux, `-Zbuild-cache` also allows a library with one observed
build script and no `links` key. The script may use one ordinary registry
library with no dependencies or build script of its own. Cargo verifies
that helper's archive and metadata, the script executable, the script
output and all files in the shared output directory. A new script can
use a fresh helper with a valid record from an earlier flagged build.
A flagged build can also recover records for the executable, run and library.
Each recovered record must come from an earlier flagged local producer
and match the evidence for its prerequisites. To reuse a restored run
that generated files, Cargo must also restore the library and match every
generated file to its recorded compiler inputs by exact path and digest.
Extra files, unrelated external inputs or outputs above the verification
budget prevent this reuse.

The directory must be empty or contain only regular files at its top level.
The script may emit cfg, check-cfg and rerun instructions. Linker options,
environment settings, metadata, warnings and stderr prevent reuse.

If a fresh library lacks evidence in its current fingerprint, Cargo retries
once without that package and its dependents. It excludes all such packages
together and verifies the remaining libraries again under new locks.
A malformed record or a digest mismatch fails verification.
With `-Zbuild-cache`, the same retry also covers missing evidence for a
script executable or its run. If script verification fails in that mode,
Cargo can still reuse libraries that need no build scripts.

Cache verification, incremental
seed restoration and generator planning disable this experiment. Shared and
virtual builds also exclude shared object storage and custom codegen backends.

Cargo verifies that every substituted registry library and its prerequisites
are fresh and that the recorded files match. If no reusable graph passes
verification or the configuration is unsupported, Cargo runs a normal
check. It never builds missing registry libraries to fill a gap. The project
and its path dependencies still use check mode with this flag alone.
Their own build scripts
and procedural macros can run as usual.

Reusing a build can change the identities of downstream crates and which
diagnostics you see for dependencies. JSON artifact messages for reused
dependencies describe the actual build outputs, including the library
archives. A later ordinary check may need to check the dependencies again.
The flag is command-line only.

## check-reuse-workspace

On Linux, add `-Zcheck-reuse-workspace` to both [check-reuse-build](#check-reuse-build)
commands to include ordinary libraries in workspace subdirectories.

```console
$ cargo +nightly build --bin app -Zcheck-reuse-build -Zcheck-reuse-workspace
$ cargo +nightly check --bin app -Zcheck-reuse-build -Zcheck-reuse-workspace
```

The selected packages, including libraries alongside requested binaries,
still use check mode. Only dependencies with verified inputs qualify.
This extension requires local, physical builds without shared storage.
It excludes members with build scripts, procedural macros, compiler
environment reads, diagnostics or source files outside the package.

Cargo reads the member's entire directory, including hidden entries,
before and after compilation and on each check. It also compares the
compiler command, imported libraries, local fingerprint and build products.
This can make repeated checks slower. Links, special files, unreadable
entries or trees exceeding 4,096 entries, 32 directory levels or 32 MiB
of file contents prevent reuse.

The retry for missing evidence also excludes workspace members that
depend on a package without evidence. Independent members can still
qualify. If verification fails, Cargo retries with only registry libraries
and keeps any previous exclusions. A change to a file outside rustc's
dependency list, such as a README, may leave the build fresh
but invalidate its evidence. Restore the file or recompile the library
with both flags to make it eligible again. Neither flag can be set in
configuration.

## checksum-freshness
* Tracking issue: [#14136](https://github.com/rust-lang/cargo/issues/14136)

The `-Z checksum-freshness` flag will replace the use of file mtimes in cargo's
fingerprints with a file checksum value. This is most useful on systems with a poor
mtime implementation, or in CI/CD. The checksum algorithm can change without notice
between cargo versions. Fingerprints are used by cargo to determine when a crate needs to be rebuilt.

For the time being files ingested by build script will continue to use mtimes, even when `checksum-freshness`
is enabled. This is not intended as a long term solution.

```toml
# .cargo/config.toml
[unstable]
checksum-freshness = true

[build]
fingerprint = "content"
```

### `build.fingerprint`

* Type: string
* Default: `"mtime"`
* Environment: `CARGO_BUILD_FINGERPRINT`

Select the method used for detecting when a build should occur based on source input changes.

* `mtime`: Last modified time of the input
* `content`: Checksum of the input

> [!NOTE]
> This does not affect the build script `cargo::rerun-if-changed` directive.

## panic-abort-tests
* Tracking Issue: [#67650](https://github.com/rust-lang/rust/issues/67650)
* Original Pull Request: [#7460](https://github.com/rust-lang/cargo/pull/7460)

The `-Z panic-abort-tests` flag will enable nightly support to compile test
harness crates with `-Cpanic=abort`. Without this flag Cargo will compile tests,
and everything they depend on, with `-Cpanic=unwind` because it's the only way
`test`-the-crate knows how to operate. As of [rust-lang/rust#64158], however,
the `test` crate supports `-C panic=abort` with a test-per-process, and can help
avoid compiling crate graphs multiple times.

It's currently unclear how this feature will be stabilized in Cargo, but we'd
like to stabilize it somehow!

[rust-lang/rust#64158]: https://github.com/rust-lang/rust/pull/64158

## target-applies-to-host
* Original Pull Request: [#9322](https://github.com/rust-lang/cargo/pull/9322)
* Tracking Issue: [#9453](https://github.com/rust-lang/cargo/issues/9453)

Historically, Cargo's behavior for whether the `linker` and `rustflags`
configuration options from environment variables and
[`[target]`](config.md#target) are respected for build scripts, plugins,
and other artifacts that are _always_ built for the host platform has
been somewhat inconsistent.
When `--target` is _not_ passed, Cargo respects the same `linker` and
`rustflags` for build scripts as for all other compile artifacts. When
`--target` _is_ passed, however, Cargo respects `linker` from
[`[target.<host tuple>]`](config.md#targettuplelinker), and does not
pick up any `rustflags` configuration.
This dual behavior is confusing, but also makes it difficult to correctly
configure builds where the host tuple and the [target tuple] happen to
be the same, but artifacts intended to run on the build host should still
be configured differently.

`-Ztarget-applies-to-host` enables the top-level
`target-applies-to-host` setting in Cargo configuration files which
allows users to opt into different (and more consistent) behavior for
these properties. When `target-applies-to-host` is unset, or set to
`true`, in the configuration file, the existing Cargo behavior is
preserved (though see `-Zhost-config`, which changes that default). When
it is set to `false`, no options from `[target.<host tuple>]`,
`RUSTFLAGS`, or `[build]` are respected for host artifacts regardless of
whether `--target` is passed to Cargo. To customize artifacts intended
to be run on the host, use `[host]` ([`host-config`](#host-config)).

In the future, `target-applies-to-host` may end up defaulting to `false`
to provide more sane and consistent default behavior.

```toml
# config.toml
target-applies-to-host = false
```

```console
cargo +nightly -Ztarget-applies-to-host build --target x86_64-unknown-linux-gnu
```

## host-config
* Original Pull Request: [#9322](https://github.com/rust-lang/cargo/pull/9322)
* Tracking Issue: [#9452](https://github.com/rust-lang/cargo/issues/9452)

The `host` key in a config file can be used to pass flags to host build targets
such as build scripts that must run on the host system instead of the target
system when cross compiling. It supports both generic and host arch specific
tables. Matching host arch tables take precedence over generic host tables.

It requires the `-Zhost-config` and `-Ztarget-applies-to-host`
command-line options to be set, and that `target-applies-to-host =
false` is set in the Cargo configuration file.

```toml
# config.toml
[host]
linker = "/path/to/host/linker"
runner = "host-runner"
[host.x86_64-unknown-linux-gnu]
linker = "/path/to/host/arch/linker"
runner = "host-arch-runner"
rustflags = ["-Clink-arg=--verbose"]
[target.x86_64-unknown-linux-gnu]
linker = "/path/to/target/linker"
```

The `host.runner` setting wraps execution of host build targets such as build
scripts, similar to how `target.<tuple>.runner` wraps `cargo run`/`test`/`bench`.

The generic `host` table above will be entirely ignored when building on an
`x86_64-unknown-linux-gnu` host as the `host.x86_64-unknown-linux-gnu` table
takes precedence.

Setting `-Zhost-config` changes the default for `target-applies-to-host` to
`false` from `true`.

```console
cargo +nightly -Ztarget-applies-to-host -Zhost-config build --target x86_64-unknown-linux-gnu
```

## unit-graph
* Tracking Issue: [#8002](https://github.com/rust-lang/cargo/issues/8002)

The `--unit-graph` flag can be passed to any build command (`build`, `check`,
`run`, `test`, `bench`, `doc`, etc.) to emit a JSON object to stdout which
represents Cargo's internal unit graph. Nothing is actually built, and the
command returns immediately after printing. Each "unit" corresponds to an
execution of the compiler. These objects also include which unit each unit
depends on.

```
cargo +nightly build --unit-graph -Z unstable-options
```

This structure provides a more complete view of the dependency relationship as
Cargo sees it. In particular, the "features" field supports the new feature
resolver where a dependency can be built multiple times with different
features. `cargo metadata` fundamentally cannot represent the relationship of
features between different dependency kinds, and features now depend on which
command is run and which packages and targets are selected. Additionally it
can provide details about intra-package dependencies like build scripts or
tests.

The following is a description of the JSON structure:

```javascript
{
  /* Version of the JSON output structure. If any backwards incompatible
     changes are made, this value will be increased.
  */
  "version": 1,
  /* Array of all build units. */
  "units": [
    {
      /* An opaque string which indicates the package.
         Information about the package can be obtained from `cargo metadata`.
      */
      "pkg_id": "my-package 0.1.0 (path+file:///path/to/my-package)",
      /* The Cargo target. See the `cargo metadata` documentation for more
         information about these fields.
         https://doc.rust-lang.org/cargo/commands/cargo-metadata.html
      */
      "target": {
        "kind": ["lib"],
        "crate_types": ["lib"],
        "name": "my_package",
        "src_path": "/path/to/my-package/src/lib.rs",
        "edition": "2018",
        "test": true,
        "doctest": true
      },
      /* The profile settings for this unit.
         These values may not match the profile defined in the manifest.
         Units can use modified profile settings. For example, the "panic"
         setting can be overridden for tests to force it to "unwind".
      */
      "profile": {
        /* The profile name these settings are derived from. */
        "name": "dev",
        /* The optimization level as a string. */
        "opt_level": "0",
        /* The LTO setting as a string. */
        "lto": "false",
        /* The codegen units as an integer.
           `null` if it should use the compiler's default.
        */
        "codegen_units": null,
        /* The debug information level as an integer.
           `null` if it should use the compiler's default (0).
        */
        "debuginfo": 2,
        /* Whether or not debug-assertions are enabled. */
        "debug_assertions": true,
        /* Whether or not overflow-checks are enabled. */
        "overflow_checks": true,
        /* Whether or not rpath is enabled. */
        "rpath": false,
        /* Whether or not incremental is enabled. */
        "incremental": true,
        /* The panic strategy, "unwind" or "abort". */
        "panic": "unwind"
      },
      /* Which platform this target is being built for.
         A value of `null` indicates it is for the host.
         Otherwise it is a string of the target tuple (such as
         "x86_64-unknown-linux-gnu").
      */
      "platform": null,
      /* The "mode" for this unit. Valid values:

         * "test" --- Build using `rustc` as a test.
         * "build" --- Build using `rustc`.
         * "check" --- Build using `rustc` in "check" mode.
         * "doc" --- Build using `rustdoc`.
         * "doctest" --- Test using `rustdoc`.
         * "run-custom-build" --- Represents the execution of a build script.
      */
      "mode": "build",
      /* Array of features enabled on this unit as strings. */
      "features": ["somefeat"],
      /* Whether or not this is a standard-library unit,
         part of the unstable build-std feature.
         If not set, treat as `false`.
      */
      "is_std": false,
      /* Array of dependencies of this unit. */
      "dependencies": [
        {
          /* Index in the "units" array for the dependency. */
          "index": 1,
          /* The name that this dependency will be referred as. */
          "extern_crate_name": "unicode_xid",
          /* Whether or not this dependency is "public",
             part of the unstable public-dependency feature.
             If not set, the public-dependency feature is not enabled.
          */
          "public": false,
          /* Whether or not this dependency is injected into the prelude,
             currently used by the build-std feature.
             If not set, treat as `false`.
          */
          "noprelude": false
        }
      ]
    },
    // ...
  ],
  /* Array of indices in the "units" array that are the "roots" of the
     dependency graph.
  */
  "roots": [0],
}
```

## Profile `rustflags` option
* Original Issue: [rust-lang/cargo#7878](https://github.com/rust-lang/cargo/issues/7878)
* Tracking Issue: [rust-lang/cargo#10271](https://github.com/rust-lang/cargo/issues/10271)

This feature provides a new option in the `[profile]` section to specify flags
that are passed directly to rustc.
This can be enabled like so:

```toml
cargo-features = ["profile-rustflags"]

[package]
# ...

[profile.release]
rustflags = [ "-C", "..." ]
```

To set this in a profile in Cargo configuration, you need to use either
`-Z profile-rustflags` or `[unstable]` table to enable it. For example,

```toml
# .cargo/config.toml
[unstable]
profile-rustflags = true

[profile.release]
rustflags = [ "-C", "..." ]
```

## Profile `hint-mostly-unused` option
* Tracking Issue: [#15644](https://github.com/rust-lang/cargo/issues/15644)

This feature provides a new option in the `[profile]` section to enable the
rustc `hint-mostly-unused` option. This is primarily useful to enable for
specific dependencies:

```toml
[profile.dev.package.huge-mostly-unused-dependency]
hint-mostly-unused = true
```

To enable this feature, pass `-Zprofile-hint-mostly-unused`. However, since
this option is a hint, using it without passing `-Zprofile-hint-mostly-unused`
will only warn and ignore the profile option. Versions of Cargo prior to the
introduction of this feature will give an "unused manifest key" warning, but
will otherwise function without erroring. This allows using the hint in a
crate's `Cargo.toml` without mandating the use of a newer Cargo to build it.

A crate can also provide this hint automatically for crates that depend on it,
using the `[hints]` table (which will likewise be ignored by older Cargo):

```toml
[hints]
mostly-unused = true
```

This will cause the crate to default to hint-mostly-unused, unless overridden
via `profile`, which takes precedence, and which can only be specified in the
top-level crate being built.

### Documentation updates

#### hint-mostly-unused

*as a new ["Profile settings" entry](./profiles.html#profile-settings)*

The `hint-mostly-unused` setting controls the [`-Zhint-mostly-unused` flag]
which indicates that most of a crate's API surface will go unused by anything
depending on it. This hint can speed up the build by attempting to minimize
compilation time for items that aren't used at all. Misapplication to crates
that don't fit that criteria can slow down the build rather than speeding it
up.

The valid options are:

* `true`: enabled
* `false`: disabled

The default is the crate's [`mostly-unused` hint](#mostly-unused), or `false`
if the crate does not set the hint.

This is primarily useful to enable for specific dependencies:

```toml
[profile.dev.package.huge-mostly-unused-dependency]
hint-mostly-unused = true
```

The [`blanket_hint_mostly_unused`] lint warns when this setting is applied to
all dependencies.

[`-Zhint-mostly-unused` flag]: ../../unstable-book/compiler-flags/hint-mostly-unused.html
[`blanket_hint_mostly_unused`]: lints.md#blanket_hint_mostly_unused

#### `mostly-unused`

*as a new subsection of ["The `[hints]` section"](./manifest.html#the-hints-section),
which would gain one subsection per hint*

The `mostly-unused` hint indicates that most of this crate's API surface will
go unused by anything depending on it. A crate can provide this hint
automatically for crates that depend on it:

```toml
# In example-dependency's Cargo.toml
[hints]
mostly-unused = true
```

This will cause the crate to default to
[`hint-mostly-unused`](#hint-mostly-unused). A `hint-mostly-unused` setting in
a [profile](profiles.md) takes precedence over the hint. Only the workspace
root `Cargo.toml` and [Cargo configuration](config.md#profile) can set
profiles:

```toml
# This package uses most of `example-dependency`, so the hint does not apply.
[profile.dev.package.example-dependency]
hint-mostly-unused = false
```

The valid values are `true` and `false`. Cargo warns about and ignores any
other value.

A hint only applies to the package that sets it, not to its dependencies.

Only use this hint when you expect most dependents to use a small part of the
crate. Otherwise, the hint may slow down their builds.

## Package `min-opt-level` hint
* Tracking Issue: [#17334](https://github.com/rust-lang/cargo/issues/17334)
* RFC: [#3924](https://github.com/rust-lang/rfcs/pull/3924)

This feature adds the `min-opt-level` key to the `[hints]` table. It lets a
package set the lowest optimization level that Cargo will use to build it:

```toml
[hints]
min-opt-level = 2
```

To enable this feature, pass `-Zhint-min-opt-level`. Without the flag, Cargo
warns and ignores the hint. Versions of Cargo prior to the introduction of this
feature will give an "unused manifest key" warning, but will otherwise function
without erroring. This means using the hint does not change the package's MSRV.

### Documentation updates

#### `min-opt-level`

*as a new subsection of ["The `[hints]` section"](./manifest.html#the-hints-section),
which would gain one subsection per hint*

The `min-opt-level` hint sets the lowest [`opt-level`](profiles.md#opt-level)
that Cargo will use to build this package. Some packages are very slow without
optimization, or take longer to build without it. Such a package can ask for a
minimum optimization level:

```toml
# In example-dependency's Cargo.toml
[hints]
min-opt-level = 2
```

The valid values are `0`, `1`, `2`, and `3`. Cargo warns about and ignores any
other value. The `"s"` and `"z"` levels are not valid, because they cannot be
compared with the numeric levels, and the top-level package is in a better
position to choose them.

When the selected [profile](profiles.md) has a lower `opt-level` than the hint,
Cargo builds the package at the hinted level instead. When the profile has a
higher `opt-level`, Cargo keeps the higher level. This is true whether the
profile's `opt-level` is the default or is set by the user. It also applies to
the `opt-level = 0` default for
[build dependencies](profiles.md#build-dependencies).

The top-level package can override a hint with a profile
[override](profiles.md#overrides). Any `opt-level` set in a `package` table, in
the `"*"` package, or in the `build-override` table takes precedence over the
hint. Setting `opt-level = "s"` or `"z"` in the profile also takes precedence,
because a package that optimizes for size usually wants its dependencies to do
the same.

```toml
# Does not lower the `opt-level` below a dependency's hint.
[profile.dev]
opt-level = 0

# Overrides the hint for the `example-dependency` package.
[profile.dev.package.example-dependency]
opt-level = 0

# Overrides the hint for all dependencies.
[profile.dev.package."*"]
opt-level = 1
```

A hint only applies to the package that sets it, not to its dependencies. If
the slow code is in a dependency, that dependency needs to set its own hint.

Only use this hint when optimizing the package makes a full build faster, or
when the package is many times slower without optimization.

## rustdoc-map
* Tracking Issue: [#8296](https://github.com/rust-lang/cargo/issues/8296)

This feature adds configuration settings that are passed to `rustdoc` so that
it can generate links to dependencies whose documentation is hosted elsewhere
when the dependency is not documented. First, add this to `.cargo/config`:

```toml
[doc.extern-map.registries]
crates-io = "https://docs.rs/"
```

Then, when building documentation, use the following flags to cause links
to dependencies to link to [docs.rs](https://docs.rs/):

```
cargo +nightly doc --no-deps -Zrustdoc-map
```

The `registries` table contains a mapping of registry name to the URL to link
to. The URL may have the markers `{pkg_name}` and `{version}` which will get
replaced with the corresponding values. If neither are specified, then Cargo
defaults to appending `{pkg_name}/{version}/` to the end of the URL.

Another config setting is available to redirect standard library links. By
default, rustdoc creates links to <https://doc.rust-lang.org/nightly/>. To
change this behavior, use the `doc.extern-map.std` setting:

```toml
[doc.extern-map]
std = "local"
```

A value of `"local"` means to link to the documentation found in the `rustc`
sysroot. If you are using rustup, this documentation can be installed with
`rustup component add rust-docs`.

The default value is `"remote"`.

The value may also take a URL for a custom location.

## per-package-target
* Tracking Issue: [#9406](https://github.com/rust-lang/cargo/pull/9406)
* Original Pull Request: [#9030](https://github.com/rust-lang/cargo/pull/9030)
* Original Issue: [#7004](https://github.com/rust-lang/cargo/pull/7004)

The `per-package-target` feature adds two keys to the manifest:
`package.default-target` and `package.forced-target`. The first makes
the package be compiled by default (ie. when no `--target` argument is
passed) for some target. The second one makes the package always be
compiled for the target.

Example:

```toml
[package]
forced-target = "wasm32-unknown-unknown"
```

In this example, the crate is always built for
`wasm32-unknown-unknown`, for instance because it is going to be used
as a plugin for a main program that runs on the host (or provided on
the command line) target.

## artifact-dependencies

* Tracking Issue: [#9096](https://github.com/rust-lang/cargo/pull/9096)
* Original Pull Request: [#9992](https://github.com/rust-lang/cargo/pull/9992)

Artifact dependencies allow Cargo packages to depend on `bin`, `cdylib`, and `staticlib` crates,
and use the artifacts built by those crates at compile time.

Run `cargo` with `-Z bindeps` to enable this functionality.

### artifact-dependencies: Dependency declarations

Artifact-dependencies adds the following keys to a dependency declaration in `Cargo.toml`:

- `artifact` --- This specifies the [Cargo Target](cargo-targets.md) to build.
  Normally without this field, Cargo will only build the `[lib]` target from a dependency.
  This field allows specifying which target will be built, and made available as a binary at build time:

  * `"bin"` --- Compiled executable binaries, corresponding to all of the `[[bin]]` sections in the dependency's manifest.
  * `"bin:<bin-name>"` --- Compiled executable binary, corresponding to a specific binary target specified by the given `<bin-name>`.
  * `"cdylib"` --- A C-compatible dynamic library, corresponding to a `[lib]` section with `crate-type = ["cdylib"]` in the dependency's manifest.
  * `"staticlib"` --- A C-compatible static library, corresponding to a `[lib]` section with `crate-type = ["staticlib"]` in the dependency's manifest.

  The `artifact` value can be a string, or it can be an array of strings to specify multiple targets.

  Example:

  ```toml
  [dependencies]
  bar = { version = "1.0", artifact = "staticlib" }
  zoo = { version = "1.0", artifact = ["bin:cat", "bin:dog"]}
  ```

- `lib` --- This is a Boolean value which indicates whether or not to also build the dependency's library as a normal Rust `lib` dependency.
  This field can only be specified when `artifact` is specified.

  The default for this field is `false` when `artifact` is specified.
  If this is set to `true`, then the dependency's `[lib]` target will also be built for the platform target the declaring package is being built for.
  This allows the package to use the dependency from Rust code like a normal dependency in addition to an artifact dependency.

  Example:

  ```toml
  [dependencies]
  bar = { version = "1.0", artifact = "bin", lib = true }
  ```

- `target` --- The platform target to build the dependency for.
  This field can only be specified when `artifact` is specified.

  The default if this is not specified depends on the dependency kind.
  For build dependencies, it will be built for the host target.
  For all other dependencies, it will be built for the same targets the declaring package is built for.

  For a build dependency, this can also take the special value of `"target"` which means to build the dependency for the same targets that the package is being built for.

  ```toml
  [build-dependencies]
  bar = { version = "1.0", artifact = "cdylib", target = "wasm32-unknown-unknown"}
  same-target = { version = "1.0", artifact = "bin", target = "target" }
  ```

### artifact-dependencies: Environment variables

After building an artifact dependency, Cargo provides the following environment variables that you can use to access the artifact:

- `CARGO_<ARTIFACT-TYPE>_DIR_<DEP>` --- This is the directory containing all the artifacts from the dependency.

  `<ARTIFACT-TYPE>` is the `artifact` specified for the dependency (uppercased as in `CDYLIB`, `STATICLIB`, or `BIN`) and `<DEP>` is the name of the dependency.
  As with other Cargo environment variables, dependency names are converted to uppercase, with dashes replaced by underscores.

  If your manifest renames the dependency, `<DEP>` corresponds to the name you specify, not the original package name.

- `CARGO_<ARTIFACT-TYPE>_FILE_<DEP>_<NAME>` --- This is the full path to the artifact.

  `<ARTIFACT-TYPE>` is the `artifact` specified for the dependency (uppercased as above), `<DEP>` is the name of the dependency (transformed as above), and `<NAME>` is the name of the artifact from the dependency.

  Note that `<NAME>` is not modified in any way from the `name` specified in the crate supplying the artifact, or the crate name if not specified; for instance, it may be in lowercase, or contain dashes.

  For convenience, if the artifact name matches the original package name, cargo additionally supplies a copy of this variable with the `_<NAME>` suffix omitted.
  For instance, if the `cmake` crate supplies a binary named `cmake`, Cargo supplies both `CARGO_BIN_FILE_CMAKE` and `CARGO_BIN_FILE_CMAKE_cmake`.

For each kind of dependency, these variables are supplied to the same part of the build process that has access to that kind of dependency:

- For build-dependencies, these variables are supplied to the `build.rs` script, and can be accessed using [`std::env::var_os`](https://doc.rust-lang.org/std/env/fn.var_os.html).
  (As with any OS file path, these may or may not be valid UTF-8.)
- For normal dependencies, these variables are supplied during the compilation of the crate, and can be accessed using the [`env!`] macro.
- For dev-dependencies, these variables are supplied during the compilation of examples, tests, and benchmarks, and can be accessed using the [`env!`] macro.

[`env!`]: https://doc.rust-lang.org/std/macro.env.html

### artifact-dependencies: Examples

#### Example: use a binary executable from a build script

In the `Cargo.toml` file, you can specify a dependency on a binary to make available for a build script:

```toml
[build-dependencies]
some-build-tool = { version = "1.0", artifact = "bin" }
```

Then inside the build script, the binary can be executed at build time:

```rust
fn main() {
    let build_tool = std::env::var_os("CARGO_BIN_FILE_SOME_BUILD_TOOL").unwrap();
    let status = std::process::Command::new(build_tool)
        .arg("do-stuff")
        .status()
        .unwrap();
    if !status.success() {
        eprintln!("failed!");
        std::process::exit(1);
    }
}
```

#### Example: use _cdylib_ artifact in build script

The `Cargo.toml` in the consuming package, building the `bar` library as `cdylib`
for a specific build target…

```toml
[build-dependencies]
bar = { artifact = "cdylib", version = "1.0", target = "wasm32-unknown-unknown" }
```

…along with the build script in `build.rs`.

```rust
fn main() {
    wasm::run_file(std::env::var("CARGO_CDYLIB_FILE_BAR").unwrap());
}
```

#### Example: use _binary_ artifact and its library in a binary

The `Cargo.toml` in the consuming package, building the `bar` binary for inclusion
as artifact while making it available as library as well…

```toml
[dependencies]
bar = { artifact = "bin", version = "1.0", lib = true }
```

…along with the executable using `main.rs`.

```rust
fn main() {
    bar::init();
    command::run(env!("CARGO_BIN_FILE_BAR"));
}
```

## publish-timeout
* Tracking Issue: [11222](https://github.com/rust-lang/cargo/issues/11222)

The `publish.timeout` key in a config file can be used to control how long
`cargo publish` waits between posting a package to the registry and it being
available in the local index.

A timeout of `0` prevents any checks from occurring. The current default is
`60` seconds.

It requires the `-Zpublish-timeout` command-line options to be set.

```toml
# config.toml
[publish]
timeout = 300  # in seconds
```

## `cargo config`

* Original Issue: [#2362](https://github.com/rust-lang/cargo/issues/2362)
* Tracking Issue: [#9301](https://github.com/rust-lang/cargo/issues/9301)

The `cargo config` subcommand provides a way to display the configuration
files that cargo loads. It currently includes the `get` subcommand which
can take an optional config value to display.

```console
cargo +nightly -Zunstable-options config get build.rustflags
```

If no config value is included, it will display all config values. See the
`--help` output for more options available.

## rustc `--print`

* Tracking Issue: [#9357](https://github.com/rust-lang/cargo/issues/9357)

`cargo rustc --print=VAL` forwards the `--print` flag to `rustc` in order to
extract information from `rustc`. This runs `rustc` with the corresponding
[`--print`](https://doc.rust-lang.org/rustc/command-line-arguments.html#--print-print-compiler-information)
flag, and then immediately exits without compiling. Exposing this as a cargo
flag allows cargo to inject the correct target and RUSTFLAGS based on the
current configuration.

The primary use case is to run `cargo rustc --print=cfg` to get config values
for the appropriate target and influenced by any other RUSTFLAGS.


## Different binary name

* Tracking Issue: [#9778](https://github.com/rust-lang/cargo/issues/9778)
* PR: [#9627](https://github.com/rust-lang/cargo/pull/9627)

The `different-binary-name` feature allows setting the filename of the binary without having to obey the
restrictions placed on crate names. For example, the crate name must use only `alphanumeric` characters
or `-` or `_`, and cannot be empty.

The `filename` parameter should **not** include the binary extension, `cargo` will figure out the appropriate
extension and use that for the binary on its own.

The `filename` parameter is only available in the `[[bin]]` section of the manifest.

```toml
cargo-features = ["different-binary-name"]

[package]
name =  "foo"
version = "0.0.1"

[[bin]]
name = "foo"
filename = "007bar"
path = "src/main.rs"
```

## scrape-examples

* RFC: [#3123](https://github.com/rust-lang/rfcs/pull/3123)
* Tracking Issue: [#9910](https://github.com/rust-lang/cargo/issues/9910)

The `-Z rustdoc-scrape-examples` flag tells Rustdoc to search crates in the current workspace
for calls to functions. Those call-sites are then included as documentation. You can use the flag
like this:

```
cargo doc -Z unstable-options -Z rustdoc-scrape-examples
```

By default, Cargo will scrape examples from the example targets of packages being documented.
You can individually enable or disable targets from being scraped with the `doc-scrape-examples` flag, such as:

```toml
# Enable scraping examples from a library
[lib]
doc-scrape-examples = true

# Disable scraping examples from an example target
[[example]]
name = "my-example"
doc-scrape-examples = false
```

**Note on tests:** enabling `doc-scrape-examples` on test targets will not currently have any effect. Scraping
examples from tests is a work-in-progress.

**Note on dev-dependencies:** documenting a library does not normally require the crate's dev-dependencies. However,
example targets require dev-deps. For backwards compatibility, `-Z rustdoc-scrape-examples` will *not* introduce a
dev-deps requirement for `cargo doc`. Therefore examples will *not* be scraped from example targets under the
following conditions:

1. No target being documented requires dev-deps, AND
2. At least one crate with targets being documented has dev-deps, AND
3. The `doc-scrape-examples` parameter is unset or false for all `[[example]]` targets.

If you want examples to be scraped from example targets, then you must not satisfy one of the above conditions.
For example, you can set `doc-scrape-examples` to true for one example target, and that signals to Cargo that
you are ok with dev-deps being build for `cargo doc`.

## output-format for rustdoc

* Tracking Issue: [#13283](https://github.com/rust-lang/cargo/issues/13283)

This flag determines the output format of `cargo rustdoc` and `cargo doc`, accepting `html` or `json`, providing tools with a way to lean on [rustdoc's experimental JSON format](https://doc.rust-lang.org/nightly/nightly-rustc/rustdoc_json_types/).

You can use the flag like this:

```
cargo rustdoc -Z unstable-options --output-format json
cargo doc -Z unstable-options --output-format json
```

## config-root

The `-Zconfig-root` flag enables the `root` key in `.cargo/config.toml`.

```toml
root = true
```

Cargo does not search the parent directories of a file that sets `root = true`.
`$CARGO_HOME/config.toml` still applies. This keeps the configuration of a
checkout separate from that of a checkout which encloses it. Without the key,
the arrays of both are joined, which passes flags such as `build.rustflags` to
the compiler twice.

Only a file found by the [hierarchical search](config.md#hierarchical-structure)
can set the key. It has no effect in a file loaded by `include` or `--config`.

Enable the flag on the command line, with `CARGO_UNSTABLE_CONFIG_ROOT=true`, in
the `[unstable]` table of the same file, or in `$CARGO_HOME/config.toml`.

## codegen-backend

The `codegen-backend` feature makes it possible to select the codegen backend used by rustc using a profile.

Example:

```toml
[package]
name = "foo"

[dependencies]
serde = "1.0.117"

[profile.dev.package.foo]
codegen-backend = "cranelift"
```

To set this in a profile in Cargo configuration, you need to use either
`-Z codegen-backend` or `[unstable]` table to enable it. For example,

```toml
# .cargo/config.toml
[unstable]
codegen-backend = true

[profile.dev.package.foo]
codegen-backend = "cranelift"
```

## gitoxide

* Tracking Issue: [#11813](https://github.com/rust-lang/cargo/issues/11813)

With the 'gitoxide' unstable feature, all or the specified git operations will be performed by
the `gitoxide` crate instead of `git2`.

While `-Zgitoxide` enables all currently implemented features, one can individually select git operations
to run with `gitoxide` with the `-Zgitoxide=operation[,operationN]` syntax.

Valid operations are the following:

* `fetch` - All fetches are done with `gitoxide`, which includes git dependencies as well as the crates index.
* `checkout` *(planned)* - checkout the worktree, with support for filters and submodules.

## git

* Tracking Issue: [#13285](https://github.com/rust-lang/cargo/issues/13285)

With the 'git' unstable feature, both `gitoxide` and `git2` will perform shallow fetches of the crate
index and git dependencies.

While `-Zgit` enables all currently implemented features, one can individually select
operations with the `-Zgit=operation[,operationN]` syntax.

Valid operations are the following:

* `shallow-index` - perform a shallow clone of the index.
* `shallow-deps` - perform a shallow clone of git dependencies.
* `checkout` - check out git dependencies with the `git` CLI
* `resolve-ref` - resolve git references (branches, tags, revs) with the `git` CLI
* `vcs-detection` - detect existing git repositories with the `git` CLI

**Details on shallow clones**

* To enable shallow clones, add `-Zgit=shallow-deps` for fetching git dependencies or `-Zgit=shallow-index` for fetching registry index.
* Shallow-cloned and shallow-checked-out git repositories reside at their own `-shallow` suffixed directories, i.e,
  - `~/.cargo/registry/index/*-shallow`
  - `~/.cargo/git/db/*-shallow`
  - `~/.cargo/git/checkouts/*-shallow`
* When the unstable feature is on, fetching/cloning a git repository is always a shallow fetch. This roughly equals to `git fetch --depth 1` everywhere.
* Even with the presence of `Cargo.lock` or specifying a commit `{ rev = "…" }`, gitoxide and libgit2 are still smart enough to shallow fetch without unshallowing the existing repository.

## script

* Tracking Issue: [#12207](https://github.com/rust-lang/cargo/issues/12207)

Cargo can directly run `.rs` files as:
```console
$ cargo +nightly -Zscript file.rs
```
where `file.rs` can be as simple as:
```rust
fn main() {}
```

A user may optionally specify a manifest in a `cargo` code fence in a module-level comment, like:
````rust
#!/usr/bin/env -S cargo +nightly -Zscript
---cargo
[dependencies]
clap = { version = "4.2", features = ["derive"] }
---

use clap::Parser;

#[derive(Parser, Debug)]
#[clap(version)]
struct Args {
    #[clap(short, long, help = "Path to config")]
    config: Option<std::path::PathBuf>,
}

fn main() {
    let args = Args::parse();
    println!("{:?}", args);
}
````

### Single-file packages

In addition to today's multi-file packages (`Cargo.toml` file with other `.rs`
files), we are adding the concept of single-file packages which may contain an
embedded manifest.  There is no required distinguishment for a single-file
`.rs` package from any other `.rs` file.

Single-file packages may be selected via `--manifest-path`, like
`cargo test --manifest-path foo.rs`. Unlike `Cargo.toml`, these files cannot be auto-discovered.

A single-file package may contain an embedded manifest.  An embedded manifest
is stored using `TOML` in rust "frontmatter", a markdown code-fence with `cargo`
at the start of the infostring at the top of the file.

Inferred / defaulted manifest fields:
- `package.name = <slugified file stem>`
- `package.edition = <current>` to avoid always having to add an embedded
  manifest at the cost of potentially breaking scripts on rust upgrades
  - Warn when `edition` is unspecified to raise awareness of this

Disallowed manifest fields:
- `[workspace]`, `[lib]`, `[[bin]]`, `[[example]]`, `[[test]]`, `[[bench]]`
- `package.workspace`, `package.build`, `package.links`, `package.autolib`, `package.autobins`, `package.autoexamples`, `package.autotests`, `package.autobenches`

The default `CARGO_TARGET_DIR` for single-file packages is at `$CARGO_HOME/target/<hash>`:
- Avoid conflicts from multiple single-file packages being in the same directory
- Avoid problems with the single-file package's parent directory being read-only
- Avoid cluttering the user's directory

The lockfile for single-file packages will be placed in `CARGO_TARGET_DIR`.  In
the future, when workspaces are supported, that will allow a user to have a
persistent lockfile.

### Manifest-commands

You may pass a manifest directly to the `cargo` command, without a subcommand,
like `foo/Cargo.toml` or a single-file package like `foo.rs`.  This is mostly
intended for being put in `#!` lines.

The precedence for how to interpret `cargo <subcommand>` is
1. Built-in xor single-file packages
2. Aliases
3. External subcommands

A parameter is identified as a manifest-command if it has one of:
- Path separators
- A `.rs` extension
- The file name is `Cargo.toml`

Differences between `cargo run --manifest-path <path>` and `cargo <path>`
- `cargo <path>` runs with the config for `<path>` and not the current dir, more like `cargo install --path <path>`
- `cargo <path>` is at a verbosity level below the normal default.  Pass `-v` to get normal output.

When running a package with an embedded manifest,
[`arg0`](https://doc.rust-lang.org/std/os/unix/process/trait.CommandExt.html#tymethod.arg0) will be the scripts path.
To get the executable's path, see [`current_exe`](https://doc.rust-lang.org/std/env/fn.current_exe.html).

### Documentation Updates

## gc

* Tracking Issue: [#12633](https://github.com/rust-lang/cargo/issues/12633)

The `-Zgc` flag is used to enable certain features related to garbage-collection of cargo's global cache within the cargo home directory.

#### Automatic gc configuration

The `-Zgc` flag will enable Cargo to read extra configuration options related to garbage collection.
The settings available are:

```toml
# Example config.toml file.

# Sub-table for defining specific settings for cleaning the global cache.
[cache.global-clean]
# Anything older than this duration will be deleted in the source cache.
max-src-age = "1 month"
# Anything older than this duration will be deleted in the compressed crate cache.
max-crate-age = "3 months"
# Any index older than this duration will be deleted from the index cache.
max-index-age = "3 months"
# Any git checkout older than this duration will be deleted from the checkout cache.
max-git-co-age = "1 month"
# Any git clone older than this duration will be deleted from the git cache.
max-git-db-age = "3 months"
# The least recently used content of the shared storage will be deleted above this size.
max-shared-storage-size = "100GiB"
```

Note that the [`cache.auto-clean-frequency`] option was stabilized in Rust 1.88.

[`cache.auto-clean-frequency`]: config.md#cacheauto-clean-frequency

### Manual garbage collection with `cargo clean`

Manual deletion can be done with the `cargo clean gc -Zgc` command.
Deletion of cache contents can be performed by passing one of the cache options:

- `--max-src-age=DURATION` --- Deletes source cache files that have not been used since the given age.
- `--max-crate-age=DURATION` --- Deletes crate cache files that have not been used since the given age.
- `--max-index-age=DURATION` --- Deletes registry indexes that have not been used since then given age (including their `.crate` and `src` files).
- `--max-git-co-age=DURATION` --- Deletes git dependency checkouts that have not been used since then given age.
- `--max-git-db-age=DURATION` --- Deletes git dependency clones that have not been used since then given age.
- `--max-download-age=DURATION` --- Deletes any downloaded cache data that has not been used since then given age.
- `--max-src-size=SIZE` --- Deletes the oldest source cache files until the cache is under the given size.
- `--max-crate-size=SIZE` --- Deletes the oldest crate cache files until the cache is under the given size.
- `--max-git-size=SIZE` --- Deletes the oldest git dependency caches until the cache is under the given size.
- `--max-download-size=SIZE` --- Deletes the oldest downloaded cache data until the cache is under the given size.
- `--max-build-age=DURATION` --- Deletes target and build directories that have not been used since the given age.

A DURATION is specified in the form "N seconds/minutes/days/weeks/months" where N is an integer.

A SIZE is specified in the form "N *suffix*" where *suffix* is B, kB, MB, GB, kiB, MiB, or GiB, and N is an integer or floating point number. If no suffix is specified, the number is the number of bytes.

```sh
cargo clean gc -Zgc
cargo clean gc -Zgc --max-download-age=1week
cargo clean gc -Zgc --max-git-size=0 --max-download-size=100MB
cargo clean gc -Zgc --max-build-age=7days
```

## open-namespaces

* Tracking Issue: [#13576](https://github.com/rust-lang/cargo/issues/13576)

Allow multiple packages to participate in the same API namespace

This can be enabled like so:
```toml
cargo-features = ["open-namespaces"]

[package]
# ...
```

## panic-immediate-abort

* Tracking Issue: [#16042](https://github.com/rust-lang/cargo/issues/16042)
* Upstream Tracking Issue: [rust-lang/rust#147286](https://github.com/rust-lang/rust/issues/147286)

Extends the `panic` profile setting to support the
[`immediate-abort`](../../rustc/codegen-options/index.html#panic) panic strategy.
This can be enabled like so:

```toml
# Cargo.toml
cargo-features = ["panic-immediate-abort"]

[package]
# ...

[profile.release]
panic = "immediate-abort"
```

To set this in a profile in Cargo configuration,
you need to use either `-Z panic-immediate-abort` CLI flag
or the `[unstable]` table to enable it.
For example,

```toml
# .cargo/config.toml
[unstable]
panic-immediate-abort = true

[profile.release]
panic = "immediate-abort"
```

## fine-grain-locking

* Tracking Issue: [#4282](https://github.com/rust-lang/cargo/issues/4282)

With `-Zfine-grain-locking`, Cargo can share the build directory with other
builds. Cargo takes a shared lock before inspecting a unit's existing files
and an exclusive lock before rebuilding it. Cargo runs units that share a
lock, such as documentation targets in the same package, one at a time.
Cargo keeps the locks protecting completed outputs until it finishes using
them.

On Linux with glibc, once every unit sharing a lock has finished
successfully, Cargo can let other builds read the outputs while their
dependents are still running. Cargo keeps exclusive access on other
platforms and on unsupported kernels or filesystems.

When building or checking multiple targets, Cargo can release a unit's
lock after its last use. On any platform, another build can then replace
that unit's outputs before the rest of the command finishes.

If another build is writing a unit, Cargo can continue planning and building
independent units while it waits. Once the lock becomes available, Cargo
can reuse the other build's output if it is fresh and accounts for changes
to its dependencies. If Cargo cannot establish this, it rebuilds the unit.
For example, another build may still hold exclusive locks on both a unit
and its dependency when Cargo first checks them. Even if that build has
finished writing both, Cargo may have to rebuild the unit with identical
inputs.

Cargo can postpone setting up a command until it knows the unit needs
rebuilding. A setup error can therefore surface after other commands
have run, even on a clean build.

Cargo can retry once with exclusive access to the build directory if
concurrent builds might be waiting on one another, if Cargo cannot safely
check a dependency with `--compile-time-deps`, or if there are too few
file descriptors for the unit locks. Cargo waits for running commands to
finish and releases its locks before retrying. Build commands may run
again, and Cargo may repeat diagnostics and JSON messages for individual
units.

A low file descriptor limit can also reduce the number of jobs Cargo runs
at once, including during the retry. Use `-v` to see when Cargo limits
parallel jobs or retries. `cargo fix` requests exclusive access from the
start.

On filesystems where Cargo skips locking, such as NFS, other builds may
still change files concurrently. If Cargo needs to retry and cannot lock
every required build directory exclusively, the build fails.

A build can fail or be interrupted after rebuilding a dependency but before
starting a dependent. The next build relies on filesystem timestamps to
detect that change. On filesystems with coarse timestamps, or when clocks
move backwards, Cargo can incorrectly reuse the dependent's old output.
If Cargo is terminated while a build command continues running, that
command can still change files used by a later build.

## Path Bases

* Tracking Issue: [#14355](https://github.com/rust-lang/cargo/issues/14355)

A `path` dependency may optionally specify a base by setting the `base` key to
the name of a path base from the `[path-bases]` table in either the
[configuration](config.md) or one of the [built-in path bases](#built-in-path-bases).
The value of that path base is prepended to the `path` value (along with a path
separator if necessary) to produce the actual location where Cargo will look for
the dependency.

For example, if the `Cargo.toml` contains:

```toml
cargo-features = ["path-bases"]

[dependencies]
foo = { base = "dev", path = "foo" }
```

Given a `[path-bases]` table in the configuration that contains:

```toml
[path-bases]
dev = "/home/user/dev/rust/libraries/"
```

This will produce a `path` dependency `foo` located at
`/home/user/dev/rust/libraries/foo`.

Path bases can be either absolute or relative. Relative path bases are relative
to the parent directory of the configuration file that declared that path base.

The name of a path base must use only [alphanumeric](https://doc.rust-lang.org/std/primitive.char.html#method.is_alphanumeric)
characters or `-` or `_`, must start with an [alphabetic](https://doc.rust-lang.org/std/primitive.char.html#method.is_alphabetic)
character, and must not be empty.

If the name of path base used in a dependency is neither in the configuration
nor one of the built-in path base, then Cargo will raise an error.

#### Built-in path bases

Cargo provides implicit path bases that can be used without the need to specify
them in a `[path-bases]` table.

* `workspace` - If a project is [a workspace or workspace member](workspaces.md)
then this path base is defined as the parent directory of the root `Cargo.toml`
of the workspace.

If a built-in path base name is also declared in the configuration, then Cargo
will prefer the value in the configuration. The allows Cargo to add new built-in
path bases without compatibility issues (as existing uses will shadow the
built-in name).

## native-completions
* Original Issue: [#6645](https://github.com/rust-lang/cargo/issues/6645)
* Tracking Issue: [#14520](https://github.com/rust-lang/cargo/issues/14520)

This feature moves the handwritten completion scripts to Rust native, making it
easier for us to add, extend and test new completions. This feature is enabled with the
nightly channel, without requiring additional `-Z` options.

Areas of particular interest for feedback
- Arguments that need escaping or quoting that aren't handled correctly
- Inaccuracies in the information
- Bugs in parsing of the command-line
- Arguments that don't report their completions
- If a known issue is being problematic

Feedback can be broken down into
- What completion candidates are reported
  - Known issues: [#14520](https://github.com/rust-lang/cargo/issues/14520), [`A-completions`](https://github.com/rust-lang/cargo/labels/A-completions)
  - [Report an issue](https://github.com/rust-lang/cargo/issues/new) or [discuss the behavior](https://github.com/rust-lang/cargo/issues/14520)
- Shell integration, command-line parsing, and completion filtering
  - Known issues: [clap#3166](https://github.com/clap-rs/clap/issues/3166), [clap's `A-completions`](https://github.com/clap-rs/clap/labels/A-completion)
  - [Report an issue](https://github.com/clap-rs/clap/issues/new/choose) or [discuss the behavior](https://github.com/clap-rs/clap/discussions/new/choose)

When in doubt, you can discuss this in [#14520](https://github.com/rust-lang/cargo/issues/14520) or on [zulip](https://rust-lang.zulipchat.com/#narrow/stream/246057-t-cargo)

### How to use native-completions feature:
- bash:
  Add `source <(CARGO_COMPLETE=bash cargo +nightly)` to `~/.local/share/bash-completion/completions/cargo`.

- zsh:
  Add `source <(CARGO_COMPLETE=zsh cargo +nightly)` to your `.zshrc`.

- fish:
  Add `source (CARGO_COMPLETE=fish cargo +nightly | psub)` to `$XDG_CONFIG_HOME/fish/completions/cargo.fish`

- elvish:
  Add `eval (E:CARGO_COMPLETE=elvish cargo +nightly | slurp)` to `$XDG_CONFIG_HOME/elvish/rc.elv`

- powershell:
  Add `CARGO_COMPLETE=powershell cargo +nightly | Invoke-Expression` to `$PROFILE`.

## feature unification

* RFC: [#3692](https://github.com/rust-lang/rfcs/blob/master/text/3692-feature-unification.md)
* Tracking Issue: [#14774](https://github.com/rust-lang/cargo/issues/14774)

The `-Z feature-unification` enables the `resolver.feature-unification`
configuration option to control how features are unified across a workspace.
If the `-Z feature-unification` unstable flag is not enabled,
then the `resolver.feature-unification` configuration will be ignored.

### `resolver.feature-unification`

* Type: string
* Default: `"selected"`
* Environment: `CARGO_RESOLVER_FEATURE_UNIFICATION`

Specify which packages participate in [feature unification](../reference/features.html#feature-unification).

* `selected`: Merge dependency features from all packages specified for the current build.
* `workspace`: Merge dependency features across all workspace members,
  regardless of which packages are specified for the current build.
* `package`: Dependency features are considered on a package-by-package basis,
  preferring duplicate builds of dependencies when different sets of features are activated by the packages.

## lockfile-publish-time

* Original Issue: [#5221](https://github.com/rust-lang/cargo/issues/5221)
* Tracking Issue: [#16271](https://github.com/rust-lang/cargo/issues/16271)

With `cargo generate-lockfile -Zunstable-options --publish-time <time>`,
package resolution will not consider any package newer than the specified time.

## Package message format

* Original Issue: [#11666](https://github.com/rust-lang/cargo/issues/11666)
* Tracking Issue: [#15353](https://github.com/rust-lang/cargo/issues/15353)

The `--message-format` flag in `cargo package` controls the output message format.
Currently, it only works with the `--list` flag and affects the file listing format,
Requires `-Zunstable-options`.
See [`cargo package --message-format`](../commands/cargo-package.md#option-cargo-package---message-format)
for more information.

## rustdoc depinfo

* Original Issue: [#12266](https://github.com/rust-lang/cargo/issues/12266)
* Tracking Issue: [#15370](https://github.com/rust-lang/cargo/issues/15370)

The `-Z rustdoc-depinfo` flag leverages rustdoc's dep-info files to determine
whether documentations are required to re-generate. This can be combined with
`-Z checksum-freshness` to detect checksum changes rather than file mtime.

## embed-metadata
* Original Pull Request: [#15378](https://github.com/rust-lang/cargo/pull/15378)
* Tracking Issue: [#15495](https://github.com/rust-lang/cargo/issues/15495)

Since Cargo 1.103.0, Cargo passes `-Cembed-metadata=no` by default for
rlibs built without a dylib in the same invocation.
This requires the stable rustc 1.101.0 release or newer. Cargo treats
1.101.0 prereleases, including nightly, beta and dev builds, as older
compilers because some predate the compiler option.

With older compilers Cargo keeps metadata embedded. An explicit
`-Zembed-metadata=no` request produces an error only when a build
includes a unit that would use the compiler option.

If you pass `-Zembed-metadata=no` to Cargo,
it will also pass `-Cembed-metadata=no` for dylib artifacts:

```console
cargo +nightly -Zembed-metadata=no build
```

Splitting dylib metadata is the default when both Cargo and rustc are
nightly and rustc meets the version requirement (for example, 1.102.0-nightly).

> Note that this flag is planned to be removed in the future, as the `no` behavior should become the default.

## `unstable-editions`

The `unstable-editions` value in the `cargo-features` list allows a `Cargo.toml` manifest to specify an edition that is not yet stable.

```toml
cargo-features = ["unstable-editions"]

[package]
name = "my-package"
edition = "future"
```

When new editions are introduced, the `unstable-editions` feature is required until the edition is stabilized.

The special "future" edition is a home for new features that are under development, and is permanently unstable. The "future" edition also has no new behavior by itself. Each change in the future edition requires an opt-in such as a `#![feature(...)]` attribute.

## `fix-edition`

`-Zfix-edition` is a permanently unstable flag to assist with testing edition migrations, particularly with the use of crater. It only works with the `cargo fix` subcommand. It takes two different forms:

- `-Zfix-edition=start=$INITIAL` --- This form checks if the current edition is equal to the given number. If not, it exits with success (because we want to ignore older editions). If it is, then it runs the equivalent of `cargo check`. This is intended to be used with crater's "start" toolchain to set a baseline for the "before" toolchain.
- `-Zfix-edition=end=$INITIAL,$NEXT` --- This form checks if the current edition is equal to the given `$INITIAL` value. If not, it exits with success. If it is, then it performs an edition migration to the edition specified in `$NEXT`. Afterwards, it will modify `Cargo.toml` to add the appropriate `cargo-features = ["unstable-edition"]`, update the `edition` field, and run the equivalent of `cargo check` to verify that the migration works on the new edition.

For example:

```console
cargo +nightly fix -Zfix-edition=end=2024,future
```

## section-timings
* Original Pull Request: [#15780](https://github.com/rust-lang/cargo/pull/15780)
* Tracking Issue: [#15817](https://github.com/rust-lang/cargo/issues/15817)

This feature can be used to extend the output of `cargo build --timings`. It will tell rustc
to produce timings of individual compilation sections, which will be then displayed in the timings
HTML/JSON output.

```console
cargo +nightly -Zsection-timings build --timings
```

## Build analysis

* Original Issue: [rust-lang/rust-project-goals#332](https://github.com/rust-lang/rust-project-goals/pull/332)
* Tracking Issue: [#15844](https://github.com/rust-lang/cargo/issues/15844)

The `-Zbuild-analysis` feature records and persists detailed build metrics on disk,
with new commands to query past builds.

When enabled,
Cargo writes build logs in JSONL format to the `$CARGO_HOME/log/` directory
Each cargo invocation produces a log file named with a unique session ID.
These logs contain timing information, rebuild reasons, and other build metadata
that can be analyzed with the `cargo report` subcommands.

To enable build analysis, add the following [Cargo configuration](config.md):

```toml
# Example config.toml file.

[unstable]
build-analysis = true

# Enable the build metric collection
[build.analysis]
enabled = true
```

Setting it on a stable toolchain only emits an unknown config warning,
so it's safe to keep enabled in your Cargo configuration.

### `cargo report` commands

The following commands are available under `-Zbuild-analysis`:

- `cargo report sessions` --- Lists previous build sessions.
  Use this to find session IDs for other report commands.
- `cargo report timings` --- Generates an HTML timing report from a previous session,
  similar to `cargo build --timings` but without rebuilding.
- `cargo report rebuilds` --- Reports why crates were rebuilt,
  helping diagnose unexpected recompilations.

## compile-time-deps

This permanently-unstable flag to only build proc-macros and build scripts (and their required dependencies),
as well as run the build scripts.

It is intended for use by tools like rust-analyzer and will never be stabilized.

Example:

```console
cargo +nightly build --compile-time-deps -Z unstable-options
cargo +nightly check --compile-time-deps --all-targets -Z unstable-options
```

## `rustc-unicode`
* Tracking Issue: [rust#148607](https://github.com/rust-lang/rust/issues/148607)

Enable `rustc`'s unicode error format in Cargo's error messages

## rustdoc mergeable info

* Original Pull Request: [#16309](https://github.com/rust-lang/cargo/pull/16309)
* Tracking issue: [#16306](https://github.com/rust-lang/cargo/issues/16306)
* Tracking rustc issue: [rust-lang/rust#130676](https://github.com/rust-lang/rust/issues/130676)

The `-Z rustdoc-mergeable-info` leverage rustdoc's mergeable crate info,
so that `cargo doc` can merge cross-crate information
(like the search index, source files index, etc.)
from separate output directories,
and run `rustdoc` in parallel.

## json-target-spec
* Tracking Issue: [rust-lang/rust#151528](https://github.com/rust-lang/rust/issues/151528)

The `-Z json-target-spec` CLI flag enables the ability to use [custom target spec JSON files](https://doc.rust-lang.org/nightly/rustc/targets/custom.html) as a target.

```console
cargo +nightly build --target my-target.json -Z json-target-spec
```

This usually must be combined with [build-std](#build-std).

## hint-msrv
* Tracking Issue: [rust-lang/rust#157574](https://github.com/rust-lang/rust/issues/157574)

The -`Z hint-msrv` CLI flag enables Cargo to pass `package.rust-version` to rustc which can affect which lints are emitted.

You can set this via your global `~/.cargo/config.toml`, and nightly Cargo will
automatically use it, while stable Cargo will silently ignore the unstable
option:

```toml
[unstable]
hint-msrv = true
```

## shared-object-storage
* Tracking Issue: [rust-lang/cargo#17453](https://github.com/rust-lang/cargo/issues/17453)

Enables Cargo to automatically deduplicate files across build units and workspaces by hardlink/[reflinking](https://btrfs.readthedocs.io/en/latest/Reflink.html)
against a shared content addressable object storage located in `~/.cargo/storage`.

You can set this via your global `~/.cargo/config.toml`, and nightly Cargo will
automatically use it, while stable Cargo will silently ignore the unstable
option:

```toml
[unstable]
shared-object-storage = true
```

Cargo can reuse an existing storage entry for a fresh unit. It creates a
missing entry only when rebuilding that unit or when it holds the build
directory lock exclusively. With [fine-grain locking](#fine-grain-locking)
or on a filesystem where Cargo skips locking, a fresh unit can therefore
remain outside shared storage across builds.

Note that some configuration options can improve or degrade the storage reduction rate.
A notable example of this [`profile.trim-paths`](profiles.md#trim-paths) which helps by reducing the number of absolute paths in compiler outputs making more deduplication possible.

The current local format lives in `$CARGO_HOME/storage/v2`. Older storage
directories remain separate. Let any older Cargo processes finish before
removing an unused directory. To collect unpinned data in the current
store, preview the effects before removing `--dry-run` from this command.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=0 --dry-run
```

Cargo also collects this store automatically, at most once in the time that
[`cache.auto-clean-frequency`] sets. It keeps up to 100 GiB of content, which
`cache.global-clean.max-shared-storage-size` changes with [`-Zgc`](#gc). If another
build uses the store at that time, the next command tries again. Offline
commands do not collect.

Use `--max-shared-storage-age=30days` to expire old entries, or
`--max-shared-storage-size=2GiB` to retain at most 2 GiB of content.
Cargo considers the most recently used roots first and charges each
shared file once. A root that will not fit can be evicted in its entirety.
Collection can evict entries used by other workspaces and discard pending
uploads for evicted indexes. It leaves the configured provider alone.
A later build can fetch those entries again. Collection skips a busy store.

To inspect usage without collecting anything, run the following command
when no builds are using this store.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-report
```

The JSON object counts `build_roots`, `named_roots`, `objects` and `manifests`.
`pending_uploads` counts valid pending records across all destinations,
including obsolete requests awaiting cleanup. The report never contacts
a destination. Use [publication and recovery](#waiting-for-build-cache-publication)
to drain the queue for one destination before collecting local entries.
`content_bytes` is the sum of logical object and manifest lengths, including
unreferenced files awaiting collection. Indexes, locks, pending uploads,
staging space and provider data are excluded. Disk usage can differ due to
compression, hard links and copy-on-write. The report does not verify file
contents and cannot be combined with collection limits.

The detailed local inventory also traces the records reachable from each root.
For example, if two roots share a 10 MiB object, it contributes 20 MiB to
`referenced_content_bytes` and 10 MiB to `unique_referenced_content_bytes`.
Repeated references within one root count once. The difference measures
logical sharing across roots. On Unix, `allocated_content_bytes` sums file
blocks once per inode, including unreferenced content. Shared extents can
still overlap. Other platforms report `null`. Missing or damaged manifests
can hide further references, so `missing_records` covers only distinct
absent records that Cargo could identify.

Local cache health counters count events. Reading a damaged object and
then replacing it can record two observations of corruption and one repair.
A mismatch between stored and expected contents counts as corruption.
Missing files, unreadable records and unrecognized index formats have
separate counters. A missing file alone cannot establish an eviction.
During collection, `evicted_roots` counts removed indexes and
`removed_content_bytes` counts logical object and manifest lengths removed,
even if other links keep the space allocated. Dry runs record no removals.

After an interrupted build, retry with the same Cargo home. Cargo verifies
restored files and can replace damaged objects and manifests on republication.
If repeated failures point to this cache, compare a clean uncached build
and try a new Cargo home. Keep the same toolchain and dependency sources.
Changing Cargo homes can also change configuration and credentials.
Do not copy indexes between storage versions. Each version repopulates
independently. To roll back, keep the previous version directory until
all users have switched. Local storage and the shared directory provider
have independent version numbers. A client that cannot decode a provider
index leaves it alone and can still compile locally. If an upgrade requires
a different provider format, use a separate destination and let each client
finish publishing to its original destination before retiring it.

## source-cache

With `-Zsource-cache`, Cargo can recover missing registry archives and
pinned Git dependencies from shared storage. This works independently of
[build caching](#build-cache). Use the same trusted [directory](#sharing-compiled-libraries-through-a-directory)
or [local service](#sharing-compiled-libraries-through-a-local-service)
to share sources across Cargo homes. The store can contain private source
code. Only share it with readers and publishers you trust.

```console
$ cargo +nightly fetch --locked -Zsource-cache
$ cargo +nightly build --locked --offline -Zsource-cache
```

Keep the lockfile and the same source configuration. Cargo checks archives
against the registry checksum. Offline, a trusted index entry can fill a
gap in the local index. A seed cannot update an existing entry. Online
index updates still use the registry. A missing or invalid snapshot leaves
the usual fetch path and offline restrictions in effect. Offline builds
can read local directories and never contact the storage service.

Git snapshots contain the pinned commit, trees and blobs. Cargo checks the
full object IDs, constructs a local repository and checks out the requested
revision. Each submodule needs its own matching revision. Snapshots do not
supply repository history, hooks or configuration. Cargo skips unsupported
sources, including URLs containing credentials and checkouts using `-Zgit=checkout`.
The `git` transport account in `ssh://git@host/path` is supported. The
snapshot key includes the parsed remote URL, including its scheme, account,
port and path. Other usernames, passwords, queries and fragments prevent
reuse. Authentication settings remain local. `net.git-fetch-with-cli`
and Gitoxide fetch work with the same snapshots as libgit2.
On Unix a symbolic link may point directly to a tracked regular file in
the same repository. Link paths and targets must use ASCII. Absolute links,
chains, directory links and links through submodules prevent reuse. The
build cache checks both the link text and file contents for Git packages.
Keep a normal source of dependencies
available when resolving new revisions.

## virtual-paths

On Linux, `-Zvirtual-paths` gives different checkouts the same names during
compilation. A package checked out at `/home/me/a/app` and `/home/me/b/app`
can see `/cargo/source/app` in both builds. Cargo creates one Bubblewrap
namespace per command. Rustc, build scripts, macros, native tools and programs
started by Cargo see the same mounts. Each checkout still has its own outputs
unless you explicitly select shared directories.

```console
$ cargo check -Zvirtual-paths
$ cargo run -Zvirtual-paths
$ cargo vfs -Zvirtual-paths
```

This requires Bubblewrap (`bwrap` on PATH or supplied by the Cargo package)
and permission to create user, mount and PID namespaces. Cargo fails if the
root is occupied or setup fails. Ordinary mode retains access to host files,
devices and networking. **Do not use this to sandbox untrusted code.**

The flag applies to `build`, `check`, `rustc`, `rustdoc`, `doc`, `run`, `test`,
`bench` and the experimental `vfs` command. Other commands including
`metadata` and `clean` use the physical paths. You can enable it for a
workspace in `.cargo/config.toml` or set `CARGO_UNSTABLE_VIRTUAL_PATHS=true`.
The following example limits the rollout to checks. Omit `commands` to use all
supported commands. `vfs` remains available for inspection and execution.

```toml
[unstable]
virtual-paths = true

[virtual-paths]
commands = ["check"]
root = "/cargo" # choose a free, single top-level directory
```

| Build path | Contents |
| --- | --- |
| `/cargo/source` | Workspace or common source root selected by `-Zroot-dir` |
| `/cargo/dependencies/NAME` | Materialized file or directory |
| `/cargo/build` | Writable build directory, normally also the target directory |
| `/cargo/target` | Target directory when distinct from the build directory |
| `/cargo/generated` | Reusable script outputs in Cargo storage |
| `/cargo/native-out` | Optional native script output mount with `virtual-paths.native-folders` |
| `/cargo/registry`, `/cargo/git` | Registry and Git checkouts in Cargo home |
| `/cargo/toolchain` | Read-only default compiler sysroot |
| `/cargo/tmp` | Private temporary directory for this invocation |

Cargo sets `PWD` and `TMPDIR` for build programs. Observed build scripts
receive separate subdirectories under `/cargo/tmp`. Paths in `[env]` entries
marked `relative = true` use the logical source roots.

Set `virtual-paths.output-env = true` to give build scripts, rustc,
rustdoc and their children logical output paths in an open environment.
This includes procedural macros and compile-time `env!` values. Cargo
maps inherited `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and
`CARGO_BUILD_BUILD_DIR` only when the value exactly matches the selected
absolute host path. Relative paths, alternate spellings, different defaults
overridden by `--target-dir`, effective `[env]` settings and closed
environments keep their values. A build script's `rustc-env` directives
still take precedence for its package and doctests. Programs launched by
`cargo run` keep their original runtime values. A compiled-in logical path
requires a compatible virtual layout to be usable.

A path that crosses an output mount with `..` reaches the virtual
parent. For example, when `CARGO_TARGET_DIR` is `/cargo/build`,
`$CARGO_TARGET_DIR/../source` names the mounted source tree, even if
the physical target directory has a different sibling named `source`.
An unmounted sibling such as `$CARGO_TARGET_DIR/../dist` is temporary.
Writes there can succeed and disappear when the layout closes. This
also applies to a script that starts plain Cargo with such a
`--target-dir`.

Use explicit host paths for outputs that must survive outside the mapped
directories. Setting `virtual-paths.output-env = false` on the outer
command keeps the physical spelling of the three inherited variables
above. It has no effect on `OUT_DIR`, which still uses the virtual layout.

Output mapping is disabled by default. Setting `virtual-paths.output-env = true`
fixes the layout even if no variable matches. Commands in a virtual
session inherit the session's choice when they omit the setting. They
cannot override it. Outside a session, a nested virtual command must
also enable the setting to adopt an outer layout that uses it.

A nested virtual command can adopt the existing workspace and mounts.
Replacing them could redirect relative paths or configuration files, so Cargo
rejects a change of layout before remounting. Even a command excluded
by `virtual-paths.commands` can require a remount to use separate outputs
with an existing frozen workspace. Disable `virtual-paths.output-env` on
the outer command for such builds. For live inputs, plain Cargo can use
separate target and build directories or a profile with a different
output directory.

While output mapping is active, Cargo tells scripts and compilers which
build and artifact directories are locked, even in closed environments.
Nested Cargo inherits this guard and rejects reuse of a locked directory.
Cross-compilation also locks the host profile directory. Without mapping
or an inherited guard, choose separate output directories or a separate
profile to avoid waiting for the parent.

An explicit `--sysroot` takes precedence. Existing host locations such as `/nix/store` remain
available.

When the outer command has `virtual-paths.output-env` disabled and runs
outside an explicit session, nested virtual Cargo commands can use a
separate target directory to avoid waiting on the outer build's locks.
For an unrestricted, unbundled frozen workspace, use the same
layout settings, including any custom `virtual-paths.root`. When the outer
build uses the default root, the nested command can also leave all
input settings at their defaults apart from `commands`. Cargo compares
the output policy separately. A nested command using separate output
mounts can enable `virtual-paths.output-env` for its own builds. Cargo
ignores `virtual-paths.native-folders` when comparing input settings. An adopted
layout keeps the outer mount plan. Set `storage.build-cache-native-folders = false`
to prevent new native allocations even with a mount. The nested build
keeps the captured inputs even if the host checkout has changed.

### Metadata-only dependency restores

When building a Rust library in a fresh worktree, the compiler may need
only its dependencies' metadata. To skip downloading and installing
unneeded intermediate archives, use `-Zbuild-cache` and
`-Zvirtual-paths` with this setting.

```toml
[build-cache]
metadata-only-dependencies = true
```

Cargo checks the whole graph before applying this option. All units must
build ordinary Rust libraries, and every dependency edge must use a
separate `.rmeta` file. On a cache hit Cargo verifies and installs that
file, replays diagnostics and can omit the dependency's `.rlib`.
Requested libraries and local compilations still produce complete outputs.
An invocation that links a program, uses build scripts, procedural macros,
wrappers, custom compiler arguments or a configured linker, requests JSON,
or exports artifacts retains the usual behavior. Verification, shared
object storage, binary dependency tracking and checksum freshness also
disable this option.

Use this option only when no other tool or source file needs the
intermediate archives. A partial restore leaves the unit's fingerprint
invalid and does not publish an incomplete cache entry. Subsequent builds
may repeat cache lookups. A later command needing full outputs fetches
or rebuilds them. Turn this setting off to populate an offline cache or
to keep the target ready for repeated commands.

### Local library archives

To save local storage across edits to large libraries, try the following
with `-Zbuild-cache`. On physical paths the workspace library must already
be eligible for sharing. This requires [`trim-paths`](profiles.md#trim-paths)
set to `"all"` or `"object"` in the active profile. For example, to try
this with full trimming in a development build, use the following Cargo
configuration.

```toml
[profile.dev]
trim-paths = "all"

[build-cache]
local-archives = true
```

When there is no persistence provider configured, Cargo can store the
members of a new large `.rlib` separately in the existing object store.
On physical paths this applies to workspace members. With
`-Zvirtual-paths` it also applies to dependencies outside the workspace,
and the virtual layout can satisfy the path requirements without trimming.
Identical payloads share storage across library versions. Cargo checks the member contents
and the complete archive digest before installing a private copy. Missing
or damaged objects cause a cache miss. The final output is still a normal
library. Reading and writing many objects can take longer than using one file.
For a single revision the extra objects can also use more space.

The experimental writer handles ordinary archives from 8 MiB through
2 GiB with 2 to 1,024 ASCII member headers. It splits payloads at 8 MiB
and preserves padding and order. Other files use whole objects. Turning
this option off stops new captures in this format. Existing local entries
remain readable when Cargo works locally, including when `--offline`
disables the configured service. With an active provider, a metadata-only
consumer can still use the local metadata. A consumer that needs the
full library uses an equivalent whole object or compiles again to populate it.

### Declaring and discovering inputs

By default Cargo discovers external path dependencies through package
manifests, including those of external workspaces. It captures their source
roots in the existing shared object store and mounts verified copies read-only.
It uses the directory's basename unless you map the package explicitly.
Use unique names when multiple directories have the same basename. To add
other files used by a build script, native tool or `include_bytes!`, configure
paths relative to the workspace root, or use absolute paths.

```toml
[virtual-paths]
discover = true
snapshot = true

[virtual-paths.inputs]
schemas = "../schemas"
license = "../../shared/LICENSE"
```

Cargo resolves manifest dependencies using the original package relationships.
A sibling of the source root is also accessible by its original basename
under the virtual root. For instance `../schemas` from `/cargo/source` points
to `/cargo/dependencies/schemas`. Conflicting aliases are rejected. Arbitrary
programs can compute paths Cargo cannot discover. Set `discover = false`
to require explicit mappings.

For paths through several parent directories, use `virtual-paths.relative-depth`.
Suppose the workspace is `apps/team/app` under a common ancestor. The following
configuration makes its logical path `/cargo/source/apps/team/app` and preserves
the relative path from the workspace to one file.

```toml
[virtual-paths]
relative-depth = 3
snapshot = true

[virtual-paths.inputs]
schema = "../../../assets/schemas/value"
```

Cargo creates the parent directories under `/cargo/source` and mounts each
input separately. The file appears at `/cargo/source/assets/schemas/value`
and also through the alias `/cargo/dependencies/schema`. Other files under
`assets` stay out of this tree. Normal mode still exposes host paths.
Use the restricted mode options below to limit host access.

The depth counts parents of the source root, which defaults to the workspace
and can be set with `-Zroot-dir`. Choose 1 to 32 parents below the filesystem
root. All mapped and discovered inputs must be below that ancestor. Use
disjoint canonical roots with UTF-8 path components. Cargo rejects overlapping
roots, ambiguous aliases and relative manifest dependencies that leave the
ancestor. Include only the directories and files needed by the build. This
option changes compiler-visible names and participates in cache identity.

By default the source is the live checkout. Cargo projects linked Git and
Jujutsu administration files into the view so read-only version queries
can follow their pointers. `snapshot = true` selects a read-only snapshot of
the source as well. Root-level `.git`, `.jj`, `.work`, `.worktrees`, `target`,
the Cargo home and storage are excluded from input snapshots. Automatic
capture also excludes the active output directories. Other files including
ignored and untracked files can be included. Lockfile updates go to the host.
Use `--locked` when the source should remain unchanged.

For automatic snapshots and graph export, `exclude = ["docs/drafts", "scratch"]`
under `[virtual-paths]` omits specific paths relative to the source root.
Use only paths the build can do without. A relative path containing `..` is
rejected. Explicit `--capture` and `--preview` have their own input root and
do not apply workspace exclusions.

To avoid copying external inputs, choose an explicit policy per name.

```toml
[virtual-paths.live]
notes = "../shared-notes"

[virtual-paths.immutable]
sdk = "/nix/store/…-sdk/include"
```

Both mounts are read-only through their logical names. Live files can change
through the host, are incompatible with restricted mode and have ordinary
live freshness semantics. Immutable inputs require a canonical read-only file
or directory under a trusted `storage.immutable-roots` entry. Symlinks are
rejected. The identity is based on the path. The owner must guarantee that
the contents never change and keep the entry alive during use. Graph export
captures the actual bytes of both types.

Cargo normally retains a disposable read-only view of each digest across
commands in the shared store. It verifies contents, modes, timestamps and
links before reuse and holds a lease against cooperating writers and garbage
collection. Other processes running as the same user may still modify host
files. For a private copy of each automatically captured tree, use
`ephemeral = true`. With that setting a positive `memory-budget` in bytes
allows temporary staging in an executable tmpfs at `/dev/shm`. Cargo charges
a conservative estimate per tree, checks free capacity and falls back to
ordinary staging. The budget governs admission, without limiting OS memory
use. Cargo also checks available memory and visible cgroup v2 limits.
A missing or tight limit can rule out tmpfs. Pinned snapshots and replay
still use shared views with this policy.

With `ephemeral = true`, a positive `cleanup-budget` in bytes lets Cargo
keep one completed disk input under `$CARGO_HOME/.virtual-retired-v1`.
The next such command removes it, overlapping removal with preparation
when a helper is available. Set `cleanup-budget = 0` for one invocation
to drain the slot without keeping a replacement. Otherwise the last
retired input remains on disk, including its source contents.

Cargo considers directories of at least 128 entries and charges their
file bytes plus 8 KiB per entry. Actual filesystem usage can differ.
The slot is private to the Cargo home. A busy slot, insufficient free
space, different mounts or command failure leave cleanup synchronous.
Restricted builds, private snapshots, memory stages and retained shared
views never enter the queue. The default is immediate removal.

For stronger protection from edits through host aliases, set
`private-budget = 67108864` under `[virtual-paths]`. Cargo creates a private
64 MiB tmpfs in a separate namespace, populates it from verified snapshots
and mounts the result read-only for the build. The host sees an empty
mount point. Size the budget for all captured trees including page rounding.
Exhaustion fails the operation. This option implies source snapshots and is
incompatible with live external inputs, ephemeral staging and memory-budget.
The extra namespace and private copies make sense when several commands
share one session. A same-user debugger can still inspect processes.

Use `workers = 2` to hash and store files or populate a new tree with up
to two concurrent workers. Capture processes batches of up to 512 names
while the containing directory stays open. It joins all writers before
publishing the manifest. The default is one. Values from one through four
are supported.
Cargo caps workers by available parallelism and configured build jobs.
With an inherited jobserver, helpers need an immediately available token.
Ancestors, links and final directory modes are handled serially.

`restricted = true` also enables source snapshots, disables networking and
mounts most host paths read-only. It requires `--frozen` or `--locked --offline`.
Processes can still read the host and access devices, Cargo home, writable
build directories and local services. The view does not guarantee hermeticity.

To limit automatic host discovery further, supply a list of read-only
`host-inputs` and optionally a list of environment names to pass through.
For example, on a host using a Nix toolchain you could use

```toml
[virtual-paths]
restricted = true
host-inputs = ["/nix/store", "/bin/sh"]
pass-env = ["SOURCE_DATE_EPOCH"]
```

Put the target, build directory and Cargo home outside the source.
Include all needed runtime libraries and tools. The child gets private
IPC and UTS namespaces, a minimal device tree, a new proc mount, the
selected source and input mounts, Cargo and the toolchain. Cargo keeps
`PATH`, `HOME`, `USER`, `LANG`, `TERM`, output locations, Cargo home and
jobserver settings. Cargo configuration can set further variables.
Host configuration outside these roots may disappear on reentry.
Cargo home, including any credentials and caches, and outputs remain
accessible. Use a dedicated home and trusted projects. This feature
does not isolate untrusted code.

With `restricted = true` and `host-inputs`, set `clean-home = true` for
a fresh writable Cargo home per launch. The registry, Git and generated
mounts then use the same empty home. Put outputs outside it. The build
cannot rely on the original Cargo configuration, caches, credentials or
history. Supply the policy in the command or captured configuration so
that it can be loaded again in the namespace. Use frozen projects whose
dependencies are already included in their inputs, such as vendored
sources. The host still prepares the snapshot and toolchain before entry.
Explicit host inputs and output locations remain trusted.

### Transferring snapshots

```sh
cargo vfs -Zvirtual-paths --preview ../schemas
id=$(cargo vfs -Zvirtual-paths --capture ../schemas --publish)
cargo vfs -Zvirtual-paths --inspect "$id"
cargo vfs -Zvirtual-paths --materialize "$id" --output restored
cargo vfs -Zvirtual-paths --materialize "$id" --subtree api/v1 --output api-v1
cargo build -Zvirtual-paths --config "virtual-paths.snapshots.schemas='$id'"
```

Snapshot operations work outside a workspace. Preview computes a
manifest without inserting objects. Inspection fetches metadata without
requesting file contents. Both report total and distinct bytes, a map from
hex-encoded names to UTF-8 paths (null for other names), directory hashes
and the canonical manifest. Directory hashes allow comparing nested trees.
Use the snapshot ID for restoration. A subtree selection fetches only required
objects and their containing batches, and must be a file or a directory
whose links stay within that directory. The destination must be absent.

Use `--directory-objects` on both `--preview PATH` and `--capture PATH`
to store an explicitly selected directory as a graph. Each directory
references sorted entries or pages of up to 256 entries. Identical pages
and subdirectories share objects across snapshots. File digests remain
unchanged. The root still carries the full inventory of distinct objects
so a single storage lease and garbage collection root cover the graph.
Directory metadata is limited to 16 MiB. Readers fetch and validate it
before fetching selected file payloads. This can cost more than a flat
manifest, especially for small trees.

Use the resulting `snapshot` ID with `--expect`, `--inspect`, `--derive` and
`--materialize` as usual. The additional `flat_snapshot` field reports the
equivalent flat manifest ID for comparison. A separate flat snapshot is
only available if you captured it. Derived generations retain the format
of their baseline. Existing flat snapshots remain readable. Use a reader
with directory object support when transferring the new format.

Use repeated `--include PATH` arguments on preview, capture or graph export
to select disjoint relative files or subtrees. Cargo preserves their
ancestor directories and skips siblings. Names must be canonical, with
no parent traversals. The resulting tree must still have self-contained
links. A missing or excluded selection is an error.

For a workspace containing only simple Rust libraries, `--library-inputs`
can select the lockfile, manifests, reachable file modules and direct data
includes. The resulting tree is intended for `check --workspace --lib --frozen`.
It omits other targets, unrelated data and unrelated Rust files.

```console
cargo vfs -Zvirtual-paths --preview . --library-inputs
cargo vfs -Zvirtual-paths --export --library-inputs
```

Use the option with preview, capture or export in place of `--include`.
For publication, supply `--expect` with the reviewed snapshot or graph ID.
Cargo checks the selected files against the captured objects and repeats
module discovery before publication. The workspace needs a regular lockfile,
a `[workspace]` table, and at most 64 packages in the root or literal child
directories. Use simple package metadata and direct path dependencies
between listed members. Features can enable optional local dependencies.
Cargo includes every potential dependency, even with its feature disabled.
Selection follows ordinary file and inline modules and checks both
file names at every external module declaration. It also accepts literal
`#[path = "platform/unix.rs"]` overrides directly before file modules at the
top level of a source file. The selection is limited to 1,024 files.
Direct `include_str!("assets/text")`, `include_bytes!("data")` and
`include!("constants.rs")` expressions select files relative to the Rust file
containing the invocation. These paths must be plain, unescaped descendants
without hidden components. Included code and path overrides cannot declare
further modules. Cargo follows both branches of conditional compilation,
so even a disabled module must be present. It accepts common built-in
attributes such as `cfg`, `derive` and `allow`, and macros such as `assert!`
and `println!`. Ambiguous macro imports, user-defined macros, `cfg_attr`,
build scripts, workspace Cargo configuration and unknown syntax can prevent
selection.
Use explicit paths or a full capture for other projects.

To review a change, pass `--changes-from ID` with `--preview PATH` or
`--inspect ID`. The changes use hex-encoded names for additions, removals
and modifications. `added_bytes` counts newly referenced distinct blobs.
Mutable comparisons scan twice to catch changes during review. Neither
a stable timestamp nor the absence of filesystem events proves freshness.

When you already have a complete change set, you can also derive a new
generation directly from stored objects.

```sh
base=$(cargo vfs -Zvirtual-paths --capture schemas)
patch=$(cargo vfs -Zvirtual-paths --capture next-version)
next=$(cargo vfs -Zvirtual-paths --derive "$base" --put api/v1="$patch" --remove obsolete)
cargo vfs -Zvirtual-paths --inspect "$next" --changes-from "$base"
```

Each `--put` replaces or adds a regular file or subtree under an existing
directory. `--remove` must name an existing member. Supply up to 256 disjoint
operations. The original snapshot remains unchanged. Cargo resolves
retained objects using their original provider roots, validates the new
manifest and registers it locally. The caller must include every intended
edit. No checkout is consulted. Cargo verifies the actual file bytes when
materializing the new tree.

If you have an independently reviewed target snapshot ID, add
`--expect ID` to `--derive`. Cargo checks the final ID before storing or
registering the derived manifest. A dropped edit or a stale baseline
that changes the result fails this check. Use the same snapshot format
as the baseline, including `--directory-objects` when previewing a target
for a directory graph. This check cannot establish that a mutable checkout
was read atomically. If the change history is incomplete, capture the
whole target again from a stable source.

On a cold store, add `--stream` to `--capture` to stage large files while
hashing. This can write unnecessary temporary data on a warm store.
Small members are buffered individually in either mode.

The 64-digit BLAKE3 identifier covers the versioned manifest, names,
file contents, directory structure, permissions and internal relative symlinks.
Special files and escaping links are rejected. Limits include 65,536 entries,
4 GiB of file data and 128 path levels. Times are normalized. Capture uses the
same object storage and garbage collection as other Cargo data. Keep another
copy of important inputs.

Only `--publish` requests upload of a snapshot to a configured provider.
Review the entire directory first. To enforce the result of `--preview`,
pass its `snapshot` ID to `--expect ID` together with `--capture`. If the
contents differ, Cargo fails before requesting an upload. A local copy can
still be present in the shared store. This is independent of publishing build
products with [build caching](#build-cache). On demand Cargo fetches the
manifest and missing objects and reconstructs the complete selected tree
before starting tools. Cargo groups small objects into bounded transport
batches. Earlier loose snapshots remain readable. Use an updated Cargo
reader on receiving machines for snapshots published in the packed format.
Configured IDs are verified and reused in the shared store under
`views-v1`. They can satisfy a sibling path
dependency even when its original checkout is absent. Changing a snapshot
invalidates dependent builds even if the files have identical timestamps.

### Replaying a source graph

For a locked workspace with sibling inputs, export a portable graph of
content IDs. Run the last command from a new directory, possibly on another
machine with access to the same provider.

```sh
cargo generate-lockfile
graph=$(cargo vfs -Zvirtual-paths --export)
cargo vfs -Zvirtual-paths --inspect-graph "$graph"
# Review the source and sibling IDs using cargo vfs -Zvirtual-paths --inspect ID.
cargo vfs -Zvirtual-paths --export --expect "$graph" --publish
cargo vfs -Zvirtual-paths --replay "$graph" -- check --workspace
```

Export requires a `Cargo.lock` in the workspace. Use `-Zroot-dir=..` on
export to capture a common ancestor when inputs refer to one another through
relative paths. To preserve relative paths with less exposure, select
the required subtrees explicitly, for example
`--export -Zroot-dir=../.. --include dir/app --include other/schema`.
Include all required manifests, the lockfile, configuration, source files
and other inputs. This selection covers the source root. Separately mapped
inputs are captured in full. By default external inputs must be direct
siblings of the selected root, named after their files or directories.
With `virtual-paths.relative-depth`, graph version 4 records the relative
location of each root and preserves input aliases on replay. Review the
relative names as well as the content IDs with `--inspect-graph`. A version
4 graph requires distinct root IDs because each ID has one editor-facing
projection. The graph also contains the virtual prefix, relative workspace
location when needed and pins for source and other inputs.
The same snapshot exclusions apply. Keep the lockfile and workspace
manifests in the captured source. Omit `--publish` for a local graph.
Garbage collection can evict individual objects or manifests.

Cargo checks the captured roots again before publishing the inputs. With
`--expect`, it also requires the entire graph to match the reviewed ID.
Keep review files outside all captured roots. Rechecking detects observed
changes across roots but cannot make a mutable filesystem atomic. Cargo
waits for publication of the inputs before submitting the graph itself.
An interruption during transfer may leave individual inputs on the provider.

Replay verifies the graph and reconstructs the source on demand under the
shared store. It runs the specified Cargo command with `--locked`
and read-only sources. Cargo still resolves dependencies, checks fingerprints
and executes requested programs. Supply any compiler, target and registry
configuration needed on the new machine. Build only graphs you trust, since
they can contain workspace configuration and executable build scripts.

#### Bundling registry and Git sources

For a locked workspace that must replay offline in an empty Cargo home,
add `--bundle`. Select the source files explicitly and review all captured
snapshots, including the vendor tree, before publishing.

```sh
cargo generate-lockfile
bundle() {
    cargo vfs -Zvirtual-paths --export --bundle --locked \
        --include Cargo.toml --include Cargo.lock --include src \
        --sdk headers="$SDKROOT/include" "$@"
}
graph=$(bundle)
cargo vfs -Zvirtual-paths --inspect-graph "$graph"
# Review each source, sibling and vendor ID with --inspect ID.
bundle --expect "$graph" --publish

# In an empty directory on a compatible machine
cargo vfs -Zvirtual-paths --replay "$graph" \
    --sdk headers="$SDKROOT/include" -- run
```

The optional, repeatable `--sdk NAME=PATH` checks a file or directory
on both machines. Supply the same names and contents at replay time.
Cargo hashes these inputs locally, including modes, using the snapshot
rules. It neither uploads them nor sets compiler search paths. Set any
required environment variables or linker options on the receiving host.

The version 3 graph adds the lockfile digest, registry checksums, Git
revisions, vendor snapshot ID and host requirements. Cargo uses the
workspace's source configuration while resolving the locked dependencies.
It rechecks registry archives and selected Git files and applies Cargo's
normal vendoring rules, including Git manifest normalization. The vendor
tree contains the dependencies of the full lockfile. The snapshot size
limits apply to this tree too. Avoid duplicate name/version pairs from
different sources, Git symlinks and submodules, and replacements that do
not provide archives or locked Git checkouts.

Replay uses the verified directory at `/cargo/dependencies/cargo-vendor`
in place of registry and Git sources, even with a warm package cache.
Cargo enforces locked, offline resolution. This still permits fetching
missing snapshot data from the configured provider. Named alternative
registries can require a local registry definition. To avoid transferring
the vendor tree, use `--vendor-from PATH` with an exact local copy, for
example a matching directory produced by `cargo vendor --versioned-dirs`.
Cargo rejects a mismatched tree and reuses verified local projections on
subsequent commands.

The launcher verifies the effective Rust compiler and wrappers, verbose
compiler version, sysroot, rustdoc, host cc and ld, and any configured
`storage.build-cache-host-link-id`. It uses immutable Nix store identities
for trusted sysroots and otherwise requires a closed sysroot tree.
The host and SDK digests enter freshness checks and build-cache requests.
Supply other relevant tools, custom sysroots and system inputs explicitly
with `--sdk`. Cargo cannot infer the full environment, wrapper behavior or
implicit native search paths. Build only trusted graphs.

Publication requires `--expect`. Keep `-Zsource-cache` disabled for bundle
exports, since it has an independent upload path.
Bundle export rejects common private
names, including `.cargo` and `.env`, and selected paths ignored by
`.gitignore` files within the captured checkout. This check does not
cover every ignore source or detect secrets in source text, URL paths
or lockfiles. Check the selection carefully, especially complete siblings.
Use `-Zroot-dir` with explicit selections to narrow those roots. Host
commands, credential files and SDK paths are unnecessary for interpreting
the graph. Workspace manifests and source files retain their original text.

#### Reusing a quiet check

On Linux, a repeated host check can use a local receipt to skip
the compiler namespace, dependency resolution and scheduling.

```sh
cargo vfs -Zvirtual-paths --replay "$graph" --reuse-check -- check --lib --quiet --frozen
cargo vfs -Zvirtual-paths --replay "$graph" --reuse-check -- check -q -p app -F full
cargo vfs -Zvirtual-paths --replay "$graph" --reuse-check -- check -q --workspace --lib --release --message-format=json
```

Use a locked workspace of plain libraries with local path dependencies
as described under `--library-inputs`. Full source snapshots can also
qualify. Omit `--lib` for a library check only when there are no binary targets.

For a full source snapshot, Cargo can also reuse a check of one default
binary in the workspace root package. For a package named `app`, use the
following command.

```sh
cargo vfs -Zvirtual-paths --replay "$graph" --reuse-check -- check -q --frozen --bin app
```

The root must have `src/main.rs`, no library and no other binaries. It must
depend on at least one plain library. List every library as an explicit
workspace member reachable from the root through path-only dependencies.
Use direct paths, package names containing only ASCII letters, digits and
underscores, and no features. Cargo records this command only from an empty
or absent target profile. A hit requires the binary fingerprint and metadata
file, even when empty, and nonempty metadata for every library.

Replay always uses `--locked`. The exact arguments, including package and
feature flags, the graph, physical paths, private mount budget, full environment digest
and tool identities must match. Receipts require nonterminal output,
immutable Nix host tools and no scripts, wrappers or Cargo configuration.
Additional input mounts and portable bundles use normal Cargo.

When Cargo itself runs outside the immutable store, each lookup verifies the
complete running executable. Large images can use up to four workers for
this read. The limit respects `virtual-paths.workers`, configured build jobs
and available parallelism. Cargo reads serially under an inherited jobserver.
This can reduce latency at the cost of extra CPU time.

Start with an empty or absent target profile. Cargo stores up to eight successful
commands per profile under `checks-v1` in local storage, up to 1 MiB total.
Like the rest of Cargo home, this storage must be trusted. Receipts can
contain source paths and excerpts from warnings. Cargo replays bounded
warnings and quiet JSON compiler messages, marks verified JSON artifacts
fresh, and preserves their original paths. Unexpected messages or oversized
output prevent recording.

A hit verifies the leased source and checks membership, timestamps, modes
and contents within the selected packages' build units, including transitive
dependencies. Other profiles and additional units need no validation on a
hit. Cargo checks incremental file identities when accounting for hard
links to rustc metadata. A changed command or graph still runs Cargo.
Before issuing a new receipt, Cargo checks the profile before and after
compilation under the build lock, then compares the result with the
supervisor’s observation. This includes incremental state and is limited
to 8,192 entries and 128 MiB. Receipt-enabled checks on the same profile
serialize these updates. A failed check can update the profile digest but
never adds a receipt. An interrupted build or a profile change made outside
receipt replay can break this history. Existing receipts with verified
products can still hit. To record new ones, use a clean profile or a new
target directory. Missing or invalid evidence falls back to Cargo. This
does not repair arbitrary output corruption. Programs, tests and
benchmarks always execute normally.

### Running programs and finding source

**Embedded paths keep their virtual spelling.** A program that opens
`concat!(env!("CARGO_MANIFEST_DIR"), "/data")` may fail or open a different
file on the host. Use the same layout at runtime, embed the contents with
`include_bytes!`, or provide a runtime data directory. Cargo leaves arbitrary
arguments, environment values, generated text and literals intact.

The default `[virtual-paths]` setting `runtime = "layout"` keeps compilation
and execution together in the namespace. If a program needs physical paths
when launched directly from an editor or shell, select `runtime = "host"`
before building it. You can override a workspace opt-in for one build.

```sh
cargo build -Zvirtual-paths --config 'virtual-paths.runtime="host"'
./target/debug/app
```

Host mode uses ordinary Cargo paths for compilation, build scripts and
launch, including `run`, `test` and `bench`. It forgoes virtual-path sharing
and requires the physical checkout to remain available for source file reads.
It cannot translate a previously built executable or make one relocatable.
Host mode requires a top-level invocation outside a layout. It rejects
graph replay and other layout options such as snapshots, input mappings
or restrictions. Settings such as `root`, `workers` and `seed-budget` have
no effect on host builds. For a session or graph replay, pass
`--config 'virtual-paths.runtime="layout"'` to `cargo vfs`. The layout
choice carries over to nested session commands and replayed Cargo.

To check a suspected path dependency, inspect the executable in the layout
in which it was built.

```sh
cargo vfs -Zvirtual-paths --map runtime --artifact /cargo/build/debug/app
```

The JSON report lists virtual mount prefixes seen as plain byte strings
in loadable ELF segments. Cargo never executes or modifies the artifact.
Debug-only sections and matches at the end of known longer physical mount
paths are excluded. An unused literal can match, and paths
assembled at runtime, encoded strings and shared libraries can escape the
scan. Test real file access in the intended launch environment.

The following commands use the default layout.

```sh
cargo build -Zvirtual-paths
cargo vfs -Zvirtual-paths >target/view.json
cargo vfs -Zvirtual-paths --require-layout target/view.json -- /cargo/build/debug/app
cargo vfs -Zvirtual-paths --map gdb >target/sources.gdb
cargo vfs -Zvirtual-paths --map lldb >target/sources.lldb
cargo vfs -Zvirtual-paths --map llvm-cov
cargo vfs -Zvirtual-paths --map json
cargo vfs -Zvirtual-paths --session -- sh -c '"$CARGO" check && "$CARGO" test'
cargo vfs -Zvirtual-paths --config virtual-paths.snapshot=true --writable -- sh
```

The JSON map lists pairs of logical and host prefixes. A session sets `CARGO`
and enables virtual paths for compatible nested Cargo commands. A frozen
session keeps the same source generation until the program exits. Start a
new session to see host edits. Nested commands without layout overrides
inherit the selected mounts, including command-line snapshot settings.
Inside `--session`, Cargo rejects incompatible settings or output directories
for the same frozen workspace. Independent fixture workspaces under an
excluded target or build directory can use their own targets, including
inside a session. Each command still runs Cargo's checks and requested actions.
Session commands have a separate counter in `cargo report cache` so setup
and capture time are counted only at entry.

Start a long-lived editor or shell directly in a session to amortize startup.
For example, `cargo vfs -Zvirtual-paths --session -- rust-analyzer` lets the
editor launch fresh Cargo checks in the same view. The language client can
keep its physical project root. Nested commands check the output directories
and compiler sysroot. A changed external snapshot or new dependency root
requires restarting a live session. A frozen session deliberately keeps its
captured inputs. Independent nested workspaces can still use their own
targets. For a live session started in the source tree, Cargo can launch the
requested program directly through Bubblewrap. Snapshots, restrictions or
a saved layout go through Cargo inside the namespace first.

With `private-budget`, Cargo can prepare the Rust library input list once
for an explicit session. The evidence lives beside the private source on
the same read-only tmpfs. Each child checks the mounted generation, the
Cargo executable and overlaid submounts. Cargo falls back to ordinary input
checks if evidence is unavailable. This covers up to 64 workspace libraries
and 1,024 input files. It does not make a host projection immutable.

If you use a native compiler cache, start its server **inside** the session.
A server started on the host or in another session can resolve the same
logical path to a different file. Keep the socket private to the session
and put the disk cache in a trusted directory outside the source tree.
For example, with an absolute `SCCACHE_DIR` and a project that uses
the `cc` crate, the following runs a build with sccache 0.19.0.

```sh
cargo vfs -Zvirtual-paths --session -- sh -ec '
    export SCCACHE_SERVER_UDS="$TMPDIR/sccache.sock"
    export SCCACHE_DIRECT=false
    export CC="sccache gcc" CXX="sccache g++"
    sccache --start-server
    trap "sccache --stop-server" EXIT
    "$CARGO" build --frozen
'
```

Keep preprocessing enabled for each compilation. In a test with two
include directories, sccache direct mode reused the old object after a
header appeared earlier in the search order. The build script still needs
to rerun when a lookup might change. Include both directories in its
`rerun-if-changed` declarations. Check the result against a clean build
when changing compiler, SDK or cache settings.

For tools that modify the source, `--writable` gives just the requested
program and its children a disposable overlay on a frozen source. This
requires Linux overlay support and Bubblewrap with `--tmp-overlay`. It
cannot be combined with `--session` or `--replay`. Changes to the overlaid
tree disappear on exit. Writes to other writable mounts and host aliases
can persist.

`vfs -- PROGRAM` runs an existing binary, test, profiler or other tool in
the current view. The optional saved JSON checks the mounts, restricted
mode and immutable input IDs. It cannot pin live files or verify executable
contents. Save the plan outside the captured source. Inspect debugger scripts
before loading them with GDB's `source` or LLDB's `command source`. For
`llvm-cov` use each output line as one argument. With debug information,
the artifact's `.trim-paths.json` also lists compiler remaps and local paths.

For a frozen source, save a versioned JSON map tied to an ELF executable.
Use an absolute logical executable path and keep the sidecar outside the
input tree. To reuse a source graph after removing its checkout, run
the following in the same output directory with an absolute sidecar path.

```sh
cargo vfs -Zvirtual-paths --replay "$graph" -- build
cargo vfs -Zvirtual-paths --replay "$graph" -- vfs --map json --artifact /cargo/build/debug/app >app.map
cargo vfs -Zvirtual-paths --replay "$graph" -- vfs --require-map "$PWD/app.map" -- /cargo/build/debug/app
```

Cargo checks the executable digest, logical path, input IDs and restricted
policy before executing the checked file descriptor. Saved host paths are
debugger hints only. You must retain the binary, runtime libraries and
any data outside the frozen inputs. The sidecar neither authenticates the
producer nor proves which inputs were used to build the binary.
Version 2 sidecars also check the relative root and alias layout when
`virtual-paths.relative-depth` is active. On Linux, a non-UTF-8 executable
name uses a version 2 `executable` object with a `unix_bytes` field holding
the hexadecimal path bytes. Pass the same byte spelling when launching it.
Ordinary UTF-8 artifact maps without relative roots still use version 1.

Cargo translates artifact and build script JSON, diagnostic span filenames,
exported `.d` files and documentation links back to the host. Human-readable
progress, rendered diagnostics and custom messages can show virtual names.
Span translation follows nested macro expansions and leaves quoted source
and suggested replacements unchanged. Cargo preserves the original message
if nested JSON processing would exceed its scan budget.

### Cache behavior

Physical and virtual modes have separate build identities. Stable paths
allow additional libraries and build script outputs to be reused across
worktrees with `-Zbuild-cache`. Input validation and other admission rules
still apply. Namespace setup costs time even for a fresh build. With history
and build analysis enabled, `cargo report cache` includes layout counts,
host preparation time before Bubblewrap, capture and projection times,
reused views, file counts and logical bytes. The JSON report also shows
layout modes, streamed and kernel-assisted copies, repairs, staging choices,
provider requests, batches, time and bytes during input preparation.
The `affected` field groups misses and bypasses by reason, package and
compilation mode. Redaction applies to package names. The miss report
includes the same breakdown. For a source mismatch with a locally available
comparison manifest, history may record one differing package-relative
compiler input per job. The JSON field `changed_sources` groups these by
package and filename. `--redact` replaces both with labels. A missing
manifest, a removed file, or a changed file outside the recorded inputs can
leave just the category. This comparison cannot establish the only cause.

Entry time includes mount planning, Bubblewrap and the second Cargo
startup through layout adoption. Cleanup measures the supervisor dropping
leases and staging directories after the process exits. The supervisor
records this in an eight-byte `.vfs` file under the same cache log limits.
Only completed measurements contribute to `cleanup_runs`. An incomplete
or missing timing file leaves the other measurements available.

A kernel-assisted copy need not share physical blocks. Standalone snapshot
transfers and the initial graph lookup are outside this per-build history.

Before sharing Linux compiler artifacts and generated files, Cargo also
looks for physical aliases in UTF-16, JSON and file URL spellings and
checks zlib-compressed ELF sections in ordinary objects and archives.
The inspector bounds the table and decompression work. Malformed or
unsupported compressed ELF inputs can prevent sharing. This check cannot
detect arbitrary encodings or reconstruct paths assembled at runtime.

For a conservative subset of host library and binary checks, Cargo keys
freshness on the source files. In frozen workspaces Cargo follows the
source rules of `--library-inputs` starting at each target's crate root.
It checks both `name.rs` and `name/mod.rs` and includes the package manifest.
This shortcut covers up to 64 workspace units, 1,024 files across the
reachable graph and 1 MiB per target. Each unit tracks its own source files
and dependency edges. A private tmpfs view can share file observations
within the same Cargo process. Unloaded source files do not invalidate
these checks. Procedural macros, build scripts, links on a probed path,
wrappers and other uncertain inputs retain broad invalidation.

```console
$ cargo check --lib -Zvirtual-paths -Zbuild-cache --config virtual-paths.seed-budget=268435456
```

A positive byte budget opts into local incremental seeds for leaf workspace
library checks with incremental compilation. On x86-64 Linux GNU it also
covers ordinary unoptimized workspace library and binary builds and unit
tests with incremental compilation and `trim-paths = "all"`. These builds
use a separate identity from both checks and builds without seeds. A
library can have downstream consumers in the same build. Binaries and unit
tests require a trusted native link identity, such as
`storage.build-cache-host-link-id`. Compiler wrappers, verification,
extra rustflags or rustc arguments and unverified or nonempty build script
output directories prevent codegen seeding.

When a build script has generated files, Cargo can still remember a
successful product restore. This marker keeps the following edit local
without importing incremental files. The original product remains eligible
for a later cache hit.

Cargo can save an expensive
cold session, then copy or reflink its verified files into a private
incremental directory on the first edit following a cache hit. Rustc decides
whether it can reuse them. The store in `$CARGO_HOME/.virtual-check-seeds-v1`
is bounded and never uploaded. Busy or invalid entries are skipped.
When a new session would displace another, Cargo may try compressing it
into the remaining space. This can cost extra CPU on capture and restore.
The store charges the compressed size. Each session must also fit the
configured byte limit on its own when expanded.
Incremental metadata can differ from a clean build. All results made with
existing incremental state stay local, including later edits in the original
producer checkout. A codegen rebuild after a restore also stays local if
the seed is missing, busy, invalid or incompatible. Downstream checks use an
independent identity, which can cost
another compilation. With a budget of at least 32 KiB the store reserves
16 KiB for recent usage. Check leaves can return to their ordinary identity
while codegen units retain their private identity even when their sessions
are no longer worth saving. Cargo can skip future seeds after four unused
captures or two unprofitable first edits. It compares capture, restore,
first-edit and subsequent library rebuild time with a cold compilation.
The report includes these measurements when available. Use the cold time as a
reference when estimating savings. Leave this experiment
disabled for ordinary builds.

## build-cache

With `-Zbuild-cache`, Cargo can skip a rustc invocation by restoring a matching
library from `$CARGO_HOME/storage`. Each workspace keeps its own target and
build directories. This option works independently of
[shared object storage](#shared-object-storage).

```console
$ cargo +nightly build -Zbuild-cache
```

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

The experiment covers `build` and `check` for library
dependencies. It also covers metadata-only checks of binaries, examples,
unit and integration tests, and benchmarks. For example, with a workspace
that sets `trim-paths = "all"` in `[profile.dev]`,
run the following command from two checkouts sharing a Cargo home.

```console
$ cargo +nightly check -Zbuild-cache --workspace --all-targets --message-format=json
```

Cargo distinguishes test harness checks from ordinary checks. The
metadata from either check cannot replace linking an executable.
`cargo test --no-run` and test runners still build their own harnesses.
A `build.rustc-wrapper` prevents reuse of every compilation. A
`build.rustc-workspace-wrapper`, which Clippy uses, only affects workspace
members. Their dependencies are ordinary compilations, so `cargo clippy` and
`cargo check` share them. An editor that runs Cargo with a compiler wrapper
can have different eligibility from a shell invocation.

Library dependencies may be registry libraries with a package checksum, or
Git libraries resolved to a full commit and workspace libraries with
`trim-paths = "all"`. A workspace library can be a primary target, including
at the workspace root. Target and build directories can be outside the
package or direct children of its root. Cargo omits these output directories
from the package snapshot. Reading untracked source inputs there prevents
publication.

On Unix, a physical workspace build can also use a symlink such as
`target -> real` in the package root. Its target must be the bare name of
an ordinary sibling directory. Absolute paths, `./real`, `real/` and chains
of links do not qualify. Cargo records the link text and omits the contents
of the output directory under both names. Reading source files through
either name prevents publication.

A Unix workspace package may include a relative symlink to a regular file
in the same workspace, such as a shared license. Cargo
checks both the link text and file contents. The path must stay inside the
workspace and cannot go through other links or build outputs.

A path dependency outside the workspace is shared as well. Cargo identifies it
by its name, version and contents, so it can be at another location in each
workspace, including behind a symbolic link. Two repositories can share the
result if they compile the package in the same way. Cargo also omits
directories at the root of such a package that contain a `CACHEDIR.TAG` file.

Incremental library compilations can share finished artifacts. Cargo
keeps incremental and non-incremental results separate. It does not
restore, erase, or upload rustc's incremental working directory. The first
edit after restoring a library into a new worktree may therefore require
a full local compilation. Later edits can use the local incremental state.
For a root library with debug information Cargo recreates the
`.trim-paths.json` companion file from the current checkout's paths. Explicit
reads of `CARGO_MANIFEST_DIR` normally remain sensitive to relocation.
[Virtual paths](#virtual-paths) keep this value stable for mapped packages.
With `trim-paths = "all"`, Cargo can also reuse a compiler result containing
the physical source path of its registry package in local storage. Both
the original and resolved package paths must match. Moving the registry
or pointing a symlink at another directory requires recompilation.
Cargo withholds that package's result from the configured storage provider.
This check covers paths to the package itself. A consumer can still embed
a dependency's path through an inlined constant and publish its own result.
Use a trusted provider or disable sharing if those paths are sensitive.
With `trim-paths = "object"`, Cargo can reuse workspace
libraries across output directories at the same source location, including
with an explicit target triple. Metadata can retain absolute paths, so
moving the workspace still requires compilation in this profile.
This also applies to builds with debug information. Rustc writes metadata
and rlibs without invoking the linker. Cargo can share these results across
different linker configurations, including when compiling for another
target. When the compiler can load a procedural macro, even through a
re-export, Cargo also compares the exact `-C linker=` argument. Macro code
can read that argument even if the linker never runs.

Cargo accepts `--cfg` rustflags such as `--cfg foo`, `--cfg=foo`, and
`--cfg key="value"`. Cargo also accepts the following codegen settings
with either `-C name=value` or `-Cname=value` spelling.

- `target-feature` takes a comma-separated list of signed feature names,
  such as `-crt-static` or `+sse4.1,-avx`. Each name starts with an ASCII
  letter or digit and can also contain `-`, `_`, or `.`. Cargo excludes `native`.
- `opt-level` takes `0`, `1`, `2`, `3`, `s`, or `z`.
- `codegen-units` takes a positive decimal integer that fits in a `u32`.
- `panic` takes `abort` or `unwind`.
- `debug-assertions`, `overflow-checks`, and `force-frame-pointers` take
  `yes`, `no`, `on`, `off`, `true`, `false`, `y`, or `n`.

For library compilations that emit only an rlib or
metadata, Cargo also accepts one linker selection such as
`-C link-arg=-fuse-ld=mold` or `-Clink-arg=-fuse-ld=lld`. The supported
names are `mold`, `lld`, and `bfd`. These compilations do not invoke the
native linker. Cargo compares the exact spelling and order of the flags,
including flags supplied by a profile. Other rustflags prevent reuse,
including `-Ctarget-cpu=native` and any other `target-cpu` setting.

Cargo checks the files visible to each compilation. On Unix, eligible
libraries and metadata checks use exact direct and transitive Rust metadata
and finished procedural macro binaries. On a miss Cargo projects indirect
search paths into temporary directories containing only these inputs, in
the same order. It keeps full dependency archives for links. It checks the
consumer's own script directives and generated files. An upstream library's
private generated files do not affect a metadata-only consumer.

A dependency can have the crate types `cdylib` and `staticlib` in addition to
`lib` or `rlib`. Its dependents only read the Rust library, so they are shared
if its contents are the same. The package itself is always compiled in the
worktree. A dependency with the crate type `dylib` prevents
reuse of its dependents, because rustc can select the shared library. A check
emits metadata alone for every crate type, so none of these limits apply to it.

A library or metadata check can depend on a package whose build script adds a
native library directory with `cargo::rustc-link-search=native=PATH`. rustc
does not read this directory to emit metadata. To compile an rlib, it can copy
a native library from there, so Cargo also compares the contents of the
directory and requires it to be inside the build directory or a
[permanent folder](#reusing-build-scripts). Search paths of
any other kind, including those without a `KIND=` prefix, can contain Rust
libraries and prevent reuse. The same applies to the library of the package that
adds the directory.

Package managers such as Nix and Guix give each version of a package its own
directory and never change it. Cargo relies on this for `/nix/store`. To name
other directories that contain such entries, set `storage.immutable-roots` in
Cargo home configuration, on the command line or in
`CARGO_STORAGE_IMMUTABLE_ROOTS`, separated by spaces. A project cannot name a
directory.

```toml
[storage]
immutable-roots = ["/nix/store", "/gnu/store"]
```

The value replaces the default. An empty list disables this feature.

The setting declares that nothing inside an existing entry of these directories
changes. Cargo then identifies inputs in an entry by their location:

- A native library directory outside the build directory does not prevent reuse
  of an rlib, if all files that it links to are in an entry as well.
- A procedural macro can read files in an entry, list its directories and look
  for missing files.

Cargo follows links and compares the entry that they lead to. It ignores an
entry with write permission, which can still be incomplete. The declaration
does not apply to the listed directories themselves, where entries can be added
and removed. A program that a macro starts, or native code that it loads, still
prevents reuse, because it can use environment variables that Cargo does not
compare.

On Linux, the build cache can also reuse the compiler version and default
host information across build directories. Cargo requires an unwrapped
`rustc` on `PATH` in a read-only entry. It recognizes direct little-endian
ELF64 installations that search their own immutable library directory first
for both the compiler driver and LLVM. Use only installations whose answers
to these queries are independent of the working directory, the shell
session and temporary and output directories.

Cargo compares the exact values set by `[env]` on each query, including
the expanded paths of relative settings. Overrides of `PATH`, `MAKEFLAGS`,
`MFLAGS` or `CARGO_MAKEFLAGS` disable sharing. The same restrictions on
compiler selection, library loading and flags apply to configured and
inherited settings.

Cargo shares these queries only when every `PATH` entry through the
compiler's directory is absolute. Earlier entries must contain nothing
named `rustc`. If Cargo cannot tell whether a candidate is absent, it
runs the ordinary command so that lookup errors reach the user.

An explicit compiler, a local `./rustc`, rustup toolchain selection,
`RUST_TARGET_PATH`, nonempty `LD_*` variables, rustflags from the environment
or an inherited jobserver disable this optimization. A virtual layout can
also reuse the launcher's sysroot query and the host information for the
same immutable compiler. Cargo requires the original sysroot mounted at
the same logical path for host information inside the layout. Restricted
layouts, portable bundles and nested commands that skip layout adoption
do not share probes across build directories. A validated session can
still use `.rustc_info.json` in its writable build mount.

Cargo can share host queries with the simple `--cfg` and `-C` options
listed above in `build.rustflags` or matching target tables. It compares
the exact arguments in order on each pass, including after matching
`cfg` expressions. Other `build.rustflags` disable sharing, including
linker selections and `-Ctarget-cpu=native`. Cargo skips individual
queries with unsupported target flags or an explicit `--target`.
Cargo keeps up to 256 private, disposable records under
`$CARGO_HOME/.rustc-probes-v1`. Set `CARGO_CACHE_RUSTC_INFO=0` to disable
both this optimization and the usual per-build-directory compiler information
cache.

A consumer can restore or compile as soon as its metadata is ready. If it
finishes before a producer, its candidate remains private until the producers
succeed and Cargo verifies the inputs again. A failed producer or a retry
discards the affected pending candidates. Cache history records the final
publication outcome with the original job timings. Generated reads in
compiler dep-info must belong to a verified script output tree. Files in a
[permanent folder](#reusing-build-scripts) are the same for every worktree. A
read from the build directory itself binds the result to this directory.

Cargo checks the compiler, command, package contents and environment variables
reported by rustc. It preserves parent-relative includes in local dep-info and
checks the cancelled directories on publication and restore. Cargo
stores the messages of the compiler and shows them again when it reuses a
result. Paths in the package, workspace and build directory refer to the
receiving worktree. A message that names another changeable location prevents
publication. The terminal width does not select a different result, so a
message can be wrapped for the terminal that first showed it.

A package can include files from other directories, such as a README in the
workspace root. Cargo records the contents of each file that rustc reports and
reuses the result only where they are the same. A relative path refers to the
file in the receiving worktree. An absolute path refers to the same file for
every worktree. A procedural macro can also compute an absolute path from the
location of the package. If a package uses macros and the path has an ancestor
in common with the package, the workspace or the build directory, other than
the root directory, Cargo reuses the result only in the same location. Files in
an output directory prevent reuse, except those generated by the build script
of the package.

Local cache history can identify the first differing compiler request
component, such as a dependency, command argument, source or generated path.
An incremental test with retained debug files can report a source mismatch
before Cargo compares the other components.
Cargo keeps up to 4096 diagnostic records of prefix digests locally. Missing
records produce a generic request mismatch. Diagnostic records never
authorize a restore or supply paths or environment values to the report.

By default, Cargo links every program and procedural macro in the worktree.
On `x86_64-unknown-linux-gnu`, users with a reproducible native toolchain
can opt into reusing applications, examples, tests, benchmarks, build script
executables and procedural macros compiled for the host with
`trim-paths = "all"`. [Virtual paths](#virtual-paths) also satisfy the path
requirement for mapped sources. Embedded debug information is supported.
Cargo can also reuse executables built with `split-debuginfo = "unpacked"`
and `trim-paths = "all"` when debug information is enabled and retained.
Dependencies must not use split debug information. Cargo normally restores
the executable and its debug files together into an empty output directory.
Incremental builds can retain `.dwo` files from earlier compilations. When
using physical paths without a private seed plan, Cargo can restore a test
executable beside those files if every required debug file already matches
the cached name, permissions and contents. Cargo preserves earlier debug
files and does not publish compilations from an occupied directory.
Incremental builds of these executables use only the local cache because
rustc randomizes part of the debug filenames. Concurrent builds can compile
independently, but only one can publish a given request at a time. Libraries with
loose `.dwo` files compile locally. Other split debug layouts and runtime
library paths prevent reuse of linked programs. Set
`storage.build-cache-host-link-id` in Cargo home configuration, via
`CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID` or on the command line. A project
cannot set this value.

The nonempty string identifies **all native link inputs**. Use a digest of
an immutable environment that covers the linker, system libraries, native
objects and linker configuration, including inputs referenced by Rust
dependencies. Change it whenever any input changes. Omit this setting when
inputs can change independently. Reusing an identifier for different
native inputs can cause a stale executable to be restored.

Alternatively, on a trusted immutable native toolchain, set
`storage.build-cache-observe-links = true` in Cargo home, on the command
line or with `CARGO_STORAGE_BUILD_CACHE_OBSERVE_LINKS=true`. The packaged
`cargo-casita` launcher enables this option by default. Set it to `false`
to opt out. An explicit host link ID takes precedence. A cache report records
`unverified-linker` when the observed configuration cannot be verified,
for example because a required linker is outside the immutable roots.

This mode assumes cooperative, deterministic native tools installed in
`storage.immutable-roots` (by default, `/nix/store`). Cargo observes the
default driver and its children, records immutable locations and missing
configuration files, and checks them again before reuse. The search path
and relevant inherited environment must match. For open environments
without procedural macro dependencies, Cargo assumes the native tools
treat target and build directory overrides that exactly name a virtual
mount's host location as output locations. The corresponding logical
mounts must match. Rust `env!` reads still require the original value.
Mutable tools, unsupported
reads, active sockets and unavailable observations prevent publication.
The tools and their inputs must stay stable throughout a build. As with
macro observation, this is not a security boundary.

When the compiler links an external dependency without running procedural
macros in an open environment, Cargo treats an `[env]` value marked
`relative = true` that names the workspace root as a location. An immutable
linker may use this as a directory. A linker that derives other data from
the spelling of the path is unsupported. If the linker reads an input
through the workspace, even a link to an immutable file, reuse requires
the same workspace location. Cargo still compares compiler
`env!` reads exactly and rejects outputs containing the workspace path.
Literal values, inherited overrides and settings naming subdirectories
retain their ordinary comparisons.

The compilation can depend on completed Rust libraries, including transitive
dependencies with build scripts. A `links` namespace used only for metadata
is supported. A build script can add native libraries with
`cargo::rustc-link-lib` and `cargo::rustc-link-search=native=PATH`. Cargo
compares the contents of each such directory, which must be inside the build
directory or an entry of `storage.immutable-roots`. Link arguments, search
paths of any other kind and unverified overrides prevent reuse. An incremental
compilation can reuse a finished program or macro library under the same link
contract. Its incremental session stays local.
A program that contains the location of the worktree is not shared. A test can
contain it through `env!("CARGO_MANIFEST_DIR")` or
`env!("CARGO_BIN_EXE_<name>")`. Read these variables with `std::env::var`
instead, because Cargo also sets them when it runs a test.
Only share linked outputs between hosts with the same system libraries and
default linker installation.
An explicit selection of `cc` or its absolute path is supported when
it matches the default driver. A `-C link-arg=-fuse-ld=` selection of
`mold`, `lld` or `bfd` also requires an executable `ld.mold`, `ld.lld` or
`ld.bfd` on `PATH`. Cargo checks that executable in addition to the driver
and bundled tools. Repeated identical selections are supported. Conflicting
selections, relative `PATH` entries and custom library search paths prevent
reuse. Include any wrappers and tools located through the driver's internal
search paths in the native link identity.
With a host link ID, Cargo checks the driver and linker binaries but does not track every
native library or linker configuration file.

With a host link ID, `PATH` can differ between shells. Cargo observes
which programs the compiler and the linker look for, and reuses the result
wherever a search for each of these names leads to the same location or still
finds nothing. If a program lists a directory of `PATH`, or if Cargo cannot
observe the link, the whole `PATH` has to be the same. Cargo cannot notice a
linker wrapper that uses the text of `PATH` in another way.

On nightly Rust 1.102 or later for `x86_64-unknown-linux-gnu`, the experimental
`storage.build-cache-seed-bytes` setting opts into private incremental sessions
for fully trimmed workspace libraries, programs and unit tests. Set a positive
byte limit in Cargo home, on the command line or with
`CARGO_STORAGE_BUILD_CACHE_SEED_BYTES`. Omit the setting or set it to zero to
disable this experiment. A project cannot enable it for its users.

Enabling it gives eligible units a separate cache identity and incremental
directory. A package with a build script can use a session when Cargo
verifies the script directives and every script output directory is empty. Generated
sources retain the ordinary compiler remaps. It excludes units with extra rustc
arguments or rustflags, commands with compiler wrappers, and builds with
cache verification enabled. It recognizes the unoptimized rustc session
layout. Unrecognized files, such as additional LTO products, prevent capture.

Cargo stores these sessions under `$CARGO_HOME/.physical-seeds-v1` without
sending them to storage providers. A hit records the identity of the restored
entry. The first subsequent edit can copy a matching session into the
worktree's private incremental directory. Cargo checks its contents before
installation, and rustc decides what to reuse. The first rebuild after a
restore stays local even when no session is available. Outputs made with
existing incremental state stay local. Cargo retains at most 128 sessions within
the byte limit. Collection respects active readers. When space runs low,
Cargo may compress a new session before evicting another. The store counts
the compressed size, and each expanded session must fit the configured limit.
Cargo verifies the expanded files before installing them.

This experiment requires bubblewrap, user namespaces, and stable remaps of
the workspace and compiler output paths. Symlinks in the workspace root,
build directory or Cargo home paths disable it. Keep Cargo home outside
the workspace. The build directory and Cargo home paths must be UTF-8
and free of spaces, control characters, colons, equals signs, double
quotes and backslashes. Cargo keeps the real workspace and
current directory. Bubblewrap sets `PWD` to the compiler working directory,
including when Cargo starts in a subdirectory. Each compiler sees its own build tree at a private
mount point. **Leave this disabled for projects that compile source files
from the build directory.** Such files can appear under a different spelling
in diagnostics, debug information and `file!()` results. For example, a file
included by absolute path from the workspace's `target` directory can appear
as `./target/generated.rs` instead of `/cargo/build-dir/generated.rs`.

A procedural macro runs inside the compiler and can use inputs that dep-info
does not list. On `x86_64-unknown-linux-gnu` Cargo observes each compilation
that can expand macros. It shares the result only if every file used after
loading the first macro belongs to the package, its dependencies, generated
files, the toolchain, an entry of `storage.immutable-roots` or the files that
rustc reports. If a macro uses another file, looks for a missing one, starts a
program or opens a socket, the result stays in the worktree.
The compiler itself reads the source of some `macro_rules!` macros, so Cargo
accepts files of path dependencies in the workspace and files that their
build scripts generate. It records their contents and reuses the result only
where they are the same.
Results also stay local if Cargo cannot observe the compiler, for example
below a tool that already observes system calls. Cargo compiles macro
consumers normally on other hosts.

For observed reads of package sources and files reported by rustc, Cargo
also checks the path used by the macro. A file and a link to that file
can have identical contents but different link targets, types or permission
bits. Cargo checks these properties, the size and link count of regular
files, and whether a directory exists. This includes files opened before
querying their attributes through a file descriptor. In package sources
and generated trees such as `OUT_DIR`, listing a directory or opening a
file for writing (including read-write access) prevents sharing. Exceeding
the observation budget also prevents sharing.
These checks do not cover arbitrary file attributes such as timestamps,
owners, inode numbers, ACLs or the order of directory entries. Disable
sharing for packages whose macros depend on those attributes.

The request contains the bytes of each macro library. It also contains the
value of every environment variable with a name that occurs in one of these
libraries. Every library contains the name `PATH`, so Cargo compares this
variable only if a library contains the general function to read variables or
has no symbols. Variables that describe the terminal or the shell, `TMPDIR`
and the settings of the standard library such as `RUST_BACKTRACE` are not
compared. Pass `-v` to learn why a package is not shared. With history
enabled, `cargo report cache` lists these packages, their macros and the
first input that was not covered.

Observation prevents mistakes. It does not contain a malicious macro. Cargo
cannot detect a macro that reads a variable with a name it computes, lists
the whole environment, or depends on the clock, a random number or the
location of the package. Macros that depend on the full compiler argument
list can also produce stale results. For example, Cargo allows worktree
paths and diagnostic width to differ across builds.
[Select the variables](#selecting-the-environment-of-a-build) that macros see to
rule out the first two. [Compare the expansions](#verifying-macro-expansions)
to find the others, and disable
[sharing](#keeping-the-results-of-a-package-local) for such a macro.

The registry source path normally affects the result. To make results portable
across registry directories, consider setting
[`trim-paths`](profiles.md#trim-paths) to `"all"` in the selected profile.
Cargo preserves the requested path and debugging settings.

Only use a cache whose writers you trust to supply executable code. Cargo
checks stored files for corruption. Anyone able to replace both the files and
their recorded hashes can supply a different build. Compiled artifacts can
also contain paths or values read from the environment.

`cargo clean` removes local build outputs and leaves the shared cache available.
To force a local rebuild, clean the workspace and build with the cache disabled.
If you enabled it in Cargo configuration, set `unstable.build-cache = false`.

### Sharing selected check results

With `-Zbuild-cache`, use these settings to limit cache work for
`cargo check` and commands using the same check mode, such as Clippy
and `cargo fix`. They do not limit which targets Cargo checks.

```toml
[build-cache]
check-scope = "dependencies"
check-min-ms = 300
check-script-runs = true
```

The default scope `"all"` includes every eligible compilation. The
`"metadata"` scope limits compiler sharing to checks, excluding host
compilations such as build scripts and procedural macros.
`"dependencies"` also excludes packages selected on the command line.
Eligible script runs stay shared by default under all three scopes, so
a consumer of generated files can reuse the same `OUT_DIR`.
Setting `check-script-runs = false` avoids capturing script runs. The
scripts still run when needed. Consumers that use the generated paths
may have to compile again in another worktree.

The minimum duration defaults to zero. With a positive threshold Cargo
still looks up existing metadata and validates hits. On a miss, it skips
publishing new metadata if the compiler took less than the requested
number of milliseconds. The duration is unknown before compilation.
Consequently a positive threshold disables lease coordination for *all*
metadata checks. Concurrent worktrees can duplicate even expensive checks.
Cache reports distinguish the `check-scope` and `check-script-runs`
bypasses from a `below-threshold` publication decision.
Regular builds keep their usual cache policy.

### Publishing incremental edits

With a writable provider, Cargo can keep edits to a development executable
or test in the current build directory. Linked programs require automatic
link observation. For `cargo check`, this applies only to binary targets
outside test mode with `check-min-ms` set to zero (the default).
In all cases the target must be an unoptimized incremental workspace
root without consumers.

With the built-in cache alone, Cargo normally records edited outputs.
Set `build-cache.publish-edits = false` from the initial build to keep
edits to eligible executables and tests private. This requires automatic
link observation and does not apply to `cargo check` or an unavailable
provider. Switching between local storage and a provider resets the
baseline for deciding whether to keep an edit private.

Cargo still looks up each result. After installing, recording or submitting
an eligible result, Cargo tracks its request beside the local fingerprint.
If changed sources or dependencies cause a miss, Cargo may skip cache
observation and publication. The cache report calls this `private-edit`.
Cargo still compiles or checks the target normally. It can reuse the
result while fresh, but returning to that edit later or building it in
another checkout may require recompilation. Cleaning the target also
removes the target's local hint.

With a writable provider, the default is to retry publication.
If another build needs the same edited inputs within five
minutes, Cargo tries to share the result of that new compilation.
The first private result is never uploaded. Cargo tracks recent requests
using at most 4,096 digests in the local Cargo home. These digests can
remain on disk until overwritten. Concurrent requests, collisions and
separate Cargo homes can result in repeated private builds.
A failed attempt to share an edit keeps it local without extending
the five-minute window. Undoing a compilation error can require a new
build of the same edit. The same policy applies to that build.
Set `build-cache.publish-edits = false` to disable this retry.
This policy controls caching costs. To exclude a package from sharing,
use its `share = false` setting instead.

To share future edits, set `build-cache.publish-edits = true` in
`config.toml` or use `--config build-cache.publish-edits=true`. The
environment variable form can itself change compiler and linker inputs
and prevent reuse by checkouts without that variable. Neither this
option nor an explicit publication wait rebuilds a fresh target. To
share a previously private edit, use `cargo clean -p <package>` to
remove the package's build outputs, then repeat the build or check with
publication enabled. For checks, `check-scope` must include the target and
`check-min-ms` still applies.
Use the same target, profile and target directory for both commands,
including any `--target`, `--profile` or `--target-dir` options.
Cold builds, cache verification, explicit publication waits, private
seed plans and repairs of damaged entries retain the usual admission rules.

### Concurrent builds

Two builds with a shared Cargo home and separate build directories can
coordinate a cache miss. An eligible compilation or trusted script can
wait up to ten seconds while another build produces a result. Cargo
rechecks the result before use. Builds can still do duplicate work if
inputs differ, the wait expires or coordination is unavailable. A common
provider alone does not coordinate builds with separate Cargo homes.

Builds with the same inputs can produce different files, for example if a
procedural macro iterates over a hash table. If two such results meet, Cargo
shares neither of them and records both in the index, so that a repeated
upload cannot restore one. Another result for the same inputs can be shared
later. Compiler messages, and build script output that Cargo does not act on,
can differ without a conflict.

For per-worker counters, pass `-Zbuild-cache-report` or set
`CARGO_LOG=cargo::storage_summary=debug`.
Read the JSON object following `storage-summary-v1 ` on stderr. Ignore
unknown fields. The record contains no paths, package names or cache keys.
`writable` indicates whether Cargo opened an outbox. `pending` counts
outstanding intents and `unqueued` counts failed attempts to enqueue.
`totals` contains worker counts, including `index_reads`, `index_writes`,
`blob_reads`, `blob_writes`, `bytes_read`, `bytes_written`, `misses`,
`conflicts` and `uploads`. If no worker result arrived, `totals` is null.
A build without a storage worker has no such record. A successful prefetch
does not guarantee that Cargo reused a compilation.

Use `-v` to see which commands actually run. With
`CARGO_LOG=cargo::shared_storage=trace`, Cargo also reports skipped
lookups, hashing and storage transfers. The `build cache bypass` event
identifies the package, target, mode, kind and first exclusion. An eligible
unit can still report `build cache request rejected` under its lookup key
when Cargo cannot verify the final command or its inputs. Lease probes do
not emit a second eligibility decision. At shutdown the storage worker
reports bytes read and written, uploads, misses, conflicts, cancellations
and pending work. Read and write counts include completed index and blob
operations, including absent keys and conflicting writes. I/O time includes
successful and failed operations. It excludes prefetch reads interrupted by
cancellation, the last consumer finishing or the foreground deadline.
At most four concurrent readers prefetch later results, bounded by the
build's job count. Cargo
reduces concurrency on sustained latency, falling throughput with rising
latency, or repeated failures. Bytes count payloads, excluding framing.
By default Cargo waits up to 250 ms for the first four lookups. It can continue
prefetching in groups of 128 while compilation runs. Cargo ranks up to
4,096 pending keys at a time and admits another key as each read starts.
The first reads favor ready units with more transitive consumers,
then code generation and linking. During `cargo check`, Cargo gives
additional priority to prerequisites of integration tests that need
rebuilding. The bonus scales with the number of direct dependencies
relative to the widest such suite. Equally wide suites receive equal
weight. Paths leading to compiled procedural macros break ties between
prerequisites. These priorities can move a unit ahead of others with
more consumers. When ready lookups fill the first four slots, the
background queue favors registry build scripts that declare `links`
and their prerequisites among units still waiting to run. This gives
large native output trees more time to transfer. Newly runnable units can
move ahead of speculative work. A waiting lookup yields its compiler
slot so that unrelated work can run. If the last ready command builds
a requested executable or test, an idle scheduler can wait for a
download already transferring that command's objects. Such waits share
one 80 ms window per build attempt and end by the prefetch deadline.

When other work can fill the available worker slots, a registry build
script with a `links` key can yield once to an active transfer of its
output. Cargo keeps no worker, jobserver token or output reservation for
the script. Cargo returns it to the ready queue as soon as it needs
another job, the transfer ends or the original prefetch deadline passes.
All scripts share that deadline. The usual input and output checks still
apply. A failed or incompatible transfer can delay a critical dependency.

If a registry library finds an empty local index while a provider is
already transferring its objects, the worker can wait for that transfer
and retry the local lookup once. The worker keeps its compiler slot,
so it skips or interrupts the wait if the scheduler needs another
worker after dispatching ready jobs. If the jobserver might have an idle
slot, Cargo gives the token request up to 5 ms within the same window.
All such library waits share a separate 80 ms window and stop by the
original prefetch deadline. A failed or incompatible transfer can delay a
compilation by that much. Index lookups alone trigger neither extra wait.
Metadata-only downloads use their usual validation path.

A prefetch only makes a candidate available for checking.
The `build cache summary` reports compiler and script hits after installation
and misses when an eligible request falls back to execution. Locally fresh
units and unsupported commands count as neither. A hit saves one command,
even if a later step in the build fails.

### Measuring build cache effectiveness

To record cache activity over several builds, enable local history in
`$CARGO_HOME/config.toml` and pass `-Zbuild-analysis` to each command.
History is off by default. Keep all `-Z` flags together after the command,
for example `cargo +nightly build -Zbuild-analysis -Zbuild-cache`.
The following settings can also come from the
environment or `--config`. A project cannot enable recording for you.

```toml
[storage]
history = true
history-project = "editor"  # optional label shared by related checkouts
history-max-days = 30
history-max-mib = 128
```

The cache history in `$CARGO_HOME/log/cache` is separate from `build.analysis`.
Each completed invocation records its command name, time, project label,
hashed workspace root and machine class, package names and versions, job
dependencies, decisions, timing, content digests and transfer counts.
The record can also name a file or program that kept a macro expansion
local, workspace-relative environment variables that changed and the
procedural macro packages visible to the compiler. For the path changes
described below, history can also record digests of those macro libraries.
Treat this data as private. It omits arguments, other paths,
environment values and diagnostics. It is never sent to a storage provider. Use a
different project label for unrelated work. Remove the directory to
clear history after closing Cargo.

Cargo publishes each record on completion and removes old records to meet
both limits. A full queue drops events and records the count. A failed
writer or an oversized run can leave a gap. A forced termination can leave
an unpublished temporary file. For `cargo run` recording ends before
launching the application. For one-off diagnostics, use
[`-Zbuild-cache-report`](#exploring-and-sharing-a-report) independently of history.

Query the last 30 days for the current workspace or configured project.
Pass `--since 7d` for a rolling seven-day window. Day groups use UTC.
Use `--project NAME` to combine labeled worktrees or `--all-projects` to
include every invocation in this Cargo home, including commands without
a workspace. Labels are assigned at collection time.

```console
$ cargo +nightly report cache -Zbuild-analysis --since 7d --group-by worktree
$ cargo +nightly report cache -Zbuild-analysis --project editor --misses
$ cargo +nightly report cache -Zbuild-analysis --all-projects --format json --redact
```

Group by `package` (name and version), `mode`, `project`, `worktree`, `day` or
`command`. Package and mode rows contain job measurements only. A run,
source lookup or transfer cannot be charged to a single package. Summed
job durations and run times can overlap. CPU samples count measured children,
including failures. Peak RSS reports the largest observed child.

The eligible hit rate divides installs by installs plus misses. The broader
reuse rate includes bypassed and undecided jobs in the denominator. Neither
rate includes locally fresh outputs. Use `--misses` to rank reasons by time
spent in commands. The JSON report includes this breakdown, daily totals,
publication outcomes, a worktree reuse table and each package that was
not shared because of an input of a macro. An install can match
both an import and an earlier publication in another checkout. These
associations use the same manifest digest and do not identify the writer
that supplied the bytes. A prefetch alone never counts as an install.

For a compiler environment miss on physical paths, `--misses` and the
JSON field `workspace_moves` can show relative `[env]` settings whose
effective value moved with the workspace root. Cargo compares one
earlier local result with the current command. Both commands must
compare the same set of root settings with the same path suffixes.
The build that missed must record history. A small local record from
the earlier build must also be available. Cargo uses the same record to
coordinate concurrent builds at a new path. It contains digests and
cannot authorize reuse. The report lists the variable names and the procedural
macro packages visible to the compiler, including indirect dependencies.
It omits values and paths. Use `--redact` to hide the names too.
Other inputs may also have changed. The list cannot tell you which macros
read a setting or whether it is safe to ignore the change.

For a generated path miss, `--misses` and the JSON field
`build_directory_moves` can show registry libraries that were bound to
a different build directory because the compiler process inspected
ancestors of the registry source. Both builds must record history.
Cargo checks that the request matches up to the build directory, including
the package and compiler working directory bindings. It omits this detail
for direct build inputs and when either comparison record is unavailable.
The list of reachable procedural macros includes re-exports. The compiler
itself may have inspected the paths. An observation cannot establish which
code inspected them or whether a macro declaration would be safe.
Use `--redact` to hide package names.

To distinguish builds of the same macro package, request the binary
inventory explicitly in an unredacted JSON report.

```console
$ cargo +nightly report cache -Zbuild-analysis --format json --macro-inputs
```

This adds `macro_inputs` to rows in `workspace_moves` and
`build_directory_moves` and groups jobs by the complete set of visible
macro binaries. Each entry gives the `package` as `name@version` and
`blake3` as the full digest of the compiled library used in the cache
request. Cargo omits the field for older records and when it cannot
identify every library unambiguously. The inventory includes indirect
dependencies. Visibility does not prove that a macro ran or that its
output is independent of an input. Keep these identifiers private.
Cargo rejects `--macro-inputs` with `--redact` or any other format.

Use `--health` for recorded integrity checks, repairs, transfer failures
and collection activity. A single damaged file can be encountered several
times. Missing content, failed reads and verified mismatches are separate
observations. Counts cover local named records checked by the build and
source caches. Provider-side repair, the provider's own collection and
legacy build object checks are outside this scope.

Use `--storage` when no builds are using the store. This scans the entire
current Cargo home storage version once, independently of report filters.
It reports logical content, allocated blocks where available, bytes
referenced across roots, unique referenced bytes and missing records.
The difference between referenced and unique bytes measures duplicate
logical references. Physical savings depend on filesystem behavior.
Invalid manifests can hide further references. The scan never contacts a
provider or repairs data.

#### Estimating the effect of restores

```console
$ cargo +nightly report cache -Zbuild-analysis --project editor --estimates --since 14d
```

Only earlier, completed compilations of the same manifest within the selected
history can supply costs. The operating system, architecture, available
parallelism and job limit must match. Use a separate Cargo home per machine.
The machine class cannot detect a faster processor or changes in system load.
The model retains up to 32 samples for each of the last 65,536 distinct keys
in insertion order. A first restore from another machine may have no
comparable sample. Check coverage and the number of single observations.

Gross CPU avoided adds estimated child CPU for matched restores. This omits
the cost of restoring files and running Cargo or a provider. Elapsed savings
use two simulations of each eligible dependency graph with a fixed job
limit and priority by dispatch order. The first uses observed job durations.
The second replaces matched restores with earlier full miss durations,
including publication. Metadata readiness can release downstream jobs
early. Unmatched jobs retain observed costs. Failed, incomplete, retried or
ambiguous graphs cannot train the model. A negative estimate means a
possible slowdown.

Compare the replay baseline with the measured graph span and check the
sum of absolute errors. External jobserver contention, time outside the
graph and changes to downstream decisions are unmodeled. Overlapping
builds can save work simultaneously. Summed estimates across runs do
not measure a person's time saved. Ranges show sensitivity to the lower
quartile, median and upper quartile of known costs. They are not confidence
intervals. Validate important decisions with paired builds.

#### Exploring and sharing a report

Write an offline interactive report to a file. Open it locally in a
browser with JavaScript enabled. Use the breakdown menu to compare daily
totals, the selected grouping, miss and bypass reasons, and matches across
worktrees. The page embeds the same aggregate data as `--format json` and
loads no external scripts, styles or data.

```console
$ cargo +nightly report cache -Zbuild-analysis --project editor --estimates --health --storage --format html --redact >cache.html
```

For sharing, `--redact` assigns report-local aliases to project, workspace
and package labels and to environment variable names in `workspace_moves`.
Counts, dates, command names and timings remain visible.
Review the report before sharing it. The report reads completed histories
locally. Unsupported or incomplete files are skipped and counted.

Run a producer, a build in another checkout and a warm repeat with the
same flags. Capture stderr separately for each invocation. For example:

```console
$ cargo +nightly build -Zbuild-cache -Zbuild-cache-report 2>producer.log
```

The command-line flag `-Zbuild-cache-report` prints one JSON object per
line with a marker on stderr. It does not enable caching on its own.
The `build-cache-layout-v1 ` record gives the active layout in
`virtual_paths` (true or false). A provider can also emit
`storage-summary-v1 ` records. Standard output is unchanged.

You can still collect unit and summary records through
`CARGO_LOG=cargo::build_cache_report=debug`. Child processes inherit
`CARGO_LOG`, so changing it between builds can itself cause cache misses.
The flag leaves that environment unchanged and takes precedence over
tracing for these records.

Read the JSON following each `build-cache-unit-v1 ` marker. This record
exposes package names, versions, target names, kinds and compile modes in
`identity`. For check mode, `identity.test` distinguishes test harnesses
from ordinary checks. The numeric `identity.unit` is local to the graph. Compare
packages across builds by name, version, target and mode. Separate feature
sets or profiles can produce multiple units. The records omit paths,
arguments, environment values and cache keys. Other stderr messages can
include private information.

`decision.outcome` records the action taken for each dispatched job:

* `fresh` reuses local outputs, including work completed by a concurrent build.
* `bypass` gives the exclusion in `decision.reason`. For example,
  `request-rejected` means Cargo could not verify the final request.
* `miss` runs an eligible command. For compiler candidates Cargo reports
  the furthest match, from `empty-index` through `request-mismatch`,
  `environment-mismatch` and `manifest-unavailable`. A request includes
  compiler, arguments, dependencies and source snapshots. For observed
  build scripts Cargo reports the closest candidate in the last lookup.
  It loads the manifest before comparing the request. A failed check of
  observed files gives `changed-inputs`, and a failed check of inherited
  variables gives `environment-mismatch`. Cargo reports `no-match` if the
  destination is unavailable or a script needs a local run or a permanent
  folder. The separate lookup for explicitly trusted `build-cache-script`
  generators also uses `no-match` for an ordinary miss. Other reasons include
  `stage-error` for unusable outputs and `pipelined` when dependencies are
  still producing objects. For incremental tests, `retained-debug` means
  Cargo could not reuse the local `.dwo` files or safely install the
  executable beside them and ran rustc instead. With macro verification,
  `verify-consumer` means Cargo selected the ordinary compiler command
  to check a result at the consumer's actual paths. A difference
  in either comparison gives `rebuild-differs`. If Cargo could not check
  a result, it reports `rebuild-unavailable`. None of these
  cases installs the cached result or publishes a replacement.
* `installed` replaces one compiler or build script command.
* `undecided` includes other jobs and failures before a decision.

`success` describes the job result. A later failure can follow an installation.
`job_us` measures elapsed microseconds from dispatch through job completion.
`decision_us` measures the portion through the decision, including startup,
final command preparation and any synchronous lookup and installation.
It is zero for undecided jobs. Within `timings`, `request_us` covers final
request verification, `restore_us` covers lookup through staging and
installation, including any wait in a library worker for an incoming
transfer. `command_us` covers compiler or script execution, and
`record_us` covers capturing a result. Skipped phases report zero.
Background transfers overlap jobs. Use the separate storage summary for
worker totals because several units can share a transfer.

`cpu_user_us` and `cpu_system_us` give CPU time in microseconds spent in
user and kernel mode by the command. Multiple threads can accumulate
more CPU time than the elapsed `command_us`. On Unix, usage can include
descendants the command waited for. Windows counts only the command
process. `peak_rss` gives peak resident memory in bytes. These fields
are null when no process ran or the operating system supplied no
measurement. A measured CPU time of zero is valid for short commands.

`publication` reports local publication (`local`), submission to the storage
worker (`submitted`), or a reason Cargo could not record or publish an
eligible result, such as `embedded-path`, `macro-inputs`, `unverified-input`
or `diagnostics`. Submission does not confirm delivery. A null value means
no publication decision was recorded. A registry package with its physical
source path embedded can report `local` even with a provider configured.
Other embedded paths, including paths to build outputs, can still prevent
publication.

When Cargo finishes a library before its dependencies, publication may
have to wait for their outputs. The command-line report retains the
original job timings and prints a single unit record with the final
publication decision, including `abandoned` if the inputs never completed.
The tracing target logs the provisional decision (`deferred`) immediately
and the outcome separately.

`output-layout` means the output directory is unsuitable for publication.
For example, an incremental test build can retain debug files from earlier
compilations. Cargo can look up a test executable in this case but cannot
publish a new executable with a mixture of old and new debug files.
If every candidate in a nonempty local index has a known change to a
package input, Cargo can report `source-mismatch` before preparing the
complete request. This can count a miss even when a later dependency,
argument or tool check would have produced a `request-rejected` bypass.
Cargo still checks an observed linker and reports `unverified-linker`
when that check fails.

A failed lookup counts as a `miss` with the reason for that failure and
`publication` set to `output-layout`. Earlier versions reported a `bypass`
with reason `host-output-layout` before any lookup. These additional misses
can lower the reported reuse ratio even when the same commands run.

`previously-embedded-path` means a recent executable contained a local
path and rustc read a generated file containing one. After a miss Cargo
can skip observing the same link for five minutes. This local hint
covers the package, compiler, arguments, compared environment, linker,
library search paths, compiled dependencies, build-script directives
and generated files. Cargo normalizes local directory names in the
generated text. All generated outputs, including those of dependencies,
must fit within eight files of at most 64 KiB each, without any NUL
bytes. Cargo skips this hint for source symlinks, procedural macros,
native search directories and outputs in shared folders. It still
attempts every lookup and repairs incomplete entries.

The `build-cache-summary-v1 ` JSON groups job counts (`jobs`) and sums of both
durations by outcome. Absent groups have zero jobs. Divide installed jobs
by installed plus missed jobs to measure reuse among eligible commands
when that denominator is positive. Group misses and bypasses by package
and sort by total job time to identify expensive work across a large graph.
Retries can dispatch a unit again. Parallel jobs overlap, so use a separate
wall clock for build duration and compare repeated runs to measure savings.
For example, group compiler and script time by package and target kind:

```console
$ sed -n 's/^.*build-cache-unit-v1 //p' producer.log | jq -s 'group_by(.identity.package,.identity.kind) | map({package: .[0].identity.package, kind: .[0].identity.kind, command_us: map(.timings.command_us) | add}) | sort_by(.command_us) | reverse'
```

### Verifying macro expansions

To check the results that Cargo restores for macro consumers, build into an
empty target directory with `build-cache.verify` set to `"macros"`:

```console
$ cargo +nightly build -Zbuild-cache --config 'build-cache.verify="macros"' --target-dir verify
```

Cargo checks the cached library metadata or finished executable against
a private rebuild without the environment variables that the request
does not contain. For results that require a particular registry path,
the private rebuild reads the original sources and preserves environment
values pointing into the package, including values set by build scripts.

On physical paths Cargo also runs the ordinary compiler command in the
receiving checkout. A macro can inspect a path such as `--out-dir` and
behave differently there than in either of two temporary directories.
If the first comparison passed, Cargo also compares the ordinary output
with the cached result. The checkout keeps the ordinary output in all
cases. This counts as a local compilation and does not publish a replacement.

With virtual paths, Cargo can reproduce the original logical names with
private output, incremental and temporary mounts. It checks the original
and reduced environments privately.

The last line counts the results that were equal, different or not
comparable. An incremental build script and a package that does not compile
at another path are examples of results that may be impossible to compare.
Cargo names the macros involved in differences. For any failed or
inconclusive comparison, Cargo uses the ordinary compiler command and
neither installs the cached result nor publishes a replacement.

This takes longer than a build without a cache. Use it occasionally, for
example in a scheduled job or after adding a macro. A macro that depends on
the clock or a random number can still produce equal results by chance.

### Declaring independent inputs for audited procedural macros

A macro can read a configured variable without spelling its name in the
binary. It can also choose a file by inspecting the compiler's output
directory. These possibilities normally prevent sharing between some
physical worktrees. Keep the default when you do not know what the macros
read.

With `-Zbuild-cache`, you can declare a particular compiled macro library
independent of a specific input. The declaration affects shared reuse only.
The compiler and the macro still receive the original paths and environment.

For example, if you have audited a macro that ignores the checkout root
`EXAMPLE_ROOT`, compute the BLAKE3 digest of its compiled `.so` with
`b3sum`. Replace `<digest>` below with all 64 lowercase hexadecimal
digits. Put the declaration in your personal Cargo configuration or pass
it with `--config`.

```toml
[storage]
build-cache-macro-contracts = ["<digest>:independent-of-env:EXAMPLE_ROOT"]
```

Two declarations are available. They apply separately.

- `independent-of-env:NAME` allows a relative `[env]` setting that names
  the workspace root to move with the checkout. Cargo rejects known
  tool and build control variables. Cargo still distinguishes
  trailing separators and `/.`. Explicitly tracked variables, inherited
  overrides, other paths and rustc's `env!` and `option_env!` dependencies
  retain their usual checks.
- `independent-of-build-dir` means the macro does not depend on the
  location of the build directory, including when choosing files to read.
  For registry consumers, inspecting an ancestor of the registry source
  alone then need not bind the result to that build directory. Cargo still
  verifies each recorded observation. Paths under the build directory and
  generated inputs in that directory keep their usual checks.

These settings apply to library and metadata jobs in physical layouts with
an open environment. Each declaration must cover **every** procedural macro
library the job can load, including re-exports. A missing or different
library falls back to the usual comparison. A project cannot add
declarations to a user's list.

An incorrect declaration can produce **stale build results**. A digest
identifies bytes. It cannot establish independence. Include initialization
code, wrappers, dynamically loaded libraries, helper programs and any indirect
uses in your review. Revisit it when the tools or their environment change. Use
[`build-cache.verify`](#verifying-macro-expansions) on a fresh target to
check individual results. If Cargo cannot complete the comparison, it
counts the result as not comparable. Verification does
not remove declarations or cached results. Remove a suspect declaration
before building again. A successful comparison cannot prove that a
declaration holds under every input.

### Selecting the environment of a build

Compilers and build scripts inherit every variable of the shell that runs
Cargo. Most of them have nothing to do with the build, but a program could use
any of them. Cargo cannot see which ones it reads, so it looks for their names
in the files of the program. This can compare unused variables and miss names
that a program computes.

For shared compiler results that use procedural macros, Cargo also compares
the effective values of [`[env]`](config.md#env) settings, including caller
values that override non-forced settings, even when the names appear nowhere
in the macro. With `virtual-paths.output-env = true`,
this includes the three output variables and Cargo's active output directory
guard. A macro can read the spelling of a path, so even a relative setting
that resolves differently in another worktree can prevent reuse. Other
computed names in the inherited environment still need an explicit declaration.

To cover a computed name without changing what programs inherit, declare
the caller inputs in your Cargo home configuration on Unix with `-Zbuild-cache`:

```toml
[storage.build-cache-environment]
track = ["SCHEMA_VERSION", "PROBE_LIMIT"]
```

Cargo also accepts space-separated names in
`CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_TRACK`. Use exact names containing only
ASCII letters, digits and underscores. Cargo sorts and deduplicates the list.
The environment variable that supplies it is itself visible to programs,
so changing its spelling can still affect reuse. Cargo compares each input after applying [`[env]`](config.md#env), including
the difference between an unset and an empty variable. Changes can invalidate
build scripts, linked targets and crates that use procedural macros, even in
the same build directory. Path values must match byte for byte across worktrees.
Cargo compares both the caller input and the value passed to the command.
For example, tracking `LD_LIBRARY_PATH` can prevent reuse across worktrees
when Cargo adds a local output directory for a script. Tracking `TEMP`,
`TEMPDIR`, `TMP` or `TMPDIR` disables observed script sharing because
observation would replace these values. A separately trusted generator still
uses its own input contract. If a private verifier would need to change an
exact input, such as `TMPDIR` or a path into the workspace copy, it reports
the result as not comparable.

Use this for caller inputs. Cargo still supplies its own settings such as
`OUT_DIR` and `NUM_JOBS` to scripts. Detection of other variables continues as
usual and can still miss computed reads. The cache key includes a digest of
these inputs. Avoid secrets since a program can embed them in its outputs.

Some projects use the root directory of a checkout for snapshot tests.
For example, the project's `.cargo/config.toml` can contain these settings.

```toml
[env]
EXAMPLE_SNAPSHOT_ROOT = { value = "", relative = true }
EXAMPLE_TEST_SOURCE = { value = ".", relative = true }
```

On Unix with `-Zbuild-cache`, you can limit which commands receive these
paths. Specify exact names in your Cargo home configuration or use
`--config`.

```toml
[storage.build-cache-environment]
program-only = ["EXAMPLE_SNAPSHOT_ROOT"]
test-only = ["EXAMPLE_TEST_SOURCE"]
```

- `program-only` applies the setting to programs launched by `cargo run`,
  `cargo test` and `cargo bench`, including any configured runner.
- `test-only` applies it when compiling or checking test and benchmark units.
  Ordinary dependencies, including the library used by an integration test,
  still compile without the setting.
- `rustdoc --test` compiles and runs examples in one invocation, so it
  receives both sets of settings. Ordinary documentation, compiler probes
  and build scripts receive neither.

Only settings with `relative = true` and a value of `""` or `"."` qualify.
The root is determined by the file defining the value. Missing settings
have no effect. Cargo rejects other values for selected names, as well as
known compiler, wrapper, loader and output controls such as `PATH`,
`CLIPPY_CONF_DIR` and `CARGO_TARGET_DIR`.

This changes the build environment. For example, a macro in an ordinary
library will no longer see the configured path. Check the project's
requirements first. Never select variables that control the compiler or a
wrapper. Cargo cannot identify the private inputs of custom tools.

Scoping leaves inherited values in place. Even `force = true` applies only
to the selected commands. A name cannot occur in both lists, and neither
list can be combined with `path`. Without `-Zbuild-cache`, the usual `[env]`
rules apply to every command.

Cargo tracks each scoped name as described for `track` above. This can let
ordinary dependencies share results while preventing reuse of test and
benchmark executables. For example, if `EXAMPLE_TEST_SOURCE` gives the test
compiler a different absolute path in each worktree, Cargo cannot reuse the
executable across those worktrees, even if the test never reads the variable
and uses no procedural macros. Choose `program-only` if the path is needed
only when the test runs.

With `-Zvirtual-paths`, a relative setting can resolve to the same virtual
path in both worktrees. Cargo still compares paths byte for byte. Inherited
values are not remapped and can independently prevent reuse.

To restrict what programs inherit instead, replace `track` with the following
selection. Compilers and build scripts
then see nothing else, and Cargo compares everything that they inherit, except
the location of temporary files and the settings for backtraces:

```toml
[storage.build-cache-environment]
path = "/opt/toolchain/bin:/usr/bin"
pass = ["LDFLAGS"]
script-path = "/opt/protobuf/bin"
script-pass = ["CC", "CFLAGS", "PKG_CONFIG_*"]
```

- `path` replaces `PATH`. The compiler finds the linker there, and a build script
  finds its programs there. Entries that the shell adds to `PATH` no longer
  affect the results. `path` has to contain everything that the build needs,
  usually including `rustc` for scripts that run it.
- `pass` lists the variables that remain visible. A trailing `*` stands for the
  rest of a name.
- `script-path` and `script-pass` add programs and variables that only build
  scripts see.
- On x86-64 Linux, `script-disable-io-uring = true` makes the native
  `io_uring_setup` system call return `ENOSYS` for build scripts and their
  children. Use this only with tools that can fall back to ordinary system
  calls. It also applies when observation is unavailable. If Cargo cannot
  install the filter, the script cannot start.

Any change to `path` or to a variable in `pass` compiles every crate that uses
macros and everything that is linked again. Prefer the settings for scripts where
they are enough. After such a change every script runs again, but Cargo still
reuses the crates if the scripts have the same output.

This only applies with `-Zbuild-cache` on Unix. Set it in the configuration in the
Cargo home, on the command line, or through variables such as
`CARGO_STORAGE_BUILD_CACHE_ENVIRONMENT_SCRIPT_PASS`, with names separated by
spaces. A project cannot set it. A development shell with a fixed set of tools can
export these variables, so that every shell for the project gets the same results.

Cargo always passes `HOME`, `CARGO_HOME`, `TMPDIR`, the variables of rustup and
those that configure rustc or its backtraces. It sets `SHELL` to `/bin/sh` unless
the variable is listed. The variables that Cargo sets for
[crates](environment-variables.md#environment-variables-cargo-sets-for-crates)
and [build scripts](environment-variables.md#environment-variables-cargo-sets-for-build-scripts)
and those in the [`[env]`](config.md#env) table are visible as usual. A value in
this table replaces a hidden variable, even without `force = true`. The programs
that `cargo run`, `cargo test` and `cargo bench` start get the whole environment.
A program in `RUSTC_WRAPPER` or `RUSTC_WORKSPACE_WRAPPER` only sees the selected
variables, except that `cargo clippy` keeps its own.

If a build script declares a hidden variable with `cargo::rerun-if-env-changed`, or a
crate asks for one with `env!` or `option_env!`, Cargo prints a warning with its
name. Add the variable to one of the lists if it should affect the build. A program that
reads a hidden variable without such a declaration behaves as if the variable
is not set. Cargo also warns about programs that a build script looked for in vain
although they are in the `PATH` of the shell. It repeats these warnings when it
reuses a result in another worktree.

Results in the build directory follow the same rules. They become outdated if
the selection or the value of a selected variable changes, whether or not a package
declares that it depends on it. Everything that runs Cargo in the same build
directory should therefore use the same selection, including an editor.
Otherwise each of them makes the results of the others outdated.

### Keeping the results of a package local

To keep the results of a package in each worktree, disable sharing in the
`Cargo.toml` at the root of the workspace:

```toml
[workspace.build-cache.package.tiny]
share = false
```

This applies to every version of `tiny`, also if it is a dependency. It
skips compilation caching and script replay, and takes precedence over
explicit script trust. If a procedural macro contains the package, Cargo
also compiles every package that can expand the macro. Use the setting for
a macro with inputs that Cargo cannot detect, or for a package that costs
less to compile than to verify and transfer. Cargo still checks local
freshness and can reuse other packages. Removing the setting makes existing
entries eligible again.

To exclude packages without editing a workspace, list
[package ID specifications](../reference/pkgid-spec.md) in
`$CARGO_HOME/config.toml` or supply them with `--config`.

```toml
[storage]
build-cache-local-packages = ["example-macro@1.2.3", "local-generator"]
```

This keeps that version of `example-macro` and every version of
`local-generator` private across workspaces using the setting. An
unqualified name can match multiple sources. Use a source-qualified
specification to restrict it further. A project configuration file cannot
set this list. A package stays private if either the workspace or the user
excludes it.

With `-Zbuild-cache`, adding an exclusion invalidates the package's
local fingerprints. Cargo checks its dependents again, including users of
reexported macros. Subsequent builds with the same selection can stay
fresh. This also applies when verifying a package in the same build
directory. Use the same settings for all commands sharing that directory.
Switching the cache off or removing an exclusion can cause another rebuild.

After a verification mismatch, exclude the affected macro. Verification
alone does not change the sharing policy. Excluding a package leaves older
cache entries and rustc's incremental state in place. For a clean rebuild,
use a fresh target directory and, if configured separately, a fresh build
directory.

### Reusing build scripts

On `x86_64-unknown-linux-gnu` Cargo observes each build script and reuses its
result in other worktrees where everything that the script used is the same. A
script needs no changes for this. The result is shared if the script:

- only changes files in `OUT_DIR` and in the directory for temporary files,
- opens no socket, and
- writes no file that contains the location of the worktree.

Cargo sets `TMPDIR` to a new directory for each run. The output of the script
can contain locations of the worktree, for example in
`cargo::rerun-if-changed`. Cargo replaces them for each worktree. A script that
needs a program with `setuid` permissions cannot be observed.

By default, a tool that requests an `io_uring` can open files outside Cargo's
observation. Cargo lets it run and keeps the result local. If
`CARGO_LOG=cargo::shared_storage::build_cache=debug` shows `reason=IoUring`,
consider [selecting a build environment](#selecting-the-environment-of-a-build)
with `script-disable-io-uring = true`. Cargo still checks every observed input.
For example, a tool that reads `/proc/cpuinfo` can miss the cache because
processor frequencies change.

A result is reused only where all of the following are the same:

- The executable of the script and the variables that Cargo sets for it.
- The contents of each file that the script or one of its programs read,
  the names in each directory they listed, and the absence of files they
  looked for. Cargo also compares the Unix permission bits of observed
  mutable files and directories. This includes generated files whose
  permissions a dependent script copies. For metadata probes Cargo also
  compares regular file sizes and hard link counts, and checks whether the
  final path component is a symbolic link and where it points, even for
  dangling links. Files in the package or the workspace can be at another
  location.
- `PATH`, and which of the files that they found there can be executed. The
  directories of `PATH` in the worktree can be at another location.
- The variables that the script declares with `cargo::rerun-if-env-changed`, and
  each inherited variable with a name that occurs in the executable of the
  script or of a program that it started.

Cargo assumes that a path inside the checkout follows the checkout when it
moves. For example, a script in `first` can open `first/input` by joining
`input` to its manifest directory or by appending the literal `first/input` to
the parent directory. Cargo sees the same lookup. If the script needs the
original checkout by name even when run elsewhere, set `share = false` for
that package. A linked package can reach a file from a different working
directory, so Cargo checks both names where they can move separately.

Variables that describe the terminal or the shell and the settings of the
standard library such as `RUST_BACKTRACE` are only compared if the script
declares them. Cargo cannot detect that a script reads a variable with a name it
computes, lists the whole environment, or depends on the clock or a random
number. Declare such a variable,
[select the variables](#selecting-the-environment-of-a-build) that scripts see,
or disable [sharing](#keeping-the-results-of-a-package-local) for the package.

If another build is running the script with the same inputs, Cargo waits for its
result. The builds have to agree on everything that Cargo knows before the
script runs, including
[`storage.build-cache-host-link-id`](#reusing-host-programs) if it is set.
If Cargo cannot share an ordinary run, later builds with the same known
inputs skip the wait. They still check for a shared result. For example,
Cargo skips the wait after an incomplete observation or a write outside
the output directory. If an input changed during the run or an I/O
error prevented Cargo from recording the result, later builds can wait
again.

If a trial in a [permanent folder](#permanent-folders) is interrupted or
cannot be observed, Cargo falls back to the ordinary `OUT_DIR`. Another
worktree can still try the permanent folder.

When a build script starts Cargo, the parent may be waiting for the child.
Cargo recognizes these calls by an inherited `OUT_DIR` or the virtual
layout's active output guard. If the script or its output folder is busy,
Cargo runs the script locally. A restricted layout that filters these
variables forwards a scheduling hint without revealing the paths.

Pass `-v` or run `cargo report cache` to learn why a script is not shared.

#### Native output at stable virtual paths

On Linux, combining `-Zvirtual-paths` and `-Zbuild-cache` can reuse files
that contain their own `OUT_DIR` without changing its name. This applies to
observed registry build scripts that declare `links`. The path must be the
same in both builds.

Workspace, Git and registry build scripts can also use a private directory
when their files embed the logical output path of a dependency. A direct
dependency must supply that path through Cargo metadata. It may forward a
path received from one of its own dependencies. Cargo checks the declared
dependency chain, the metadata and the observed inputs on each use.
Receiving a path without embedding it leaves the usual folder policy in
effect.

The first run keeps its ordinary build directory. Another worktree with
empty output and run directories can receive private copies there. Cargo
checks each object before installing the tree. An edit to a restored file
affects only that worktree. A rerun with existing output sees those files.
Programs that use an embedded virtual path still need that layout at runtime.

Cargo preserves file modes, internal hard links and chains of relative
symlinks to sibling files or directories. Restoration keeps older timestamps
and the order and ties of newly generated timestamps for tools such as Make.
Each symlink target must be a bare sibling name. A missing target, a cycle,
any other symlink form or an external hard link keeps the run local.
Cargo also runs the script locally if the build directory resolves through
a symlink, the inventory or serialized manifest exceeds its budget or
reuse would grant wider permissions. These cases can lose sharing compared
with a permanent folder. The explicit native first-run option below still
takes precedence.

#### Permanent folders

Generated code, native libraries and debug information can contain the path of
`OUT_DIR`. For results shared through a permanent folder, Cargo stores the
files in `$CARGO_HOME/storage`. `OUT_DIR` contains its
path when Cargo compiles the package, and when it runs its programs and tests.
With `trim-paths`, messages and debug information show the folder as
`/cargo/out/<name>` for ordinary results and `/cargo/native-out/<name>/out`
for native first runs. These mappings also apply when a later build
reuses the script output without `-Zbuild-cache`.

Usually Cargo moves the files there after the first run. The name of the folder
then depends on their contents, so a script that generates the same files again
does not cause a compilation. If the files contain the path of `OUT_DIR` itself,
the first run stays in the worktree. Outside the stable virtual case above,
the next worktree runs the script in the permanent folder and shares that result.

For native registry packages on x86-64 Linux, set
`storage.build-cache-native-folders = true` in your personal Cargo
configuration, on the command line or with
`CARGO_STORAGE_BUILD_CACHE_NATIVE_FOLDERS=true` to try a permanent
`OUT_DIR` from the first run. This changes the observable path. Use it for
cooperative scripts that can start in an empty folder and do not rely on
its name or on paths above its parent directory. A project cannot enable
this option. It applies to registry
packages declaring `links` with no previous files in the ordinary output
directory.

To opt in only specific producers, set `storage.build-cache-native-packages`
to a list of [package ID specifications](../reference/pkgid-spec.md). This
example selects all registry versions of `libz-sys` and only version 0.2.3 of
`example-sys`.

```toml
[storage]
build-cache-native-packages = ["libz-sys", "example-sys@0.2.3"]
```

An unqualified name matches across registries. Use a source-qualified
specification to narrow it further. Unselected packages keep their usual
placement even if they consume metadata from a selected producer.

Cargo combines lists from personal configuration, the command line and
`CARGO_STORAGE_BUILD_CACHE_NATIVE_PACKAGES` (space-separated). Projects
cannot add entries. When a list is configured, only matching eligible
packages can receive new folders, even if `build-cache-native-folders`
is true. An empty combined list selects none. Set
`storage.build-cache-native-folders = false` to disable new allocations
regardless of the list. Existing builds keep their files in place.

Virtual builds use their own output locations by default. To enable
permanent native folders inside a live, unrestricted layout, also set
`virtual-paths.native-folders = true` in user configuration or pass
`CARGO_VIRTUAL_PATHS_NATIVE_FOLDERS=true`. This binds the user's native
output storage at `/cargo/native-out` (or under the selected virtual root).
The mount is part of the layout and changes compiler identity. New folders
require this mount and either storage opt-in. Commands adopting the same
layout can use it. Cargo omits the mount for nested remounts, snapshots, restricted
layouts and host-only commands. Each retains its usual output policy. Keep the host build directory accessible and
stable until its private outputs are no longer needed. Cargo validates
the physical build record before pinning a private result.

Cargo creates a new, exclusively owned parent directory containing
`out` and runs the command once. Files left next to `out` belong to
the same private run and prevent publication. So do references to the
private parent itself in files or script messages. A failed command
loses its partial files. Only a verified result
can be installed in another worktree. A successful script whose output
cannot be shared keeps its own private files until the local build record
is replaced or garbage collection finds the record gone. This also applies
to withheld runs with relocatable files. Another file changed by the script
could refer to the original directory. For programs and tests Cargo includes
native library search directories inside a used script output folder
or its private native parent in the runtime library path for the corresponding
target. This includes
paths advertised by dependent scripts through `DEP_*` metadata. Cargo
orders the paths by their original locations in the build directory.

All first native runs keep their random folder name, even for plain
output. A program can encode its output path or derive file names from
a hash of it. Builds after eviction or in independent stores can produce
different debug information even with `trim-paths`. Independent paths
count as different inputs. Cargo therefore cannot detect inconsistent
output between those runs, including changes caused by an unobserved
input. Identical files from separate runs no longer share a folder.
When a script cannot be shared, the distinct private path can also cost
compilation reuse for its package and for consumers of `DEP_*` values
containing the path.

Native first-run directories and their ownership records have separate
locations in the v2 store. Older collectors can retain or evict the cache
objects and leave these directories alone. Collect with a client that
supports every output layout in use. In particular, an experimental
client with physical native folders but no virtual native mount can
delete active virtual folders during collection. Avoid sharing Cargo
home with such clients. A client can try another
matching installation if a damaged object prevents restoration before
the build record is written.

With virtual paths, a configure log can also contain the stable logical
temporary directory derived from `OUT_DIR`. Cargo still removes temporary
files after the run. It keeps results
local if a log contains a randomly chosen temporary directory.
For a tool that searches parent directories for configuration, Cargo compares
the files and missing names at the same logical paths in each worktree.

Outside the native first-run option, a script that has to run in every
worktree can get a folder as well, unless it
also changes other files in the build directory. If it generates the same files
in another worktree, Cargo reuses what was compiled from them.

A script always starts with an empty `OUT_DIR` if its files have a folder. A
native build system therefore cannot continue an earlier build there. Disable
sharing for a package while you develop its native code.

A shared folder is **read-only**, because several worktrees use it. A procedural macro,
a test or another build script cannot write to it. If a package depends on this,
disable [sharing](#keeping-the-results-of-a-package-local) for it, or use
[`CARGO_TARGET_TMPDIR`](environment-variables.md#environment-variables-cargo-sets-for-crates)
in tests.

A folder exists as long as the storage has its result or a build directory uses
it. `cargo clean gc -Zgc` removes the others. If a folder is missing, Cargo
restores it or runs the script again.

### Trusting a deterministic build script

`-Zbuild-cache-script=NAME` with `-Zbuild-cache` authorizes Cargo to reuse
the output of a **trusted workspace member** named `NAME`. To trust several
members with the same inputs, list their exact package names separated by
commas. The option is command-line only. On a match, Cargo restores private
writable files and replays the script directives and diagnostics. By default
Cargo checks the script executable's contents even when its compilation is
itself a cache hit. A missing or corrupt cache entry, or an existing output
tree, causes Cargo to run the script.

This option is an assertion by the user. Cargo cannot sandbox a script or
infer determinism from its rerun directives. Only use it for a script that:

* Is a pure function of file names and contents inside its package, Cargo's
  target, feature and profile settings, and declared environment values.
  It must declare all file and inherited environment reads with
  `rerun-if-changed` and `rerun-if-env-changed`.
* Uses `OUT_DIR` and manifest paths only to locate files. It must ignore
  prior outputs, file metadata, jobserver state, dynamic library paths and
  other machine-specific settings. It must never depend on the clock,
  randomness, subprocesses, external tools or the network.
* Writes only regular UTF-8 files and directories inside `OUT_DIR`, with
  no other side effects. Its output streams and generated data must be
  portable and safe to share with all readers of the cache.

Cargo limits this experiment to packages below the workspace root without
`links`. By default, Cargo excludes build dependencies and requires an empty
output directory and at least one relative file watch. Only rerun directives, `rustc-cfg`,
`rustc-check-cfg`, `rustc-env` and warnings are supported. Cargo checks
the executable, tools, package contents and directory membership, along
with the command environment and declared environment values. It leaves
overrides in effect and ignores scripts outside this subset.
With a frozen virtual workspace, edits outside the package and declared
inputs can still reuse the trusted script result. Declare **every**
search directory, including empty directories that may later supply a
higher-priority header. Each directory's membership affects reuse.

Pass `-Zbuild-cache-script` before a Cargo alias or invoke the built-in
command directly. A workspace can define aliases, so Cargo rejects this
option when it appears in the expanded command.

#### Declaring generator inputs

To include linked build dependencies and additional inputs, append the complete
set of input files or directories to the package list. Separate paths with
`:` on Unix or `;` on Windows. For example, two generators might use the
same workspace schemas, configuration and immutable external compiler.

```console
$ cargo +nightly build -Zbuild-cache -Zbuild-cache-script=client,server:schemas:generator.toml:/opt/tools/v1/compiler
```

Relative inputs start at the workspace root. Use absolute paths for external
files and directories. Cargo binds those paths and their contents to the
request. It checks every declared tree, including directory membership, before
and after generation or restoration. Inputs must exist, with no symbolic links,
parent components or overlap with Cargo's target and build directories. Cargo
accepts up to 4096 additional entries, counting roots and their descendants.

In this mode, the trust assertion covers the linked dependencies and tools
as well as the script. The script may invoke the declared immutable tools.
Include all files they consult and keep their runtime environment fixed.
A private optimization cache must be disposable and have no observable
effect on generation.

The script must still declare its watches. Cargo accepts absolute watches
in the package and declared trees and rewrites workspace watches relative
to the package for replay. External watches retain their absolute paths.
Watches cannot extend the input set. Generated files, diagnostics and other
directives must remain independent of the checkout and output locations.
Cargo runs the script normally if it cannot verify the inputs or outputs.

#### Pinning a relocatable generator

A build dependency can embed a checkout path in the executable, for example
with `env!("CARGO_MANIFEST_DIR")`. The executable then differs across
checkouts. If the only effect of such paths is locating declared inputs,
you can explicitly vouch for equivalent generators across checkouts.
Append `@DIGEST` to the package list before the first input path.

```console
$ cargo +nightly build -Zbuild-cache "-Zbuild-cache-script=client,server@${GENERATOR_ID}:schemas:/opt/tools/v1/compiler"
```

**This changes the trust boundary.** Cargo uses your 64-character lowercase
hexadecimal digest and the checked inputs in place of the script executable
digest. Supply it from a trusted build environment. For example, hash a
canonical record of the toolchain and native environment, locked dependency
sources, build configuration and all generator inputs. Cover build scripts,
procedural macros, their tools and any environment they consult. Ensure that
all of these inputs stay fixed during the build. A constant label or the
lockfile alone cannot establish equivalence. Keep the default executable
check if you cannot audit this contract.

Cargo additionally binds the workspace manifest and lockfile, compiler,
compilation units, flags and features, and every path dependency of the
script, including transitive dependencies. It checks the output trees and
directives of workspace dependency build scripts that affect the generator.
Path dependencies must be inside the workspace and fit the input limits.
Artifact dependencies and custom lockfile paths cause a bypass. The digest
does not authorize any additional packages or external watches.

#### Planning generator reuse

Cargo can omit a pinned generator's executable and private prerequisites
when a local candidate matches the current command, environment, declared
inputs and graph. Shared prerequisites remain scheduled for other consumers.
With `@DIGEST`, any dependency script execution prevents early lookup,
including scripts from registry and Git dependencies. Compiler diagnostics
or script warnings in the skipped jobs also prevent pruning. Cargo restores
unused-dependency reports and includes verified generator sources and tools
in the output dep-info file. A worker checks all output objects and reparses
the directives under ordinary write admission. If the candidate disappears
or validation fails, Cargo drains the attempt and retries with the complete
graph.

Use `@closure-DIGEST` in place of `@DIGEST` only when you can vouch for
**every step in the generator dependency graph**. This includes deterministic
dependency scripts from all sources. All their inputs and effects must be covered
by the declared sources, explicit tool inputs and your digest. No skipped
command may have required side effects. The result must be independent of
the job count and build directory. Cargo can then use this evidence before
running the dependency scripts, and omits `NUM_JOBS` from the
command identity. It still validates explicit environment watches. Change
the digest whenever the toolchain, native environment or an otherwise
untracked input changes. Omit this permission if in doubt.

The cache report counts skipped generator prerequisites separately from
installed results. Skipped work is excluded from the hit-rate denominator.

### Choosing a trust boundary

A shared cache allows its writers to supply code to every reader.
For example, a pull request that runs arbitrary build scripts can also
modify files writable by that job. Give untrusted jobs separate Cargo
homes and separate destinations from release builds. Protect the socket,
provider executable and any configuration it reads. A read-only service
limits what a client can publish, but readers still trust every writer.

Use the [storage settings](config.md#storage) to choose a destination.
Avoid setting a destination globally if some projects contain private
source or generated data. Offline mode still permits directory sharing.
To stop sharing entirely, remove the destination from user configuration
and the environment. Before reusing a Cargo home, remember that selecting
the original destination again can replay pending uploads.

### Sharing compiled libraries through a directory

Set `storage.dir` in your Cargo home configuration, with `--config`, or
through `CARGO_STORAGE_DIR`. Use an absolute path to a trusted directory.
Project configuration cannot select a destination. Cargo uses a private
store in each Cargo home and copies verified files to and from a separate
`cargo/v1` directory under this path. This local option works offline.

Cargo tries to restore artifacts before admitting compiler work. It bounds
the wait and falls back to compilation on a miss or a storage failure.
After local publication, a background worker uploads complete entries.
Interrupted uploads can resume on the next build with the same directory
and repository identity. Replacing the directory disables replay of old
uploads. Deleting the local cache also removes its pending uploads.

To clear the shared cache, rename the `cargo` directory under this path and
then delete it. You can do this while builds are running. A build that has
uploaded files to the old directory does not add them to an index in the new
one. Its remaining uploads fail, which only matters if you have set
`storage.build-cache-wait`. If you delete files in place instead, an index can
refer to files that are gone. Cargo treats this as a miss until a build uploads
the same result again.

Only share a directory with users you trust to provide executable code.
Artifacts can contain source paths, diagnostics and other private data.
Content digests detect damage but do not authenticate publishers.

### Sharing compiled libraries through a local service

On Unix, set `storage.endpoint` to the absolute path of a listening Unix
domain socket. The service must implement Cargo's experimental
[local storage protocol](storage-protocol.md). Configure the endpoint in
your Cargo home, via `CARGO_STORAGE_ENDPOINT` or with `--config`.
Set at most one of `storage.dir`, `storage.endpoint` and `storage.provider`.
Offline and frozen builds skip socket access and startup. An unavailable
service leaves the local store usable. A read-only service can supply
existing entries and receives no uploads. The identity returned by the
service and the endpoint path scope pending uploads. Selecting a different
destination leaves the old queue untouched.

On Linux you can set `storage.sealed-packs = true` in your Cargo home,
via `CARGO_STORAGE_SEALED_PACKS=true` or with `--config`. A service
advertising [sealed snapshot packs](storage-protocol.md#optional-sealed-snapshot-packs-on-linux)
can then transfer just the missing snapshot members and acknowledge
existing packs before upload. This also allows access to the endpoint
path with `.packs` appended. The option is off by default and older
services continue using ordinary staging.

### Storage timeouts

On a slower service you can extend the budget for one operation and the
time Cargo waits for initial lookups independently. For example, set these
values in `$CARGO_HOME/config.toml` if the service accepts two-second
requests.

```toml
[storage]
request-timeout-ms = 2000
prefetch-timeout-ms = 5000
```

`request-timeout-ms` accepts 1 to 5,000 milliseconds and defaults to 200.
It covers connection establishment, startup if needed, and request and
response I/O. `prefetch-timeout-ms` accepts 1 to 10,000 milliseconds and
defaults to 250. This deadline bounds the caller's initial wait across
requests. Within the remaining time, an idle scheduler can wait for an
executable, a busy scheduler can defer a native build script and a
library worker can wait for an incoming transfer as described above.
An artifact can require several requests. Longer waits can delay a local
build when a service is unavailable. Neither setting changes the publication
wait. Cargo accepts these settings only from the user, environment or
command line.

When Cargo cancels a prefetch, a foreground lookup runs out of time or
its last consumer finishes, Cargo can disconnect a speculative provider
read before the request deadline. After three stalled requests reach the
foreground deadline without a successful read, that worker stops prefetching.
Retiring a consumer does not count against this limit. A later connection
must still identify the same repository. Disconnecting a read does not
cancel publication, interrupt a blocking filesystem operation, stop the
provider or undo stored data.

### Waiting for build cache publication

By default Cargo makes a best effort to publish reusable results and leaves
pending uploads in the local store for a later invocation. Before discarding
a private Cargo home, use `--config storage.build-cache-wait=30` with
`-Zbuild-cache`, `-Zsource-cache` or both and a writable storage destination.
All builds in the command and the source worker share a 30-second
completion budget. Compilation time does not consume that budget.
A source-only command such as `cargo fetch -Zsource-cache` also honors
the setting. Cargo checks source publication before executing `cargo run`
programs. The setting accepts an integer from 1 to
300 seconds in user configuration, the environment or on the command line.
A project cannot request this wait.

Cargo reports an error if the local cache cannot be opened, the destination
is unavailable or read-only, uploads could not be queued, or delivery
still has pending work at the deadline. Failed transfers can leave work for another invocation. This
check covers queued build results and captured source snapshots for this
destination. Only eligible results are captured. A publication does not
guarantee retention or a future hit. When a source snapshot already exists,
Cargo checks the current index and reads and verifies its manifest and object
before skipping duplicate writes. Missing data can be uploaded again.

For daily use in a trusted environment, put both switches in a dedicated
Cargo home's `config.toml` and enable strict completion only for producers
that need it. For example, on nightly:

```toml
[unstable]
build-cache = true
source-cache = true

[storage]
dir = "/absolute/path/to/trusted/cache"
```

```console
$ cargo +nightly build --config storage.build-cache-wait=30
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-report
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --max-shared-storage-size=2GiB --dry-run
```

Inspect `pending_uploads` and the collection preview before removing
`--dry-run`. A [build cache report](#measuring-build-cache-effectiveness)
shows which work the consumer reused.

To retry queued uploads without building or collecting anything, select the
same destination and use the same Cargo home. This also works outside a
workspace.

```console
$ cargo +nightly clean gc -Zgc -Zshared-object-storage --storage-flush
```

This command waits up to 30 seconds by default. Set
`storage.build-cache-wait` to change the deadline. A service must be
writable and online. Offline and frozen commands never contact a service.
The command cannot be combined with `--dry-run`, collection limits or `--storage-report`.

### Named storage providers

You can name a provider in `$CARGO_HOME/config.toml`. Select it with
`storage.provider`, `CARGO_STORAGE_PROVIDER` or `--config`. Names use
lowercase ASCII letters, digits and hyphens. Merely defining a provider
does not enable it. Each provider needs either `dir` or `endpoint`.

```toml
[storage]
provider = "local"

[storage.providers.local]
endpoint = "/home/me/.cache/build-store/service.sock"
command = ["/home/me/bin/build-store", "serve"]

[storage.providers.files]
dir = "/home/me/.cache/shared-objects"
```

The optional `command` is an argument array. Its first element must be
an absolute executable path. Supply it only in Cargo home configuration
or with `--config`. Cargo checks where each argument came from. Project
configuration cannot choose a provider, authorize export or add arguments.
Cargo rejects storage settings from a command alias that supplies
`--config`. Use only a trusted executable and private paths outside the
source tree.
Cargo runs no shell and performs no executable discovery.

On Linux, Cargo can start the configured command when the socket is absent.
It creates the last directory component if needed. The directory must be
owned by the current user, accessible only to that user and free of symlink
components. Cargo serializes starts there. It leaves an existing endpoint
alone even if the service is unavailable or incompatible. Remove a stale
socket yourself after checking that the old service has stopped.

The program runs in the socket directory in a new session. Its environment
contains only `CARGO_STORAGE_ENDPOINT`. Standard streams point to the null
device. Cargo keeps no daemon logs. The kernel must support marking all
other descriptors close-on-exec with `close_range`. Otherwise startup
fails and the build continues locally. Other Unix platforms can connect to
a running service. They ignore the startup command.

The program should stay in the foreground and become ready for Connect
requests within the operation budget (200 ms by default). Cargo attempts to stop
a new process that fails readiness. A ready service can outlive Cargo and
manages its own lifetime. Use `CARGO_LOG=cargo::shared_storage=debug`
to inspect client failures, cancellation and shutdown counters.

## builtin-dependencies
* Tracking Issue: [rust-lang/cargo#16960](https://github.com/rust-lang/cargo/issues/16960)
- RFC: [rust-lang/rfcs#3875](https://rust-lang.github.io/rfcs/3875-build-std-explicit-dependencies.html)

Allows specifying dependencies on standard library crates, like so:

```toml
[dependencies]
std = { builtin = true, optional = true }
core = { builtin = true}
```

Specifying builtin dependencies explicitly pairs well with `-Zbuild-std` and is
also useful for `#[no_std]` crates. See the RFC for further details.

The Package ID specification can refer to builtin packages using the form
`builtin://.#<name>`. For example, `builtin://.#core` identifies the builtin
core package, distinguishing it from packages named "core" from other sources.

## term-graphics
* Tracking Issue: [rust-lang/rust#165164](https://github.com/rust-lang/rust/issues/165164)

The `-Z term-graphics` enables the `term.graphics` configuration option to
control whether Cargo and `rustc` use graphical decorations and source
snippets in their diagnostic output.
If the `-Z term-graphics` unstable flag is not enabled, then the
`term.term-graphics` configuration will be ignored.


### Added to Configuration

- Type: boolean
- Default: auto-detect
- Environment: `CARGO_TERM_GRAPHICS`

Controls the use of graphical decorations and source snippets in diagnostic
output. The output when this is `false`, was primarily designed to be usable by
users relying on Text-To-Speech and Braille displays.


# Stabilized and removed features

## Compile progress

The compile-progress feature has been stabilized in the 1.30 release.
Progress bars are now enabled by default.
See [`term.progress`](config.md#termprogresswhen) for more information about
controlling this feature.

## Edition

Specifying the `edition` in `Cargo.toml` has been stabilized in the 1.31 release.
See [the edition field](manifest.md#the-edition-field) for more information
about specifying this field.

## rename-dependency

Specifying renamed dependencies in `Cargo.toml` has been stabilized in the 1.31 release.
See [renaming dependencies](specifying-dependencies.md#renaming-dependencies-in-cargotoml)
for more information about renaming dependencies.

## Alternate Registries

Support for alternate registries has been stabilized in the 1.34 release.
See the [Registries chapter](registries.md) for more information about alternate registries.

## Offline Mode

The offline feature has been stabilized in the 1.36 release.
See the [`--offline` flag](../commands/cargo.md#option-cargo---offline) for
more information on using the offline mode.

## publish-lockfile

The `publish-lockfile` feature has been removed in the 1.37 release.
The `Cargo.lock` file is always included when a package is published if the
package contains a binary target. `cargo install` requires the `--locked` flag
to use the `Cargo.lock` file.
See [`cargo package`](../commands/cargo-package.md) and
[`cargo install`](../commands/cargo-install.md) for more information.

## default-run

The `default-run` feature has been stabilized in the 1.37 release.
See [the `default-run` field](manifest.md#the-default-run-field) for more
information about specifying the default target to run.

## cache-messages

Compiler message caching has been stabilized in the 1.40 release.
Compiler warnings are now cached by default and will be replayed automatically
when re-running Cargo.

## install-upgrade

The `install-upgrade` feature has been stabilized in the 1.41 release.
[`cargo install`] will now automatically upgrade packages if they appear to be
out-of-date. See the [`cargo install`] documentation for more information.

[`cargo install`]: ../commands/cargo-install.md

## Profile Overrides

Profile overrides have been stabilized in the 1.41 release.
See [Profile Overrides](profiles.md#overrides) for more information on using
overrides.

## Config Profiles

Specifying profiles in Cargo config files and environment variables has been
stabilized in the 1.43 release.
See the [config `[profile]` table](config.md#profile) for more information
about specifying [profiles](profiles.md) in config files.

## crate-versions

The `-Z crate-versions` flag has been stabilized in the 1.47 release.
The crate version is now automatically included in the
[`cargo doc`](../commands/cargo-doc.md) documentation sidebar.

## Features

The `-Z features` flag has been stabilized in the 1.51 release.
See [feature resolver version 2](features.md#feature-resolver-version-2)
for more information on using the new feature resolver.

## package-features

The `-Z package-features` flag has been stabilized in the 1.51 release.
See the [resolver version 2 command-line flags](features.md#resolver-version-2-command-line-flags)
for more information on using the features CLI options.

## Resolver

The `resolver` feature in `Cargo.toml` has been stabilized in the 1.51 release.
See the [resolver versions](resolver.md#resolver-versions) for more
information about specifying resolvers.

## extra-link-arg

The `extra-link-arg` feature to specify additional linker arguments in build
scripts has been stabilized in the 1.56 release. See the [build script
documentation](build-scripts.md#outputs-of-the-build-script) for more
information on specifying extra linker arguments.

## configurable-env

The `configurable-env` feature to specify environment variables in Cargo
configuration has been stabilized in the 1.56 release. See the [config
documentation](config.html#env) for more information about configuring
environment variables.

## rust-version

The `rust-version` field in `Cargo.toml` has been stabilized in the 1.56 release.
See the [rust-version field](manifest.html#the-rust-version-field) for more
information on using the `rust-version` field and the `--ignore-rust-version` option.

## patch-in-config

The `-Z patch-in-config` flag, and the corresponding support for
`[patch]` section in Cargo configuration files has been stabilized in
the 1.56 release. See the [patch field](config.html#patch) for more
information.

## edition 2021

The 2021 edition has been stabilized in the 1.56 release.
See the [`edition` field](manifest.md#the-edition-field) for more information on setting the edition.
See [`cargo fix --edition`](../commands/cargo-fix.md) and [The Edition Guide](../../edition-guide/index.html) for more information on migrating existing projects.


## Custom named profiles

Custom named profiles have been stabilized in the 1.57 release. See the
[profiles chapter](profiles.md#custom-profiles) for more information.

## Profile `strip` option

The profile `strip` option has been stabilized in the 1.59 release. See the
[profiles chapter](profiles.md#strip) for more information.

## Future incompat report

Support for generating a future-incompat report has been stabilized
in the 1.59 release. See the [future incompat report chapter](future-incompat-report.md)
for more information.

## Namespaced features

Namespaced features has been stabilized in the 1.60 release.
See the [Features chapter](features.md#optional-dependencies) for more information.

## Weak dependency features

Weak dependency features has been stabilized in the 1.60 release.
See the [Features chapter](features.md#dependency-features) for more information.

## timings

The `-Ztimings` option has been stabilized as `--timings` in the 1.60 release.
The timings output format option
(e.g., the `--timings=html` and the machine-readable `--timings=json` output)
has been removed in 1.94.0-nightly.

## config-cli

The `--config` CLI option has been stabilized in the 1.63 release. See
the [config documentation](config.html#command-line-overrides) for more
information.

## multitarget

The `-Z multitarget` option has been stabilized in the 1.64 release.
See [`build.target`](config.md#buildtarget) for more information about
setting the default [target platform tuples][target tuple].

## crate-type

The `--crate-type` flag for `cargo rustc` has been stabilized in the 1.64
release. See the [`cargo rustc` documentation](../commands/cargo-rustc.md)
for more information.


## Workspace Inheritance

Workspace Inheritance has been stabilized in the 1.64 release.
See [workspace.package](workspaces.md#the-package-table),
[workspace.dependencies](workspaces.md#the-dependencies-table),
and [inheriting-a-dependency-from-a-workspace](specifying-dependencies.md#inheriting-a-dependency-from-a-workspace)
for more information.

## terminal-width

The `-Z terminal-width` option has been stabilized in the 1.68 release.
The terminal width is always passed to the compiler when running from a
terminal where Cargo can automatically detect the width.

## sparse-registry

Sparse registry support has been stabilized in the 1.68 release.
See [Registry Protocols](registries.md#registry-protocols) for more information.

### `cargo logout`

The [`cargo logout`] command has been stabilized in the 1.70 release.

[target tuple]: ../appendix/glossary.md#target '"target" (glossary)'
[`cargo logout`]: ../commands/cargo-logout.md

## `doctest-in-workspace`

The `-Z doctest-in-workspace` option for `cargo test` has been stabilized and
enabled by default in the 1.72 release. See the
[`cargo test` documentation](../commands/cargo-test.md#working-directory-of-tests)
for more information about the working directory for compiling and running tests.

## keep-going

The `--keep-going` option has been stabilized in the 1.74 release. See the
[`--keep-going` flag](../commands/cargo-build.html#option-cargo-build---keep-going)
in `cargo build` as an example for more details.

## `[lints]`

[`[lints]`](manifest.html#the-lints-section) (enabled via `-Zlints`) has been stabilized in the 1.74 release.

## credential-process

The `-Z credential-process` feature has been stabilized in the 1.74 release.

See [Registry Authentication](registry-authentication.md) documentation for details.

## registry-auth

The `-Z registry-auth` feature has been stabilized in the 1.74 release with the additional
requirement that a credential-provider is configured.

See [Registry Authentication](registry-authentication.md) documentation for details.

## check-cfg

The `-Z check-cfg` feature has been stabilized in the 1.80 release by making it the
default behavior.

See the [build script documentation](build-scripts.md#rustc-check-cfg) for information
about specifying custom cfgs.

## Edition 2024

The 2024 edition has been stabilized in the 1.85 release.
See the [`edition` field](manifest.md#the-edition-field) for more information on setting the edition.
See [`cargo fix --edition`](../commands/cargo-fix.md) and [The Edition Guide](../../edition-guide/index.html) for more information on migrating existing projects.

## Automatic garbage collection

Support for automatically deleting old files was stabilized in Rust 1.88.
More information can be found in the [config chapter](config.md#cache).

## doctest-xcompile

Doctest cross-compiling is now unconditionally enabled starting in Rust 1.89. Running doctests with `cargo test` will now honor the `--target` flag.

## package-workspace

Multi-package publishing has been stabilized in Rust 1.90.0.

## build-dir

Support for `build.build-dir` was stabilized in the 1.91 release.
See the [config documentation](config.md#buildbuild-dir) for information about changing the build-dir

## Build-plan

The `--build-plan` argument for the `build` command has been removed in 1.93.0-nightly.
See <https://github.com/rust-lang/cargo/issues/7614> for the reason for its removal.

## config-include

Support for including extra configuration files via the `include` config key
has been stabilized in 1.93.0.
See the [`include` config documentation](config.md#include) for more.

## pubtime

The `pubtime` index field  has been stabilized in Rust 1.94.0.

## feature-metadata

* Tracking Issue: [#14157](https://github.com/rust-lang/cargo/issues/14157)
* RFC: [#3416](https://github.com/rust-lang/rfcs/blob/master/text/3416-feature-metadata.md)

This allows defining features with a metadata table.

```toml
cargo-features = ["feature-metadata"]

[package]
# ...

[features]
# same as `foo = []`
foo = { enables = [] }
```

The required `enables` field is equivalent to the array-of-strings syntax.

With `feature-metadata` enabled, `cargo metadata --format-version 1` includes a
`features_v2` field alongside the existing `features` field. It mirrors every
feature as an object with an `enables` array and other metadata fields:

```json
"features_v2": {
  "foo": { "enables": [] },
  "serde": {
    "enables": ["dep:serde"],
    "doc": "Enables support for serialization via serde."
  }
}
```

For other metadata fields, see the subsections below.

### feature-documentation

* Tracking Issue: [#17445](https://github.com/rust-lang/cargo/issues/17445)
* RFC: [#3485](https://github.com/rust-lang/rfcs/blob/master/text/3485-feature-documentation.md)

This adds a `doc` field to the feature table,
which provides documentation for the feature.

```toml
cargo-features = ["feature-metadata"]

[package]
# ...

[features.serde]
enables = []
doc = "Enables support for serialization and deserialization via serde."
```

The documentation can be consumed and displayed by tools.
It can be a multi-line TOML string, contain multiple paragraphs, and use Markdown markup,
similarly to Rust doc comments.
Tools may only display the first paragraph in some contexts, which should therefore be
relatively short and make sense without the rest of the description.

## lockfile-path

Support for `resolver.lockfile-path` config field has been stabilized in Rust 1.97.0.

## warnings

The `build.warnings` config field has been stabilized in Rust 1.97.

## update-breaking

The `cargo update -Zunstable-options --breaking` flag has been removed in 1.99-nightly.
See <https://github.com/rust-lang/cargo/pull/17333> for the reason for its removal.

## build-dir-new-layout

The new build-dir filesystem layout was stabilized in the 1.100.0 release.

## `[lints.cargo]`

Cargo's linting system and the `[lints.cargo]` table have been stabilized in Rust 1.100.
See the [lints chapter](lints.md) and [the lints section](manifest.md#the-lints-section)
for information about configuring Cargo lints.

## min-publish-age

Minimum publish-age configuration for dependency resolution was stabilized in Rust 1.100.
See the [minimum publish-age configuration](config.md#registryglobal-min-publish-age)
and [resolver behavior](resolver.md#publish-age) for more information.

## asymmetric-token

The `-Z asymmetric-token` flag and `cargo:paseto` credential provider have been removed in 1.100-nightly.
See <https://github.com/rust-lang/cargo/pull/17333> for the reason for its removal.

## trim-paths

The `trim-paths` profile option was stabilized in Rust 1.101.
See the [`trim-paths` profile setting](profiles.md#trim-paths)
for more information.

## mem-stats

Reporting peak memory usage in `--timings` HTML output was stabilized in Rust 1.102.
See [the timings doc](timings.md#reading-the-graphs) for more information.
