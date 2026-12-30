//! Find the environment variables that a macro or a script can read.
//!
//! The user can select the variables that they see. Cargo then compares all of
//! them. In the open environment, declarations supplement the names Cargo finds.
//!
//! Reading a variable needs no system call, so observing the compiler cannot
//! reveal it. The library of a macro does contain every name that its source
//! spells out. Add the values of these variables to the request.
//!
//! Macro consumers also compare configured variables and, with virtual
//! output mapping enabled, the output variables. Other computed names and
//! enumeration can escape the file search. An unrelated text match only
//! adds a condition.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aho_corasick::AhoCorasick;
use cargo_util::collections::HashMap;
use cargo_util::{ProcessBuilder, paths};

use super::immutable::ImmutableRoots;
use super::relocation::{Relocation, Role};
use super::{BuildEnvironment, ContentHash, KeyHasher, Recipe, Recipient, UnitCache};
use crate::util::hash_u64;

const TRACKED_ENV: &str = "tracked-env-v1";
const CONFIGURED_MACRO_INPUTS: &str = "configured-macro-inputs-v1";
const CONFIGURED_VALUE: &str = "configured-value-v1";

/// Variables that the compiler reads without listing them in dep-info.
pub(crate) const COMPILER_ENVIRONMENT: [&str; 10] = [
    "RUSTC_BOOTSTRAP",
    "SOURCE_DATE_EPOCH",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "DEVELOPER_DIR",
    "RUSTC_FORCE_UNSTABLE",
];

/// Variables that describe the terminal or the shell of the user.
pub(super) const SESSION: [&str; 12] = [
    "COLORTERM",
    "COLUMNS",
    "LINES",
    "OLDPWD",
    "PWD",
    "SHLVL",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "TERM",
    "WINDOWID",
    "_",
];

/// Variables that the standard library reads, so every program contains their
/// names. They only affect panics and the size of a stack.
pub(crate) const STANDARD_LIBRARY: [&str; 3] =
    ["RUST_BACKTRACE", "RUST_LIB_BACKTRACE", "RUST_MIN_STACK"];

/// The standard library also contains this name. The variable selects the
/// programs that a build script starts, and a program can use its text.
pub(crate) const SEARCH_PATH: &str = "PATH";

/// Variables that name the directory for temporary files. A shell can have a
/// directory of its own. Observation covers the files in it.
pub(crate) const TEMPORARY_DIRECTORY: [&str; 4] = ["TEMP", "TEMPDIR", "TMP", "TMPDIR"];

impl BuildEnvironment {
    /// Keep results that rely on a guess away from builds that do not guess.
    pub(super) fn hash_kind(&self, hash: &mut KeyHasher) {
        if self.is_closed() {
            hash.str_field("environment", "closed");
        }
    }

    pub(super) fn hash_script_policy(&self, hash: &mut KeyHasher) {
        if self.script_disable_io_uring() {
            hash.str_field("io_uring_setup", "ENOSYS");
        }
    }

    /// Return the inherited variables with values that can matter to a
    /// program.
    pub(super) fn relevant(&self, recipient: Recipient) -> impl Iterator<Item = &str> {
        self.variables(recipient).keys_str().filter(|name| {
            let is_session = !self.is_closed() && SESSION.contains(name);
            !name.is_empty()
                && !is_session
                && !STANDARD_LIBRARY.contains(name)
                && !TEMPORARY_DIRECTORY.contains(name)
                // Observation covers what programs load through this path.
                && *name != paths::dylib_path_envvar()
        })
    }

    /// Effective caller inputs, including the absence of a declared variable.
    /// The config map already accounts for `[env]` and its `force` setting.
    fn tracked_inputs<'a>(
        &'a self,
        configured: &'a HashMap<String, OsString>,
    ) -> impl Iterator<Item = (&'a str, Option<&'a OsStr>)> {
        let inherited = self.variables(Recipient::Compiler);
        self.tracked().iter().map(move |name| {
            let value = configured
                .get(name)
                .map(OsString::as_os_str)
                .or_else(|| inherited.get_env_os(name));
            (name.as_str(), value)
        })
    }

    /// Identify selected inputs for local freshness. Without a selection
    /// an open environment contributes nothing to the fingerprint.
    pub(crate) fn identify(
        &self,
        recipient: Recipient,
        configured: &HashMap<String, OsString>,
    ) -> Option<u64> {
        if !self.is_closed() {
            return (!self.tracked().is_empty()).then(|| {
                let inputs: Vec<_> = self.tracked_inputs(configured).collect();
                hash_u64(("open-tracked-v1", inputs))
            });
        }
        let inherited = self.variables(recipient);
        let names: BTreeSet<_> = (self.relevant(recipient))
            // A local result has no record of what its programs loaded.
            .chain([paths::dylib_path_envvar()])
            .chain(configured.keys().map(String::as_str))
            .collect();
        let variables: Vec<_> = (names.into_iter())
            .map(|name| {
                let value = (configured.get(name).map(OsString::as_os_str))
                    .or_else(|| inherited.get_env_os(name));
                (name, value)
            })
            .collect();
        if recipient == Recipient::BuildScript && self.script_disable_io_uring() {
            return Some(hash_u64(("io_uring_setup=ENOSYS", variables)));
        }
        Some(hash_u64(variables))
    }
}

