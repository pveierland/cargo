# Build cache benchmarks

[Open the report](https://pveierland.github.io/cargo/) ·
[Run the workflow](https://github.com/pveierland/cargo/actions/workflows/benchmarks.yml) ·
[Download the archive](https://pveierland.github.io/cargo/history.json)

How long until a developer in a new worktree can build a project and see
their first change? A fast restore can leave the compiler with extra work
on that edit. We measure both steps separately and together.

## What runs

| Tier | When | Workloads | Comparisons |
| --- | --- | --- | --- |
| Quick | Pull requests to `master`, pushes to `master`, manual | ripgrep and omp-diff tests, Forge stress with 2 and 4 workers, path-sensitive generator, repeated checks | Upstream Cargo, Casita, Casita with virtual paths |
| Weekly | Sunday 03:17 UTC, manual | Quick plus 8 workers, just and Helix dev builds, cold ripgrep, just and Helix release builds, ripgrep workspace check | Core configurations, shared target, sccache, Kache, Trucker, Mr Boxington, Mitts, Forge and Whizzler |
| Weekly command reuse | Same weekly run | Build then check and check then build on a regex client and ripgrep, plus build then compile tests on ripgrep | Weekly tools except the duplicate shared target |
| Weekly large builds | Same weekly run | Cargo and rust-analyzer dev builds | The three core configurations |

Quick runs three rounds. Weekly runs five, reduced to three on release,
Helix, Cargo, rust-analyzer and ripgrep command reuse. Each project and scenario gets a separate
Ubuntu x86-64 runner. Tools run serially on that runner in rotating order.
Only the stress workload launches simultaneous builds.

[Whizzler](https://whizzle.io/whizzler/benchmarks) inspired the two test
workloads. We use the [Forge generator](https://github.com/0xtlt/forge/blob/408956e10c7b52de88b873b952448246f7a2daa5/bench/bench.py)
and a fixed lockfile for [its worktree stress case](https://forge.prismsdk.dev/).
Our mutations make changes observable in the resulting programs. The
hardware, flags, checkout sequence and verification differ from the
published results. The comparisons in this report all use local pairs.

### Measuring reuse across commands

The [regex client](regex-client) has five locked registry dependencies
and no build scripts. Ripgrep adds workspace libraries and generated inputs.
Each order starts with its own empty target and tool home. All six commands
in one order use the same checkout, target directory and binary selection.
Each command uses its normal profile. Compiling tests can introduce extra
dependencies or different features.
Preparation fetches locked dependencies for every target in these scenarios.
This lets tools that resolve the entire lockfile run offline on Linux.
The runner checks the project revision and each archive against the lockfile
and requires extracted sources before timing, including for prebuilt inputs
supplied with `--input`.
The other scenarios retain their original Linux-only fetch. A tool that
requests packages for other platforms can fail offline in those jobs.
Upstream Cargo already shares its target across the commands here.

| Phase | Build then check | Check then build | Build then compile tests (ripgrep only) |
| --- | --- | --- | --- |
| Cold | `build` | `check` | `build` |
| Switch | `check` | `build` | `test --no-run` |
| Revisit unchanged source | `check` | `check` | `build` |
| Edit the binary source once | `check` | `check` | `test --no-run` |
| Build the same edit | `build` | `build` | `build` |
| Repeat without editing | `build` | `build` | `build` |

The headline adds the first two wall times **within each round**.
A slower cold command can make the switch look faster. Inspect each
phase and its CPU time to see where the work went. Disk measurements
show the total after each of the first two commands. The raw samples
record the wall and CPU time between these commands separately under
`between_commands`. Validation and disk accounting can warm files or
give background services time to finish. The pair excludes this gap.
Starting positions rotate across the field. The two build/check orders use opposite
tool positions in corresponding rounds.

All six commands use `--locked --bin NAME --message-format=json`.
The worker counts Cargo's artifact events and the subset marked fresh.
It also records the binary's own freshness. Different tools can report
different artifact sets. An installation from a cache can appear as a non-fresh artifact without
running rustc. JSON parsing and verification happen outside the timer.
The worker checks the exact file reported for the binary, runs the program
after every build and rejects a fresh root on the edited check. For the
build/check pairs, a deliberate compiler error must fail a final untimed
check with the expected diagnostic.

The ripgrep build/test sequence selects the test harness from Cargo's
binary event with the test profile. Outside timing, the worker lists tests
and runs a pinned unit test. After the edit it requires exactly one new
test, runs it and verifies the same tag in the ordinary program. Some tools
also build the program when compiling tests. The worker checks both reported
products in that case, records the program's freshness separately and
rejects duplicates within either profile. Each edited product must be
non-fresh the first time it appears. The remaining test list must agree with
upstream Cargo. Finally a `#[cfg(test)]` compiler error must permit an
ordinary build and produce the expected diagnostic when compiling tests.

### Measuring virtual paths

Every project runs both Casita configurations against the same fork binary,
provider and dev path trimming. The virtual configuration adds
`-Zvirtual-paths`. Each configuration starts with its own empty storage.
The two [local fixtures](fixtures.py) run in both tiers without weekly peers.
The report records the SHA-256 of their generator and each lockfile.

* **Path-sensitive generator** writes the manifest directory and schema
  into a file in `OUT_DIR`. The program embeds that file. After each build
  the worker checks the exact checkout path or `/cargo/source`, the schema
  value and an independent library result. It edits the schema twice and
  verifies that reverting restores the original output.
* **Repeated library checks** measures the leaf of a chain of 12 local libraries.
  After checking in two worktrees, each round reports the mean cost of five
  unchanged checks in the second tree. The raw data retains each wall time.
  Two additional configurations compare plain graph replay with
  `--reuse-check` on the same exported graph. Export time is reported
  separately. These two commands use the local fork without a provider or
  profile overrides. They share the same CPU quota and enable receipt
  diagnostics. Each verified command must record on an empty target and
  hit on every unchanged check. A fallback fails the trial.

### Trial isolation

The [Nix environment](environment.nix) pins the compiler and build tools.
Preparation fetches the project and its dependencies with network access.
Each tool in each round then runs in a fresh `systemd-run` service with
its own filesystem root, private network and CPU quota. Only `/work` and
`/tmp` hold writable build data. The Nix store, benchmark code, prepared
inputs and tool binaries are mounted read-only.

Before each scenario the runner uses the pinned Bubblewrap inside an
identical service to require user, PID and mount namespaces and a working
`/cargo/source` mount. Systemd mounts procfs so Bubblewrap can set up the
user ID mapping. Failure stops the job.

On GitHub-hosted Ubuntu runners that restrict unprivileged user namespaces,
[the CI launcher](hosted.sh) loads a temporary AppArmor profile for the
exact Bubblewrap executable in the Nix store. It removes the profile on
exit. The host-wide restriction stays enabled and the worker runs as the
runner user. Local invocations of `run.py` leave AppArmor policy alone.

All phases of a trial share the same service, so a cache daemon started
by a cold build stays available for the next checkout. systemd stops the
entire cgroup at the end of the trial or after 30 minutes. The
worker checks the network interfaces and CPU quota before timing starts.

### CI build caches

Both tiers reuse the pinned upstream Cargo and Casita binaries. Changing
the flake, its lockfile, the benchmark environment or the build script
invalidates both caches. The Casita key also includes the launcher.
Weekly peer downloads happen separately on every weekly run.

The fork always builds from the checkout. CI caches the registry index,
crate archives and compiled dependencies by build recipe, Cargo configuration,
workspace manifests and lockfile. It checks the binary's embedded commit
against the workflow SHA and removes workspace outputs before saving.
Measurement jobs receive only the packaged tools. Each trial still starts
with empty output directories and tool caches.

## Reading a run

1. **Cold** starts with a private home, empty targets and empty tool caches.
   The source and locked dependencies are available locally. The OS page
   cache is left alone. First use includes service startup.
2. **Concurrent** stress builds start together. Each worker changes the
   engine banner differently and reverts it. A shared target can overwrite
   other workers' outputs, so it skips divergent phases.
3. **New worktree** uses a different detached Git worktree of the same
   revision and an empty target, retaining the tool home and prior targets.
   The explicit shared-target comparison points every checkout at one target.
4. **First edit**, **second edit**, **revert** and **no change** run there.
   The release scenario stops after cold. Check measures cold, new worktree
   and no change.

Wall time spans invocation through exit, including the last worker in a
concurrent build. Checkout creation, editing, verification and disk scans
run outside the timer. CPU time comes from the trial service's cgroup v2
and includes background services. Disk is allocated bytes under the tool
home and targets at the cold and new-worktree checkpoints. One traversal counts hard links
once. Compression, reflinks, asynchronous writes and files elsewhere can
affect the relationship to physical storage.

The sidebar shows wall-time speedups for physical Casita against upstream
Cargo. For **New worktree + first edit**,
we add both measurements within each round before taking the median.
The release and workspace check scenarios use the cold build. Repeated
library checks use **No change**.

Use **Compare** to choose the pair for the phase chart and run history.
Select **Casita vs Virtual** to isolate the effect of the layout. Select a
phase to see every tool. Each dot represents one round and the vertical
line marks the median. Tools appear in alphabetical order by default.
Select a column heading to sort by name, median or ratio. Select it again
to reverse the order. **Every round** follows the same order and lists the
measurements and the linearly interpolated 25th and 75th percentiles.

Ratios are medians of the per-round first / second measurements. A value
above 1× favors the second configuration. The table of all tools always
uses upstream Cargo as its baseline. Absolute savings use paired differences.
Small differences on hosted runners can be noise. Inspect individual
rounds and runner details before drawing conclusions across runs.

### Checks and limitations

We run the produced executable directly so a second Cargo invocation
cannot repair stale output. Tests check the listing, a selected test and
an edit-specific test. CLI builds check version output and edit markers.
Stress checks the banner and digest, release ripgrep a search result.
The workspace check verifies successful completion and metadata presence.
The report compares observable outputs with upstream Cargo for that round.
A wrong result or failed build excludes the tool's series from ratios.
A core failure, incomplete matrix or incorrect trial order blocks publication.
Each job must record its Nix environment, rustc, project lockfile digest,
core tool versions and versions for peers with successful trials. A peer
that failed every trial may lack a version. Across jobs, the environment,
compiler and reported tool versions must agree. Each project must have one
lockfile digest and its command reuse jobs must agree on the archive count.

The separate timestamp probe edits a test without changing the file size
or mtime, then reverts it. The selected test must pass, fail and pass.
The table shows passes over attempts. Both Casita layouts must pass this
probe on ripgrep and omp-diff. On Linux, the fork's build cache tracks
inode change times for local sources like ripgrep. The omp-diff project
enables checksum freshness in its checked-in configuration.

Each measurement job validates its own artifact before publication.
A completed probe that misses an edit leaves peer timings eligible.
If a probe build fails or the worker cannot locate the test executable,
the trial remains excluded. The raw artifact retains completed timings
and records the probe error in `preserved_mtime_error`. An output mismatch
against Cargo in the original workload clears the tool's timings for
that round.

We build both Cargos with the same pinned nightly and flags. Casita uses
the revision from `flake.lock` and stable Rust for its own build. The
fork uses the Nix launcher with dev path trimming and no supplied host link ID.
The launcher enables native link observation. Cargo can then reuse linked
outputs when it can verify the driver, linker and other native inputs.
Before timing, CI checks native links and requires the fork to record and
reuse a binary check receipt in a separate Cargo home. To run the same
checks with the built tools, use
`python3 ci/benchmarks/check_links.py --tools /path/to/tools`
in the benchmark environment. Add `--system` for a system manager.
All tools use dev debug level zero on Helix, Cargo and rust-analyzer to
fit the runner. Project settings otherwise remain in effect. Forge and
Whizzler use their own drivers and strict backend settings. After verifying
release checksums we point dynamically linked executables at the Nix loader
and libraries. The compiler plugins remain unchanged. Wrapper tools
retain their default incremental behavior. These compare complete setups,
so a difference can reflect more than cache reuse.

After timing, both Casita configurations build in another clean checkout
with logging, except for cold-only release builds. We check the layout,
require a writable provider and require at least one restored compilation.
Restoring only a build-script run is insufficient. The omp-diff timestamp
probe exercises a locally compiled test executable. The installation check
can pass with a restored dependency. Cargo integration tests cover checksum
freshness after restoring a workspace library.
The raw file includes decision counts and reasons. Installations include
local Cargo storage and do not establish how many bytes came from Casita.
See [the matrix](suite.py), [tool pins](peers.sh) and [worker](worker.py).

## Running locally

Use Linux x86-64 with Nix flakes, systemd and cgroup v2. The default
runner uses the current user's systemd manager and needs unprivileged
user namespaces and a delegated CPU controller. On GitHub-hosted Ubuntu
runners, `--system` uses `sudo -n systemd-run` to launch each worker under
the invoking user's UID and GID. Use that option locally only on a host
where you have the corresponding permissions.

From a clean checkout, choose a scratch filesystem with room for Rust
builds. The Nix environment and tool builds can be reused across scenarios.

```sh
suite="$PWD/ci/benchmarks"
scratch="$PWD/.work/build-cache-benchmarks/scratch/local"
mkdir -p -m 700 "$scratch"
nix build --no-write-lock-file .#benchmark-env -o "$scratch/env"

cd "$scratch"
export TMPDIR="$scratch"
env/bin/bench bash "$suite/build.sh"
env/bin/bench python3 "$suite/run.py" quick ripgrep worktree
env/bin/bench python3 "$suite/run.py" quick omp-diff worktree
env/bin/bench python3 "$suite/run.py" quick worktree-stress 2
env/bin/bench python3 "$suite/run.py" quick worktree-stress 4
env/bin/bench python3 "$suite/run.py" quick path-generator worktree
env/bin/bench python3 "$suite/run.py" quick repeat-check repeat
env/bin/bench python3 "$suite/report.py" quick
```

Open `site/index.html` directly. The report embeds the measurements and
scripts. It loads IBM Plex Sans from Google Fonts and falls back to the
system font offline.

To check a completed job without rendering the report, run
`env/bin/bench python3 "$suite/report.py" quick --validate-job samples/ripgrep-worktree.json`.
The validator checks the workflow SHA, run ID, trial order, required metadata
and measurements. Collection also checks consistency across jobs.
It leaves the sample file untouched. Archived runs retain their original
results even if they lack the evidence required for new runs.

For a smoke test, use `--rounds 1` with a different `--output` directory.
For weekly, run `env/bin/bench bash "$suite/peers.sh"` from the scratch
directory first. `env/bin/bench python3 "$suite/suite.py" weekly` lists
the matrix. Keep one tool installation and benchmark environment throughout
a local run. If you rebuild a tool partway through, you may need to repeat
the earlier scenarios. Run the ripgrep transition separately with
`env/bin/bench python3 "$suite/run.py" weekly ripgrep build-test`.
Keep each tier's samples in its own directory.
`env/bin/bench python3 -m unittest discover -s "$suite"` runs the fast checks.

## Publishing

Enable Actions on the fork and choose **GitHub Actions** under **Settings →
Pages → Build and deployment → Source**. Restrict the `github-pages`
environment to `master`. Run quick and weekly manually once to populate
both views. Other branches and pull requests only produce artifacts.

The [workflow](../../.github/workflows/benchmarks.yml) serializes publishers.
It loads the prior Pages archive, keeps ten runs per tier and replaces a
rerun by its run ID. A missing archive (HTTP 404) starts a new history.
Other download errors stop deployment. The report artifact includes the
archive for recovery. Use `--history previous.json` to merge a saved archive
when rendering locally. The README embeds the latest quick `summary.svg`
at a fixed URL, falling back to weekly until quick runs. Both show ripgrep,
omp-diff and four-worker stress on a common time axis. The bars show median
wall times for a new worktree plus its first edit. The speedups use paired
rounds. GitHub's image proxy may cache the previous version briefly.
