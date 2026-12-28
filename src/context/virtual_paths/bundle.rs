//! Optional source graph v3. The vendor directory is a regular read-only
//! input. Tools and SDKs are local requirements, never publication roots.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use cargo_util::paths;
use cargo_util_schemas::core::SourceKind;
use cargo_util_schemas::lockfile::TomlLockfile;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

use super::{Role, VirtualPaths, inputs};
use crate::shared_storage::keys::ContentHash;
use crate::shared_storage::{snapshot, tier};
use crate::util::Rustc;
use crate::workspace::Workspace;
use crate::{CargoResult, GlobalContext, ops};

pub(super) const VENDOR: &str = "cargo-vendor";
type Requirements = BTreeMap<String, ContentHash>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bundle {
    lock: Lock,
    tools: Requirements,
    sdks: Requirements,
    pub vendor: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Lock {
    digest: ContentHash,
    packages: BTreeMap<String, Pin>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum Pin {
    Registry(String),
    Git(String),
}

impl Lock {
    fn read(workspace: &Path) -> CargoResult<Self> {
        let path = workspace.join("Cargo.lock");
        ensure!(
            path.symlink_metadata()?.is_file(),
            "expected a regular Cargo.lock"
        );
        let text = fs::read_to_string(path)?;
        let lock: TomlLockfile = toml::from_str(&text)?;
        let mut packages = BTreeMap::new();
        for package in lock.package.into_iter().flatten() {
            let Some(source) = package.source else {
                continue;
            };
            let url = source.url();
            ensure!(
                url.password().is_none()
                    && (url.username().is_empty()
                        || (matches!(source.kind(), SourceKind::Git(_))
                            && url.scheme() == "ssh"
                            && url.username() == "git"))
                    && (url.query().is_none()
                        || (matches!(source.kind(), SourceKind::Git(_))
                            && url
                                .query_pairs()
                                .all(|(k, _)| matches!(k.as_ref(), "branch" | "rev" | "tag")))),
                "bundle source URLs must not include credentials or custom query parameters"
            );
            let pin = match source.kind() {
                SourceKind::Git(_) => {
                    let revision = url.fragment().context("missing locked Git revision")?;
                    ensure!(
                        matches!(revision.len(), 40 | 64)
                            && revision.bytes().all(|b| b.is_ascii_hexdigit()),
                        "invalid locked Git revision"
                    );
                    Pin::Git(revision.to_owned())
                }
                SourceKind::Registry | SourceKind::SparseRegistry => {
                    let checksum = package
                        .checksum
                        .context("missing locked registry checksum")?;
                    ensure!(
                        checksum.len() == 64 && checksum.bytes().all(|b| b.is_ascii_hexdigit()),
                        "invalid locked registry checksum"
                    );
                    Pin::Registry(checksum)
                }
                _ => anyhow::bail!("unsupported bundle source kind"),
            };
            let key = format!("{}-{}", package.name, package.version);
            ensure!(
                packages.insert(key, pin).is_none(),
                "duplicate bundled package version"
            );
        }
        Ok(Self {
            digest: ContentHash::of_bytes(text.as_bytes()),
            packages,
        })
    }
}

impl Bundle {
    pub(super) fn capture(ws: &Workspace<'_>, sdks: &[String], temp: &Path) -> CargoResult<Self> {
        let gctx = ws.gctx();
        ensure!(
            ws.lock_root().as_path_unlocked() == ws.root(),
            "bundles require a workspace-local Cargo.lock"
        );
        let lock = Lock::read(ws.root())?;
        let sdks = sdk_ids(gctx, sdks)?;
        let rustc = gctx.load_global_rustc(None)?;
        let mut cmd = rustc.process();
        crate::compiler::apply_env_config(gctx, &mut cmd)?;
        cmd.arg("--print=sysroot");
        let (stdout, _) = rustc.cached_output(&cmd, 0)?;
        let tools = tool_ids(gctx, &rustc, Path::new(stdout.trim_end()))?;

        let dir = temp.join("vendor");
        fs::create_dir(&dir)?;
        ops::vendor_for_bundle(ws, &dir)?;
        let entries = fs::read_dir(&dir)?
            .map(|entry| {
                Ok(entry?
                    .file_name()
                    .into_string()
                    .ok()
                    .context("invalid bundled package name")?)
            })
            .collect::<CargoResult<BTreeSet<_>>>()?;
        ensure!(
            entries.iter().eq(lock.packages.keys()) && Lock::read(ws.root())? == lock,
            "bundle packages differ from Cargo.lock"
        );
        let vendor = snapshot::capture(gctx, &dir, &[], false)?;
        review(gctx, &vendor, None)?;
        Ok(Self {
            lock,
            tools,
            sdks,
            vendor,
        })
    }

    pub(super) fn validate(&self) -> CargoResult<()> {
        ContentHash::from_hex(&self.vendor)?;
        Ok(())
    }

    // Check local SDKs before requesting source files or starting a compiler.
    pub(super) fn requirements(
        &self,
        gctx: &GlobalContext,
        sdks: &[String],
    ) -> CargoResult<(ContentHash, ContentHash)> {
        ensure!(
            sdk_ids(gctx, sdks)? == self.sdks,
            "portable graph SDK inputs differ"
        );
        let sdk = ContentHash::of_bytes(&serde_json::to_vec(&self.sdks)?);
        Ok((host_id(&self.tools, sdk)?, sdk))
    }

    pub(super) fn check_source(&self, workspace: &Path) -> CargoResult<()> {
        ensure!(
            Lock::read(workspace)? == self.lock,
            "portable graph lockfile or package pins differ"
        );
        Ok(())
    }
}

impl VirtualPaths {
    pub(crate) fn bundled_vendor(&self) -> Option<PathBuf> {
        self.bundle.as_ref()?;
        Some(self.root.join(Role::Input.directory()).join(VENDOR))
    }
}

fn host_id(tools: &Requirements, sdk: ContentHash) -> CargoResult<ContentHash> {
    Ok(ContentHash::of_bytes(&serde_json::to_vec(&(
        "cargo.virtual-host.v1",
        tools,
        sdk,
    ))?))
}

// Run in the actual launcher. Its cwd, rustup override and Cargo config may
// differ from those of the command that read the portable graph.
pub(super) fn verify_tools(
    gctx: &GlobalContext,
    rustc: &Rustc,
    sysroot: &Path,
    expected: &str,
    sdk: &str,
) -> CargoResult<()> {
    let tools = tool_ids(gctx, rustc, sysroot)?;
    ensure!(
        host_id(&tools, ContentHash::from_hex(sdk)?)? == ContentHash::from_hex(expected)?,
        "portable graph compiler, wrapper, sysroot or native tools differ"
    );
    Ok(())
}

fn tool_ids(gctx: &GlobalContext, rustc: &Rustc, sysroot: &Path) -> CargoResult<Requirements> {
    let mut tools = BTreeMap::new();
    tools.insert(
        "version".into(),
        ContentHash::of_bytes(rustc.verbose_version.as_bytes()),
    );
    let sysroot = sysroot.canonicalize()?;
    // Trust Nix store paths only where the user accepts immutable inputs.
    // A mutable installation must be a complete, closed snapshot.
    let nix = Path::new("/nix/store");
    let identity = if sysroot.starts_with(nix)
        && sysroot != nix
        && tier::immutable_roots(gctx)?.iter().any(|root| root == nix)
        && sysroot.metadata()?.permissions().readonly()
    {
        ContentHash::of_bytes(sysroot.as_os_str().as_encoded_bytes())
    } else {
        ContentHash::from_hex(
            &snapshot::describe(&sysroot, &[]).context("cannot identify mutable Rust sysroot")?,
        )?
    };
    tools.insert("sysroot".into(), identity);
    for (name, path) in [
        ("rustc", Some(rustc.path.as_path())),
        ("rustdoc", Some(gctx.rustdoc()?)),
        ("wrapper", rustc.wrapper.as_deref()),
        ("workspace-wrapper", rustc.workspace_wrapper.as_deref()),
        ("cc", Some(Path::new("cc"))),
        ("ld", Some(Path::new("ld"))),
    ] {
        if let Some(path) = path {
            let path = paths::resolve_executable(path)?.canonicalize()?;
            ensure!(path.is_file(), "expected a regular {name} executable");
            tools.insert(
                name.into(),
                ContentHash::from_hex(&snapshot::describe(&path, &[])?)?,
            );
        }
    }
    if let Some(id) = tier::host_link_id(gctx)? {
        tools.insert("native".into(), ContentHash::of_bytes(id.as_bytes()));
    }
    Ok(tools)
}

fn sdk_ids(gctx: &GlobalContext, sdks: &[String]) -> CargoResult<Requirements> {
    let mut ids = BTreeMap::new();
    for arg in sdks {
        let (name, value) = arg.split_once('=').context("expected --sdk NAME=PATH")?;
        ensure!(
            inputs::valid_name(name) && !value.is_empty() && !ids.contains_key(name),
            "invalid or duplicate SDK name"
        );
        let path = gctx.cwd().join(value).canonicalize()?;
        let id = snapshot::describe(&path, &[])
            .with_context(|| format!("cannot identify SDK {name}"))?;
        ids.insert(name.to_owned(), ContentHash::from_hex(&id)?);
    }
    Ok(ids)
}

pub(super) fn check_name(path: &Path) -> CargoResult<()> {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    ensure!(
        !matches!(
            name,
            ".git"
                | ".jj"
                | ".ssh"
                | ".env"
                | ".netrc"
                | ".aws"
                | ".cargo"
                | ".gnupg"
                | "id_rsa"
                | "id_ed25519"
                | "credentials"
                | "credentials.toml"
                | ".npmrc"
                | ".pypirc"
        ) && !name.starts_with(".env.")
            && !name.ends_with(".pem")
            && !name.ends_with(".key"),
        "refusing private or configuration path in portable graph: {}",
        path.display()
    );
    Ok(())
}

// Only inspect paths in the captured manifest. An excluded parent or link
// cannot introduce a hidden .cargo/config file into the projected workspace.
pub(super) fn review(gctx: &GlobalContext, id: &str, origin: Option<&Path>) -> CargoResult<()> {
    let mut rules = BTreeMap::<PathBuf, Gitignore>::new();
    snapshot::check_paths(gctx, id, |path, directory| {
        check_name(path)?;
        if let Some(origin) = origin {
            for parent in path.ancestors().skip(1) {
                if let Some(ignore) = rules.get(parent) {
                    let matched = ignore.matched(origin.join(path), directory);
                    ensure!(
                        !matched.is_ignore(),
                        "refusing ignored portable graph path: {}",
                        path.display()
                    );
                    if matched.is_whitelist() {
                        break;
                    }
                }
            }
            if directory {
                let dir = origin.join(path);
                let ignore = dir.join(".gitignore");
                match ignore.symlink_metadata() {
                    Ok(meta) if meta.is_file() => {
                        let mut builder = GitignoreBuilder::new(&dir);
                        if let Some(error) = builder.add(ignore) {
                            return Err(error.into());
                        }
                        rules.insert(path.to_owned(), builder.build()?);
                    }
                    Ok(_) => anyhow::bail!("expected a regular .gitignore file"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    })
}