impl UnitCache {
    /// The scheduler does not have the final command yet. Separate callers
    /// that cannot share a result even if the command overrides their inputs.
    pub(super) fn hash_tracked_for_lease(&self, hash: &mut KeyHasher) {
        for (name, input) in self.environment.tracked_inputs(&self.configured) {
            hash.str_field(TRACKED_ENV, name);
            match input {
                Some(value) => hash.field("present", value.as_encoded_bytes()),
                None => hash.field("absent", b""),
            }
        }
    }

    /// A trusted generator can skip building its prerequisites. They can see
    /// the caller's input even when the final command overrides or removes it.
    /// Bind both values verbatim, without path relocation.
    pub(super) fn hash_tracked(&self, hash: &mut KeyHasher, cmd: &ProcessBuilder) {
        for (name, input) in self.environment.tracked_inputs(&self.configured) {
            hash.str_field(TRACKED_ENV, name);
            for value in [input, cmd.get_env(name).as_deref()] {
                match value {
                    Some(value) => hash.field("present", value.as_encoded_bytes()),
                    None => hash.field("absent", b""),
                }
            }
        }
    }
}

/// Names searched for in libraries during this build.
#[derive(Default)]
pub(super) struct Mentions {
    libraries: Mutex<BTreeMap<LibraryKey, Arc<Mutex<Library>>>>,
}

#[derive(PartialOrd, Ord, PartialEq, Eq)]
enum LibraryKey {
    Digest(ContentHash),
    Immutable(PathBuf),
}

#[derive(Default)]
struct Library {
    mentioned: BTreeSet<OsString>,
    absent: BTreeSet<OsString>,
}

/// How a library reads environment variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reader {
    /// Only the panic handler of the standard library reads any.
    Panics,
    /// The library can read any variable.
    General,
}

impl Reader {
    const GETENV: &str = "3std3sys3env4unix6getenv";
    const CALLS: [&str; 3] = [
        // The end of the name with each of the two manglings.
        "3std3sys3env4unix6getenv\0",
        "3std3sys3env4unix6getenv17h",
        "3std3env7vars_os",
    ];

    /// Search for symbols in the same bounded pass as variable names.
    /// Both kinds of patterns use the same digest-keyed byte search.
    fn patterns(names: &BTreeSet<OsString>) -> BTreeSet<OsString> {
        let mut patterns = names.clone();
        patterns.insert(Self::GETENV.into());
        patterns.extend(Self::CALLS.map(OsString::from));
        patterns
    }

    /// Linkers drop the general functions of the standard library if nothing
    /// calls them. Their symbols remain, unless the library is stripped. Code
    /// that calls the C library itself goes unnoticed.
    fn of(found: &BTreeSet<OsString>) -> Self {
        let has = |name: &str| found.contains(OsStr::new(name));
        if has(Self::GETENV) && !Self::CALLS.into_iter().any(has) {
            Self::Panics
        } else {
            Self::General
        }
    }
}

impl Mentions {
    /// The script's recorded inputs already cover immutable tools by location.
    /// Scan the canonical file, without also hashing it just to share this
    /// search across scripts. A mutable alias may point elsewhere next time.
    pub(super) fn find_program(
        &self,
        path: &Path,
        names: &BTreeSet<OsString>,
        immutable: &ImmutableRoots,
        _storage: &Path,
        digest: impl FnOnce() -> Option<ContentHash>,
    ) -> Option<BTreeSet<OsString>> {
        if let Some(target) = immutable.resolve(path) {
            if !target.is_file() {
                return None;
            }
            let key = LibraryKey::Immutable(target.clone());
            let found = self.search(key, names, |unknown| {
                let file = std::fs::File::open(&target).ok()?;
                #[cfg(target_os = "linux")]
                return super::program_mentions::scan(&target, file, unknown, immutable, _storage);
                #[cfg(not(target_os = "linux"))]
                find_mentions(file, unknown)
            })?;
            return (immutable.resolve(path)? == target).then_some(found);
        }
        self.find(path, digest()?, names)
    }

    /// Return the `names` that occur in a library with the given digest.
    pub(super) fn find(
        &self,
        path: &Path,
        digest: ContentHash,
        names: &BTreeSet<OsString>,
    ) -> Option<BTreeSet<OsString>> {
        self.search(LibraryKey::Digest(digest), names, |unknown| {
            find_mentions(std::fs::File::open(path).ok()?, unknown)
        })
    }

