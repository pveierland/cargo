//! Diagnostic evidence only. These prefix digests never authorize a hit
//! and are never included in a manifest, index, upload or history event.
//! Direct mapping bounds storage to 4096 small records. A collision or
//! missing record merely loses the more specific explanation.

use super::*;
use std::io::Write as _;

const COMPONENTS_FILE: &str = ".rustc-components-v1";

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
}

/// Keep the names and path bytes out of the local component file. A
/// difference in the environment prefix alone cannot identify a setting.
/// Require the same ordered set of names and suffixes on both commands.
#[derive(Serialize, Deserialize)]
struct WorkspaceValues {
    settings: ContentHash,
    location: ContentHash,
}

impl WorkspaceValues {
    fn collect(
        recipe: &Recipe,
        cmd: &ProcessBuilder,
        request: ContentHash,
        mut visit: impl FnMut(&str),
    ) -> Option<Self> {
        let cache = &recipe.cache;
        if cache.relative_environment.is_empty()
            || recipe.dependencies.macros().is_empty()
            || cache.virtual_paths.is_some()
        {
            return None;
        }
        let mut hash = KeyHasher::new("cargo-macro-workspace-settings-v1");
        // Neither digest should identify a path or a set of settings
        // across candidates. Compare using the earlier request for both.
        hash.hash_field("request", b"", request);
        let mut found = false;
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
            // A partial or stale declaration leaves this variable exact.
            // Only omit settings the verified libraries actually relocate.
            if recipe.approved_workspace_env(name, &value).is_some() {
                continue;
            }
            visit(name);
            hash.field(name, suffix);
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
        })
    }

    fn moved_to(&self, current: &Self) -> bool {
        self.settings == current.settings && self.location != current.location
    }
}

impl Record {
    pub(super) fn workspace_moved(
        &self,
        recipe: &Recipe,
        cmd: &ProcessBuilder,
        visit: impl FnMut(&str),
    ) -> bool {
        self.workspace.as_ref().is_some_and(|earlier| {
            WorkspaceValues::collect(recipe, cmd, self.request, visit)
                .is_some_and(|now| earlier.moved_to(&now))
        })
    }

    pub(super) fn workspace_move(
        &self,
        recipe: &Recipe,
        cmd: &ProcessBuilder,
    ) -> Option<super::super::analysis::WorkspaceMove> {
        let mut variables = Vec::new();
        self.workspace_moved(recipe, cmd, |name| variables.push(name.to_owned()))
            .then(|| super::super::analysis::WorkspaceMove {
                variables,
                macros: recipe.dependencies.macros().names(),
            })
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
            workspace: if store.observer.is_some() {
                WorkspaceValues::collect(recipe, cmd, request, |_| {})
            } else {
                None
            },
        };
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.persist(path)?;
        Ok(())
    }

    pub(super) fn previous(store: &Store, request: ContentHash) -> Option<Record> {
        let bytes = super::super::read_limited(&slot(store, request), 1024).ok()?;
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
