//! Diagnostic and scheduling hints only. These prefix digests never authorize a hit
//! and are never included in a manifest, index, upload or history event.
//! Direct mapping bounds storage to 4096 small records. A collision or
//! missing record can lose a specific explanation or allow duplicate work.

use super::super::analysis::MacroMove;
use super::*;
use std::io::Write as _;

const COMPONENTS_FILE: &str = ".rustc-components-v1";
const RECORD_LIMIT: u64 = 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Components {
    pub(super) compiler: ContentHash,
    pub(super) dependencies: ContentHash,
    pub(super) arguments: ContentHash,
    pub(super) linker: ContentHash,
    pub(super) environment: ContentHash,
    pub(super) sources: ContentHash,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    request: ContentHash,
    components: Components,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<WorkspaceValues>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_build: Option<ContentHash>,
}

/// Keep the names and path bytes out of the local component file. A
/// difference in the environment prefix alone cannot identify a setting.
/// Require the same ordered set of names and suffixes on both commands.
#[derive(Serialize, Deserialize)]
struct WorkspaceValues {
    settings: ContentHash,
    location: ContentHash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relocated: Option<ContentHash>,
}

pub(super) fn may_move(recipe: &Recipe) -> bool {
    !recipe.cache.relative_environment.is_empty()
        && !recipe.dependencies.macros().is_empty()
        && recipe.cache.virtual_paths.is_none()
}

impl WorkspaceValues {
    fn collect(
        recipe: &Recipe,
        cmd: &ProcessBuilder,
        request: ContentHash,
        mut visit: impl FnMut(&str),
    ) -> Option<Self> {
        let cache = &recipe.cache;
        if !may_move(recipe) {
            return None;
        }
        let mut hash = KeyHasher::new("cargo-macro-workspace-settings-v1");
        // No digest should identify a path or a set of settings
        // across candidates. Compare using the earlier request for both.
        hash.hash_field("request", b"", request);
        let mut found = false;
        let mut relocated = None;
        for name in &cache.relative_environment {
            if !valid_env_name(name) || name.len() > 256 {
                continue;
            }
            let Some(value) = cmd.get_env(name) else {
                continue;
            };
            let Some(suffix) = recipe.workspace_suffix(name, &value) else {
                continue;
            };
            // The scheduler sees all the settings before the worker knows
            // which libraries match. Include them all in the first digest.
            hash.field(name, suffix);
            // Omit relocated variables from the report. Compare that subset
            // separately so a stale or partial claim cannot hide a move.
            if recipe.approved_workspace_env(name, &value).is_some() {
                let approved = relocated.get_or_insert_with(|| {
                    let mut approved = KeyHasher::new("cargo-macro-workspace-relocated-v1");
                    approved.hash_field("request", b"", request);
                    approved
                });
                approved.field(name, suffix);
                continue;
            }
            visit(name);
            found = true;
        }
        if !found {
            return None;
        }
        let settings = hash.checkpoint();
        hash.field("workspace", recipe.workspace.as_os_str().as_encoded_bytes());
        Some(Self {
            settings,
            location: hash.finish_hash(),
            relocated: relocated.map(KeyHasher::finish_hash),
        })
    }

    fn moved_to(&self, current: &Self) -> bool {
        self.settings == current.settings && self.location != current.location
    }
}

impl Record {
    /// The earlier result compared at least one root exactly, even when
    /// other settings were allowed to move. No library reads on the queue.
    pub(super) fn moved_for_lease(&self, recipe: &Recipe, cmd: &ProcessBuilder) -> bool {
        self.workspace.as_ref().is_some_and(|earlier| {
            WorkspaceValues::collect(recipe, cmd, self.request, |_| {})
                .is_some_and(|now| earlier.moved_to(&now))
        })
    }

    /// Both requests ended with the build directory. Their final hashes
    /// differ, but the entire prefix (including local registry identity)
    /// is the same. Neither these hints nor macro visibility prove which
    /// code observed a path.
    pub(super) fn build_move(
        &self,
        request: &Request,
        before_build: Option<ContentHash>,
    ) -> Option<MacroMove> {
        (self.before_build? == before_build?).then(|| request.macro_move(Vec::new()))
    }

    pub(super) fn workspace_move(
        &self,
        request: &Request,
        cmd: &ProcessBuilder,
    ) -> Option<MacroMove> {
        let recipe = &request.recipe;
        let earlier = self.workspace.as_ref()?;
        let mut variables = Vec::new();
        let now = WorkspaceValues::collect(recipe, cmd, self.request, |name| {
            variables.push(name.to_owned());
        })?;
        (earlier.moved_to(&now) && earlier.relocated == now.relocated)
            .then(|| request.macro_move(variables))
    }
}

impl Request {
    fn macro_move(&self, variables: Vec<String>) -> MacroMove {
        let macros = self.recipe.dependencies.macros();
        MacroMove {
            variables,
            macros: macros.names(),
            macro_inputs: macros.inventory(&self.dependencies.macro_inputs),
        }
    }
}

fn slot(store: &Store, request: ContentHash) -> PathBuf {
    store
        .layout
        .root
        .join(COMPONENTS_FILE)
        .join(&request.to_hex().as_str()[..3])
}

impl Components {
    pub(super) fn remember(
        &self,
        recipe: &Recipe,
        cmd: &ProcessBuilder,
        request: ContentHash,
        before_build: Option<ContentHash>,
    ) -> CargoResult<()> {
        let store = &recipe.cache.store;
        let path = slot(store, request);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        super::super::check_directory(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        let record = Record {
            request,
            components: *self,
            workspace: WorkspaceValues::collect(recipe, cmd, request, |_| {}),
            before_build,
        };
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.persist(path)?;
        Ok(())
    }

    pub(super) fn previous(store: &Store, request: ContentHash) -> Option<Record> {
        let bytes = super::super::read_limited(&slot(store, request), RECORD_LIMIT).ok()?;
        let record: Record = serde_json::from_slice(&bytes).ok()?;
        (record.request == request).then_some(record)
    }

    pub(super) fn mismatch(&self, record: &Record) -> Miss {
        let previous = record.components;
        if self.compiler != previous.compiler {
            Miss::ToolchainMismatch
        } else if self.dependencies != previous.dependencies {
            Miss::DependencyMismatch
        } else if self.arguments != previous.arguments {
            Miss::ArgumentMismatch
        } else if self.linker != previous.linker {
            Miss::LinkerMismatch
        } else if self.environment != previous.environment {
            Miss::EnvironmentMismatch
        } else if self.sources != previous.sources {
            Miss::SourceMismatch
        } else {
            Miss::GeneratedPathMismatch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_evidence_is_bounded_and_optional() {
        let hash = ContentHash::of_bytes(b"observation");
        let record = Record {
            request: hash,
            components: Components {
                compiler: hash,
                dependencies: hash,
                arguments: hash,
                linker: hash,
                environment: hash,
                sources: hash,
            },
            workspace: Some(WorkspaceValues {
                settings: hash,
                location: hash,
                relocated: Some(hash),
            }),
            before_build: Some(hash),
        };
        let bytes = serde_json::to_vec(&record).unwrap();
        assert!(bytes.len() as u64 <= RECORD_LIMIT);
        let decoded: Record = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.before_build, Some(hash));

        let mut legacy = serde_json::to_value(record).unwrap();
        for name in ["before_build", "workspace"] {
            legacy.as_object_mut().unwrap().remove(name).unwrap();
            let old: Record = serde_json::from_value(legacy.clone()).unwrap();
            assert!(old.before_build.is_none());
            assert_eq!(old.workspace.is_none(), name == "workspace");
        }
    }
}