    fn search(
        &self,
        key: LibraryKey,
        names: &BTreeSet<OsString>,
        scan: impl FnOnce(&[OsString]) -> Option<Vec<Mention>>,
    ) -> Option<BTreeSet<OsString>> {
        let library = self.library(key);
        // Another consumer of the same library waits instead of repeating
        // the search.
        let mut library = library.lock().unwrap();
        let unknown: Vec<_> = names
            .iter()
            .filter(|name| !library.mentioned.contains(*name) && !library.absent.contains(*name))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            let found = scan(&unknown)?;
            for (name, mention) in unknown.into_iter().zip(found) {
                match mention {
                    Mention::Present => library.mentioned.insert(name),
                    Mention::Absent => library.absent.insert(name),
                };
            }
        }
        Some(names & &library.mentioned)
    }

    fn library(&self, key: LibraryKey) -> Arc<Mutex<Library>> {
        let mut libraries = self.libraries.lock().unwrap();
        libraries.entry(key).or_default().clone()
    }
}

#[derive(Clone, Copy)]
pub(super) enum Mention {
    Present,
    Absent,
}

const SEARCH_BLOCK: usize = 256 * 1024;

/// A negative prefix search rules out all long names. Keep short names
/// separate so a common two-byte name cannot trigger a full scan.
struct Prefilter<'a> {
    short: Vec<(usize, memchr::memmem::Finder<'a>)>,
    packed: Vec<aho_corasick::packed::Searcher>,
}

impl<'a> Prefilter<'a> {
    fn new(names: &'a [OsString]) -> Option<Self> {
        if names.len() < 4 {
            return None;
        }
        let mut short = Vec::new();
        let mut prefixes = BTreeSet::new();
        for (index, name) in names.iter().enumerate() {
            let bytes = name.as_encoded_bytes();
            if bytes.len() < 4 {
                if short.len() == 8 {
                    return None;
                }
                short.push((index, memchr::memmem::Finder::new(bytes)));
            } else {
                // Related variables and alternate symbol manglings often
                // share a prefix. Only exact checks can establish presence.
                prefixes.insert(&bytes[..bytes.len().min(8)]);
                if prefixes.len() > 4 * 64 {
                    return None;
                }
            }
        }
        // Teddy accepts at most 64 patterns. Bound the number of passes,
        // falling back to the exact search if any group is unsupported.
        let prefixes: Vec<_> = prefixes.into_iter().collect();
        let packed = prefixes
            .chunks(64)
            .map(aho_corasick::packed::Searcher::new)
            .collect::<Option<_>>()?;
        Some(Self { short, packed })
    }
}

/// A packed search for three-byte strings can rule out large stretches of
/// compiler libraries more cheaply than searching for the longer prefixes.
/// Cover every long name with at least one such string, anywhere in the name.
fn compact_filter(names: &[OsString]) -> Option<aho_corasick::packed::Searcher> {
    let mut long: Vec<_> = names
        .iter()
        .map(|name| name.as_encoded_bytes())
        .filter(|name| name.len() >= 4)
        .collect();
    // Shorter names often occur inside longer ones.
    long.sort_unstable_by_key(|name| name.len());
    let mut fragments: Vec<&[u8]> = Vec::new();
    for name in long {
        if name.windows(3).any(|window| fragments.contains(&window)) {
            continue;
        }
        // Avoid repeated false positives in Teddy. Its slim variant has
        // eight buckets and groups equal low nibbles in the same bucket.
        if fragments.len() == 8
            || fragments
                .iter()
                .any(|fragment| fragment.iter().zip(name).all(|(a, b)| (a ^ b) & 0xf == 0))
        {
            return None;
        }
        fragments.push(&name[..3]);
    }
    aho_corasick::packed::Searcher::new(fragments)
}

/// Compiler libraries can be hundreds of MiB. Search one block at a time,
/// retaining enough of the previous block to cover a name spanning both.
/// Return no evidence if a read fails, even after earlier matches.
pub(super) fn find_mentions(
    mut file: impl std::io::Read,
    names: &[OsString],
) -> Option<Vec<Mention>> {
    use std::io::Read as _;

    let overlap = names.iter().map(|name| name.len()).max()?.saturating_sub(1);
    let block = SEARCH_BLOCK.max(overlap);
    let compact = OnceCell::new();
    let patterns = || names.iter().map(|name| name.as_encoded_bytes());
    let prefilter = Prefilter::new(names);
    // Only existence matters. For small environments independent vectorized
    // substring searches are faster than a state machine over every byte.
    // Bound the number of passes when the environment is large.
    let mut finders = Vec::new();
    let mut automaton = if names.len() <= 32 {
        finders.extend(patterns().map(memchr::memmem::Finder::new));
        None
    } else if names.len() <= 64
        && overlap < 256
        && prefilter
            .as_ref()
            .is_some_and(|filter| filter.packed.len() == 1)
    {
        // A single packed searcher gives us the leftmost possible start.
        // For at most 64 names of up to 256 bytes, try checking isolated
        // starts directly before paying to build the automaton.
        None
    } else {
        Some(AhoCorasick::new(patterns()).ok()?)
    };
    let mut found = vec![Mention::Absent; names.len()];
    let mut bytes = Vec::with_capacity(block + overlap);
    loop {
        let n = file
            .by_ref()
            .take(block as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if let Some(filter) = &prefilter {
            for (index, finder) in &filter.short {
                if matches!(found[*index], Mention::Absent) && finder.find(&bytes).is_some() {
                    found[*index] = Mention::Present;
                }
            }
        }
        // Confirm sparse hits in small windows. Cover starts at the end of
        // each window and keep the overlap at most as large as the stride.
        let stride = if prefilter.is_some() {
            (4 * 1024).max(overlap)
        } else {
            bytes.len().max(1)
        };
        let packed = prefilter.as_ref().map(|filter| filter.packed.as_slice());
        // Allow one direct check per ordinary window in a full block.
        let mut checks_left = SEARCH_BLOCK / stride;
        let mut close_hits = 0;
        let mut start = 0;
        while start < bytes.len().max(1) {
            if let Some([searcher]) = packed {
                // Try the cheaper filter once per full block. A fragment
                // may lie inside a name, so back up by the full overlap
                // before resuming the ordinary prefix search.
                if start == 0
                    && n == block
                    && names.len() <= 32
                    && overlap < 256
                    && let Some(filter) = compact.get_or_init(|| compact_filter(names))
                {
                    let Some(hit) = filter.find(&bytes) else {
                        break;
                    };
                    start = hit.start().saturating_sub(overlap);
                }
                // Packed search returns the leftmost prefix. All long names
                // require one, and we checked short names above. Skip only
                // earlier starts, leaving the hit and any overlaps to the
                // exact search. Exhausting this block still requires reading
                // the rest of the file.
                let Some(hit) = searcher.find(&bytes[start..]) else {
                    break;
                };
                start += hit.start();
                if automaton.is_none() && finders.is_empty() {
                    // Also switch early if five consecutive searches each
                    // advance at most a cache line, even in a sparse block.
                    close_hits = if hit.start() < 64 { close_hits + 1 } else { 0 };
                    if checks_left > 0 && close_hits <= 4 {
                        checks_left -= 1;
                        // Several names can match at the same start. The
                        // next match can start just one byte later. Short
                        // names were already checked across the whole block.
                        for (name, mention) in names.iter().zip(&mut found) {
                            if name.len() >= 4
                                && matches!(mention, Mention::Absent)
                                && bytes[start..].starts_with(name.as_encoded_bytes())
                            {
                                *mention = Mention::Present;
                            }
                        }
                        start += 1;
                        continue;
                    }
                    // Include this hit in the first ordinary window and
                    // keep the automaton for the rest of the file.
                    automaton = Some(AhoCorasick::new(patterns()).ok()?);
                }
            }
            let bytes = &bytes[start..bytes.len().min(start + stride + overlap)];
            start += stride;
            if let Some(searchers) = packed
                && searchers.len() != 1
                && !searchers
                    .iter()
                    .any(|searcher| searcher.find(bytes).is_some())
            {
                continue;
            }
            if let Some(automaton) = &automaton {
                // A name can be part of a longer one.
                for occurrence in automaton.try_find_overlapping_iter(bytes).ok()? {
                    found[occurrence.pattern().as_usize()] = Mention::Present;
                }
            } else {
                for (finder, mention) in finders.iter().zip(&mut found) {
                    if matches!(mention, Mention::Absent) && finder.find(bytes).is_some() {
                        *mention = Mention::Present;
                    }
                }
            }
        }
        if n < block {
            return Some(found);
        }
        bytes.drain(..bytes.len() - overlap);
    }
}

impl Recipe {
    /// Only observed immutable linkers can treat path-valued project
    /// settings as locations. Keep a closed environment and all procedural
    /// macro consumers on the exact comparisons they requested.
    fn can_relocate_link_environment(&self) -> bool {
        self.observes_link()
            && self.cache.virtual_paths.is_none()
            && !self.cache.environment.is_closed()
            && !self.cache.relative_environment.is_empty()
            && self.dependencies.macros().is_empty()
            && self.cwd == self.package
            && !self.package.starts_with(&self.workspace)
    }

    /// Add the variables that can affect the macros or the linker of this
    /// compilation. Report whether a variable actually named the
    /// invoking workspace, which then needs an additional artifact scan.
    pub(super) fn hash_visible_environment(
        &self,
        hash: &mut KeyHasher,
        cmd: &ProcessBuilder,
    ) -> Option<bool> {
        let mut relocated_workspace = false;
        let can_relocate = self.can_relocate_link_environment();
        if self.runs_programs() {
            self.cache.environment.hash_kind(hash);
            self.cache.hash_tracked(hash, cmd);
        }
        if !self.dependencies.macros().is_empty() {
            // Older requests could omit a configured variable whose name
            // was computed. Exclude these even after the setting is removed.
            hash.field(CONFIGURED_MACRO_INPUTS, b"");
        }
        if self.independent_of_build_dir() {
            // Keep these candidates separate even in the original worktree.
            hash.field("macro-independent-of-build-dir-v1", b"");
        }
        let locations = OnceCell::new();
        for name in self.compared_environment(cmd)? {
            // The name can be set for Cargo and removed for the compiler.
            let Some(value) = cmd.get_env(name.to_str()?) else {
                continue;
            };
            hash.field("macro-env", name.as_encoded_bytes());
            // rustc's env! reads also have to match byte for byte in dep-info.
            // Only the invoking workspace root can move. A subdirectory, an
            // inherited override or a literal setting retains its spelling.
            if can_relocate && let Some(suffix) = self.workspace_suffix(name.to_str()?, &value) {
                hash.field("relative-link-workspace-v3", suffix);
                relocated_workspace = true;
                continue;
            }
            if let Some(suffix) = self.approved_workspace_env(name.to_str()?, &value) {
                hash.field("macro-independent-of-workspace-env-v1", suffix);
                relocated_workspace = true;
                continue;
            }
            if let Some(logical) = self.virtual_output(cmd, name.to_str()?, &value) {
                hash.field("virtual-output-v2", logical.as_os_str().as_encoded_bytes());
                continue;
            }
            // Macros can derive output from the spelling of even a relative
            // [env] setting or Cargo's active-output guard. Compare the
            // final value, including any rustc-env override.
            if !self.dependencies.macros().is_empty()
                && self.cache.macro_environment.contains(name.to_str()?)
            {
                hash.field(CONFIGURED_VALUE, value.as_encoded_bytes());
                continue;
            }
            if name == SEARCH_PATH || !cmd.get_envs().contains_key(name.to_str()?) {
                let locations = locations.get_or_init(|| {
                    Relocation::new([
                        (Role::Package, self.package.clone()),
                        (Role::Build, self.build.clone()),
                        (Role::Workspace, self.cwd.clone()),
                    ])
                });
                hash.field(
                    "inherited",
                    &locations.generalize(value.as_encoded_bytes())?,
                );
                continue;
            }
            let (root, value) = self.relocate(&value);
            hash.field(root, value);
        }
        Some(relocated_workspace)
    }

    /// Only Cargo's selected output roots may move. Keep arbitrary values,
    /// aliases, configured settings and environments visible to macros exact.
    /// rustc's env! still records the original value in dep-info and the
    /// physical output paths are scanned before publication.
    pub(super) fn virtual_output(
        &self,
        cmd: &ProcessBuilder,
        name: &str,
        value: &OsStr,
    ) -> Option<&Path> {
        let layout = self.cache.virtual_paths.as_ref()?;
        let logical = match name {
            "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" => layout.target(),
            "CARGO_BUILD_BUILD_DIR" => layout.build(),
            _ => return None,
        };
        (self.observes_link()
            && self.dependencies.macros().is_empty()
            && !self.cache.environment.is_closed()
            && !self.cache.configured.contains_key(name)
            // An explicit command override can come from rustc-env. Its
            // bytes belong to the script even when they equal a host path.
            && !cmd.get_envs().contains_key(name)
            && value == layout.host(logical).as_os_str())
        .then_some(logical)
    }

    /// Whether macros or a linker can read variables during this compilation.
    pub(super) fn runs_programs(&self) -> bool {
        self.product.is_linked() || !self.dependencies.macros().is_empty()
    }

    /// Return the names of variables that have to be the same for a result to
    /// be valid.
    pub(super) fn compared_environment(&self, cmd: &ProcessBuilder) -> Option<BTreeSet<OsString>> {
        let macros = self.dependencies.macros();
        let environment = &self.cache.environment;
        let mut compared = BTreeSet::new();
        if (environment.is_closed() && self.runs_programs()) || self.observes_link() {
            // The result can depend on anything that is visible. The request
            // already contains what Cargo itself derives from the package.
            let configured = self.cache.configured.keys().map(String::as_str);
            compared.extend(
                environment
                    .relevant(Recipient::Compiler)
                    .chain(configured)
                    .map(OsString::from),
            );
        }
        if macros.is_empty() {
            return Some(compared);
        }
        // A macro can also assemble the name of a configured variable
        // at runtime. Do not require its name to occur in the library.
        compared.extend(self.cache.macro_environment.iter().map(OsString::from));
        let digest = |path: &Path| {
            let storage = &self.cache.store.layout.root;
            self.cache.artifacts.digest(path, storage)
        };
        let names: BTreeSet<_> = (environment.relevant(Recipient::Compiler))
            .chain(cmd.get_envs().keys().map(String::as_str))
            // Cargo sets the library search path.
            .filter(|name| *name != SEARCH_PATH && *name != paths::dylib_path_envvar())
            .map(OsString::from)
            .filter(|name| !compared.contains(name))
            .collect();
        let patterns = Reader::patterns(&names);
        for path in macros.libraries() {
            let found = self.cache.mentions.find(path, digest(path)?, &patterns)?;
            // A valid variable name can also occur among the symbol probes.
            compared.extend(found.intersection(&names).cloned());
            if Reader::of(&found) == Reader::General {
                compared.insert(SEARCH_PATH.into());
            }
        }
        Some(compared)
    }

    /// Cargo describes locations of this worktree in variables such as
    /// `CARGO_MANIFEST_DIR`. Observation covers the files found through them,
    /// and publication rejects outputs that contain them.
    fn relocate<'a>(&self, value: &'a OsStr) -> (&'static str, &'a [u8]) {
        let bytes = value.as_encoded_bytes();
        for (name, root) in [
            ("build", &self.build),
            ("package", &self.package),
            ("workspace", &self.cwd),
        ] {
            // Linker-only requests compare filesystem locations. Procedural
            // macros can observe separators and "." components, so preserve
            // the raw suffix there. CONFIGURED_MACRO_INPUTS separates those
            // requests from records produced before this distinction.
            if self.dependencies.macros().is_empty() {
                if let Ok(relative) = Path::new(value).strip_prefix(root) {
                    return (name, relative.as_os_str().as_encoded_bytes());
                }
            } else if let Some(suffix) = environment_suffix(bytes, root) {
                return (name, suffix);
            }
        }
        ("value", bytes)
    }
}

fn environment_suffix<'a>(value: &'a [u8], root: &Path) -> Option<&'a [u8]> {
    let separator = std::path::MAIN_SEPARATOR_STR.as_bytes();
    let mut prefix = root.as_os_str().as_encoded_bytes();
    // The selected directory itself can have a trailing separator.
    // Trim only the prefix, preserving every separator in the value.
    while let Some(rest) = prefix.strip_suffix(separator) {
        prefix = rest;
    }
    if prefix.is_empty() {
        return None;
    }
    let suffix = value.strip_prefix(prefix)?;
    (suffix.is_empty() || suffix.starts_with(separator)).then_some(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn environment_root_preserves_suffix_spelling() {
        for root in ["/target", "/target/", "/target//"] {
            let root = Path::new(root);
            for tail in ["", "/", "/.", "//debug/out", "/./debug/out", "/debug/out"] {
                let value = format!("/target{tail}");
                assert_eq!(
                    environment_suffix(value.as_bytes(), root),
                    Some(tail.as_bytes())
                );
            }
            assert_eq!(environment_suffix(b"/target2/debug", root), None);
        }
        assert_eq!(environment_suffix(b"/unrelated", Path::new("/")), None);
    }

    #[test]
    fn readers() {
        let of = |symbols: &str| {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), symbols).unwrap();
            let digest = ContentHash::of_bytes(symbols.as_bytes());
            let patterns = Reader::patterns(&BTreeSet::new());
            let found = Mentions::default()
                .find(file.path(), digest, &patterns)
                .unwrap();
            Reader::of(&found)
        };
        let panics = "_RNCNvNtNtNtCs1_3std3sys3env4unix6getenv0B9_\0";
        let general = "_RNvNtNtNtCs1_3std3sys3env4unix6getenv\0";
        assert_eq!(of(panics), Reader::Panics);
        assert_eq!(of(&format!("{general}{panics}")), Reader::General);
        assert_eq!(
            of(&format!("{panics}_RNvNtCs1_3std3env7vars_os\0")),
            Reader::General
        );
        assert_eq!(
            of("_ZN3std3sys3env4unix6getenv28_$u7b$$u7b$closure$u7d$$u7d$17h01E\0"),
            Reader::Panics
        );
        assert_eq!(
            of("_ZN3std3sys3env4unix6getenv17h0123456789abcdefE\0"),
            Reader::General
        );
        // Nothing is known about a library without symbols.
        assert_eq!(of(""), Reader::General);
    }

    #[test]
    fn macro_probes_and_names_match_whole_file_search_at_prefilter_limits() {
        for count in [0, 16, 28, 29, 32, 33, 40, 60, 61, 64, 95, 128, 270] {
            for short in [false, true] {
                // Include two different names with the same prefix and
                // one overlapping a probe. The rest use distinct prefixes.
                let names: BTreeSet<OsString> = [
                    if short { "CC" } else { "CARGO_HOME" },
                    "CARGO_PKG_NAME",
                    "CARGO_PKG_VERSION",
                    "3std3sys3env4unix6getenv17",
                ]
                .into_iter()
                .map(OsString::from)
                .chain((0..).map(|n| OsString::from(format!("KEY_{n:04}_ABSENT"))))
                .take(count)
                .collect();
                let patterns: Vec<_> = Reader::patterns(&names).into_iter().collect();
                for suffix in ["0B9_", "17h123", "\0", "0B9_3std3env7vars_os"] {
                    let mut bytes = vec![0; 4096 - 4];
                    bytes.extend_from_slice(b"CARGO_PKG_NAME");
                    bytes.resize(8192 - 6, 0);
                    bytes.extend_from_slice(b"3std3sys3env4unix6getenv");
                    bytes.extend_from_slice(suffix.as_bytes());
                    bytes.resize(16384, 0);
                    bytes.extend_from_slice(b"CC");
                    let has = |name: &[u8]| memchr::memmem::find(&bytes, name).is_some();
                    let expected: BTreeSet<_> = patterns
                        .iter()
                        .filter(|name| has(name.as_encoded_bytes()))
                        .cloned()
                        .collect();
                    let found = find_mentions(bytes.as_slice(), &patterns).unwrap();
                    let actual = patterns
                        .iter()
                        .zip(found)
                        .filter(|(_, state)| matches!(state, Mention::Present))
                        .map(|(name, _)| name.clone())
                        .collect::<BTreeSet<_>>();
                    assert_eq!(actual, expected, "{count} {short} {suffix:?}");
                    let reader = if suffix == "0B9_" {
                        Reader::Panics
                    } else {
                        Reader::General
                    };
                    assert_eq!(Reader::of(&actual), reader, "{count} {short} {suffix:?}");
                }
            }
        }
    }

    #[test]
    fn macro_symbols_crossing_blocks_remain_distinct_from_variable_names() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![0; SEARCH_BLOCK - Reader::GETENV.len()];
        bytes.extend_from_slice(b"3std3sys3env4unix6getenv17h0123\0CARGO_PKG_NAME\0");
        let digest = ContentHash::of_bytes(&bytes);
        std::fs::write(file.path(), bytes).unwrap();
        let mentions = Mentions::default();
        let mut names = BTreeSet::from([OsString::from("CARGO_PKG_NAME")]);
        for count in [0, 16, 40, 64] {
            names.extend((0..count).map(|i| OsString::from(format!("ABSENT_{i}"))));
            let patterns = Reader::patterns(&names);
            let found = Mentions::default()
                .find(file.path(), digest, &patterns)
                .unwrap();
            assert_eq!(Reader::of(&found), Reader::General);
            assert_eq!(
                &found & &names,
                BTreeSet::from([OsString::from("CARGO_PKG_NAME")])
            );
        }
        // Adding the probes to a partial search must still read the library.
        mentions.find(file.path(), digest, &names).unwrap();
        let patterns = Reader::patterns(&names);
        let found = mentions.find(file.path(), digest, &patterns).unwrap();
        std::fs::remove_file(file.path()).unwrap();
        names.insert(Reader::GETENV.into());
        let again = mentions
            .find(file.path(), digest, &Reader::patterns(&names))
            .unwrap();
        assert_eq!(again, found);
        assert_eq!(Reader::of(&again), Reader::General);
        assert_eq!(
            &again & &names,
            BTreeSet::from([Reader::GETENV.into(), "CARGO_PKG_NAME".into()])
        );
    }

    #[test]
    fn overlapping_names_in_small_and_large_environments() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![0; SEARCH_BLOCK - 4];
        bytes.extend_from_slice(b"PREFIX_10\xff");
        bytes.resize(2 * SEARCH_BLOCK - 8, 0);
        bytes.extend_from_slice(b"PREFIX_20");
        std::fs::write(file.path(), &bytes).unwrap();
        for count in [32, 33, 64, 65] {
            let names = (0..count)
                .map(|n| OsString::from(format!("PREFIX_{n}")))
                .collect();
            let digest = ContentHash::of_bytes(&bytes);
            let found = Mentions::default()
                .find(file.path(), digest, &names)
                .unwrap();
            let expected = ["PREFIX_1", "PREFIX_10", "PREFIX_2", "PREFIX_20"];
            assert_eq!(found, expected.into_iter().map(OsString::from).collect());
        }
    }

    #[test]
    fn interior_fragments_preserve_all_name_matches() {
        let names = [
            "CC",
            "HOME",
            "HOMELY",
            "XDG_CACHE_HOME",
            "CACHE_HOME",
            "_HOME",
            "XDG_CACHE_HOME",
            "ABSENT",
            "END_MARKER",
        ]
        .map(OsString::from);
        // Only a short name matches in the first block. The first HOM
        // fragment falls inside several names spanning the block boundary.
        let mut bytes = vec![0; SEARCH_BLOCK - 9];
        bytes[..2].copy_from_slice(b"CC");
        bytes.extend_from_slice(b"XDG_CACHE_HOME");
        bytes.resize(2 * SEARCH_BLOCK, 0);
        bytes.extend_from_slice(&b"HOM!".repeat(SEARCH_BLOCK / 4));
        bytes.extend_from_slice(b"HOME\0END_MARKER\0END_MARKER");
        bytes.resize(4 * SEARCH_BLOCK, 0);
        let found = find_mentions(bytes.as_slice(), &names).unwrap();
        for (name, result) in names.iter().zip(found) {
            assert_eq!(
                matches!(result, Mention::Present),
                memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn sparse_blocks_match_whole_file_search() {
        let mut bytes = vec![0; 2 * SEARCH_BLOCK - 3];
        bytes.extend_from_slice(b"ALPHA_1\0BRAVO_2\0");
        bytes.resize(3 * SEARCH_BLOCK - 1, 0);
        bytes.extend_from_slice(b"CHARLIE_3");
        for count in [7, 8, 16, 32, 33, 64, 65] {
            let mut names: Vec<_> = ["ALPHA", "ALPHA_1", "BRAVO_2", "CHARLIE_3"]
                .into_iter()
                .map(OsString::from)
                .collect();
            names.extend((4..count).map(|i| OsString::from(format!("KEY_{i}"))));
            let found = find_mentions(bytes.as_slice(), &names).unwrap();
            for (name, result) in names.iter().zip(found) {
                assert_eq!(
                    matches!(result, Mention::Present),
                    memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some(),
                    "{count} {name:?}"
                );
            }
        }
    }

    #[test]
    fn sparse_prefixes_preserve_overlapping_starts_at_shifted_windows() {
        for stride in [4096, 8192] {
            let mut bytes = vec![0; 137];
            bytes[..2].copy_from_slice(b"CC");
            bytes.extend_from_slice(b"ABCDEFGH");
            bytes.resize(137 + stride - 1, 0);
            bytes.extend_from_slice(b"WINDOW");
            bytes.resize(bytes.len() + stride, b'X');
            // The longer name starts during WINDOW and ends beyond the
            // overlap of the first confirmation window.
            for count in [6, 33] {
                let mut names: Vec<OsString> = ["CC", "CDEF", "ABCDEFGH", "WINDOW", "ABSENT"]
                    .into_iter()
                    .map(OsString::from)
                    .collect();
                names.push(format!("INDOW{}", "X".repeat(stride - 4)).into());
                names.extend((6..count).map(|i| OsString::from(format!("KEY_{i}"))));
                let found = find_mentions(bytes.as_slice(), &names).unwrap();
                for (name, result) in names.iter().zip(found) {
                    assert_eq!(
                        matches!(result, Mention::Present),
                        memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some(),
                        "{stride} {count} {name:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn overlapping_mentions_at_the_switch_to_window_search() {
        let mut names: Vec<_> = ["PREFIX_A", "PREFIX_AB", "REFIX_AB", "AB", "NEGATIVE_LONG"]
            .into_iter()
            .map(OsString::from)
            .collect();
        names.extend((names.len()..33).map(|i| OsString::from(format!("ABSENT_{i}"))));
        // A false prefix counts as a hit. Put the overlapping matches
        // before and at both the close-hit and per-block limits.
        for (hits, spacing) in [(0, 8), (3, 8), (4, 8), (63, 256), (64, 256)] {
            let mut bytes = Vec::new();
            for _ in 0..hits {
                bytes.extend_from_slice(b"NEGATIVE");
                bytes.resize(bytes.len() + spacing - 8, 0);
            }
            bytes.extend_from_slice(b"PREFIX_AB");
            let found = find_mentions(bytes.as_slice(), &names).unwrap();
            for (name, result) in names.iter().zip(found) {
                assert_eq!(
                    matches!(result, Mention::Present),
                    memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some(),
                    "{hits} {name:?}"
                );
            }
        }
    }

    #[test]
    fn short_names_use_bounded_searches() {
        // Only the short name matches. A tiny haystack would bypass SIMD
        // even on targets with a packed searcher.
        let mut bytes = vec![0; SEARCH_BLOCK];
        bytes[100..103].copy_from_slice(b"CCC");
        for count in [16, 33, 64] {
            for short in ["", "C", "CC", "CCC"] {
                let mut names: Vec<_> = (1..count)
                    .map(|i| OsString::from(format!("PREFIX_{i}")))
                    .collect();
                names.push(short.into());
                let found = find_mentions(bytes.as_slice(), &names).unwrap();
                for (name, result) in names.iter().zip(found) {
                    assert_eq!(
                        matches!(result, Mention::Present),
                        memchr::memmem::find(&bytes, name.as_encoded_bytes()).is_some(),
                        "{count} {name:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn read_failure_discards_partial_matches() {
        use std::io::{self, Read};

        struct Fails;
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }

        let bytes = vec![b'A'; SEARCH_BLOCK];
        let file = bytes.as_slice().chain(Fails);
        assert!(find_mentions(file, &[OsString::from("A")]).is_none());
        let names = ["AA", "BCDE", "CDEF", "DEFG"].map(OsString::from);
        assert!(find_mentions(bytes.as_slice().chain(Fails), &names).is_none());

        // Even after every name matched at isolated starts, a later read
        // error must discard the entire result.
        let names: Vec<_> = (0..33)
            .map(|i| OsString::from(format!("NAME_{i:02}")))
            .collect();
        let mut data = vec![0; SEARCH_BLOCK];
        for (chunk, name) in data.chunks_mut(256).zip(&names) {
            chunk[..name.len()].copy_from_slice(name.as_encoded_bytes());
        }
        assert!(find_mentions(data.as_slice().chain(Fails), &names).is_none());
    }

    #[test]
    fn mentioned_names() {
        let file = tempfile::NamedTempFile::new().unwrap();
        // Literals follow each other without a separator.
        std::fs::write(file.path(), b"\0LIMITEDOTHERsettings/limit\0").unwrap();
        let mentions = Mentions::default();
        let find = |names: &[&str]| {
            let names = names.iter().map(OsString::from).collect();
            let digest = ContentHash::of_bytes(b"library");
            mentions.find(file.path(), digest, &names).unwrap()
        };
        let expected = |names: &[&str]| names.iter().map(OsString::from).collect();
        assert_eq!(
            find(&["LIMIT", "LIMITED", "limit", "Limit"]),
            expected(&["LIMIT", "LIMITED", "limit"])
        );
        // The library is only read again for names it was not searched for.
        std::fs::remove_file(file.path()).unwrap();
        assert_eq!(find(&["LIMIT", "Limit"]), expected(&["LIMIT"]));
        let new = BTreeSet::from([OsString::from("NEW")]);
        let digest = ContentHash::of_bytes(b"library");
        assert!(mentions.find(file.path(), digest, &new).is_none());
    }
}
