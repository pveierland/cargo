//! Each source is mounted separately. The common ancestor exists only in
//! the namespace. Nothing walks or binds its other files and directories.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use super::{Mount, Role, VirtualPaths, bundle, inputs};
use crate::CargoResult;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Relative {
    pub source: PathBuf,
    pub inputs: BTreeMap<String, PathBuf>,
}

impl Relative {
    pub(super) fn validate(&self) -> CargoResult<()> {
        ensure!(
            self.inputs.len() <= 256
                && self.inputs.keys().all(|name| inputs::valid_name(name))
                && self.source.components().count() <= 32,
            "invalid relative virtual input set"
        );
        let mut roots = BTreeSet::new();
        for path in self.inputs.values().chain([&self.source]) {
            let valid = path.to_str().is_some_and(|s| {
                !s.is_empty()
                    && s.len() <= 4000
                    && !s.contains(char::is_control)
                    && s.split('/')
                        .all(|p| !matches!(p, "" | "." | "..") && p.len() <= 255)
            });
            ensure!(
                valid,
                "invalid relative virtual input path {}",
                path.display()
            );
            ensure!(
                roots.insert(path.as_path()),
                "duplicate relative virtual input {}",
                path.display()
            );
        }
        for path in &roots {
            ensure!(
                !path.ancestors().skip(1).any(|p| roots.contains(p)),
                "overlapping relative virtual input {}",
                path.display()
            );
        }
        Ok(())
    }

    pub(super) fn capture(layout: &VirtualPaths, depth: usize) -> CargoResult<Self> {
        let source = layout.find(Role::Source).unwrap();
        let ancestor = source
            .host
            .ancestors()
            .nth(depth)
            .filter(|p| (1..=32).contains(&depth) && p.parent().is_some())
            .context(
                "virtual-paths.relative-depth requires 1 to 32 parents below the filesystem root",
            )?;
        let suffix = |m: &Mount| -> CargoResult<PathBuf> {
            let path = m.origin();
            if m.origin.is_none() {
                ensure!(
                    path.canonicalize()?.as_os_str() == path.as_os_str(),
                    "relative virtual input {} must be canonical",
                    path.display()
                );
            }
            Ok(path
                .strip_prefix(ancestor)
                .with_context(|| {
                    format!(
                        "virtual input {} lies outside the selected ancestor",
                        path.display()
                    )
                })?
                .to_owned())
        };
        let mut inputs = BTreeMap::new();
        for m in layout.entries.iter().filter(|m| m.role == Role::Input) {
            let name = m.logical.file_name().unwrap().to_str().unwrap();
            inputs.insert(name.to_owned(), suffix(m)?);
        }
        Ok(Self {
            source: suffix(source)?,
            inputs,
        })
    }

    pub(super) fn apply(self, layout: &mut VirtualPaths) -> CargoResult<()> {
        self.validate()?;
        let root = layout.root.join(Role::Source.directory());
        for m in layout.entries.iter_mut().filter(|m| m.is_source()) {
            let suffix = if m.role == Role::Source {
                &self.source
            } else {
                let name = m.logical.file_name().unwrap().to_str().unwrap();
                if layout.bundle.is_some() && name == bundle::VENDOR {
                    continue;
                }
                self.inputs
                    .get(name)
                    .context("undeclared relative virtual input")?
            };
            m.logical = root.join(suffix);
        }
        layout.relative = Some(self);
        layout.validate_relative()
    }
}

impl VirtualPaths {
    pub(super) fn relative_name<'a>(&'a self, m: &Mount) -> Option<&'a str> {
        let path = m
            .logical
            .strip_prefix(self.root.join(Role::Source.directory()))
            .ok()?;
        self.relative
            .as_ref()?
            .inputs
            .iter()
            .find_map(|(name, suffix)| (suffix == path).then_some(name.as_str()))
    }

    /// Recheck the descriptor on adoption. Every root and declared name
    /// has exactly one destination. The vendor is separately bound by v3.
    pub(super) fn validate_relative(&self) -> CargoResult<()> {
        let Some(relative) = &self.relative else {
            return Ok(());
        };
        relative.validate()?;
        let root = self.root.join(Role::Source.directory());
        let mut expected: BTreeSet<_> = relative.inputs.values().map(|p| root.join(p)).collect();
        if self.bundle.is_some() {
            ensure!(
                !relative.inputs.contains_key(bundle::VENDOR),
                "reserved portable graph vendor name"
            );
            expected.insert(self.root.join(Role::Input.directory()).join(bundle::VENDOR));
        }
        let mut source = Some(root.join(&relative.source));
        let mut host = BTreeSet::new();
        for m in self.entries.iter().filter(|m| m.is_source()) {
            let declared = if m.role == Role::Source {
                source.take().is_some_and(|p| p == m.logical)
            } else {
                expected.remove(&m.logical)
            };
            ensure!(
                declared && host.insert(&m.host) && m.logical.as_os_str().len() < 4096,
                "ambiguous relative virtual mount {}",
                m.logical.display()
            );
        }
        ensure!(
            source.is_none() && expected.is_empty(),
            "missing relative virtual input"
        );
        Ok(())
    }

    /// Resolve only within the synthetic ancestor. Normalizing an escape
    /// and subsequent reentry would turn an undeclared lookup into a hit.
    pub(super) fn relative_dependency(&self, base: &Path, value: &Path) -> CargoResult<PathBuf> {
        let root = self.root.join(Role::Source.directory());
        let mut suffix = base.strip_prefix(root.as_path())?.to_owned();
        for part in value.components() {
            match part {
                Component::Normal(name) => suffix.push(name),
                Component::CurDir => {}
                Component::ParentDir if suffix.pop() => {}
                _ => anyhow::bail!(
                    "path dependency {} leaves the selected ancestor",
                    value.display()
                ),
            }
        }
        let path = root.join(suffix);
        ensure!(
            self.mapped_source(&path),
            "path dependency {} leaves the virtual sources, declare it in [virtual-paths.inputs]",
            value.display()
        );
        let actual = base.join(value).canonicalize().with_context(|| {
            format!("resolving relative virtual dependency {}", value.display())
        })?;
        ensure!(
            actual == path,
            "path dependency {} resolves through a conflicting virtual alias",
            value.display()
        );
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_malformed_graph_paths_and_ancestor_reentry() -> CargoResult<()> {
        let mut layout = VirtualPaths::new(&inputs::Options::default())?;
        layout.add(Role::Source, "/checkout".into());
        for invalid in [
            "",
            ".",
            "/root",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "a\nb",
            "apps",
            "apps/app",
            "apps/app/file",
        ] {
            let relative = Relative {
                source: "apps/app".into(),
                inputs: BTreeMap::from([("input".to_owned(), invalid.into())]),
            };
            assert!(relative.validate().is_err(), "{invalid:?}");
        }
        let relative = Relative {
            source: "apps/app".into(),
            inputs: BTreeMap::new(),
        };
        relative.apply(&mut layout)?;
        assert!(
            layout
                .dependency(layout.source(), Path::new("../../../source/apps/app"))
                .is_err()
        );
        assert!(
            layout
                .dependency(layout.source(), Path::new("../other"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn deep_spans_preserve_escaped_literals_and_translate_exact_fields() -> CargoResult<()> {
        use serde_json::value::RawValue;
        let mut layout = VirtualPaths::new(&inputs::Options::default())?;
        layout.add(Role::Source, "/host checkout".into());
        let prefix = r#"{"message":"literal /cargo/source/mod.rs","spans":[{"file_name":"/cargo/source/mod.rs","byte_start":0,"expansion":{"span":"#;
        let mut json = prefix.repeat(150);
        json.push_str(r#"{"file_name":"/cargo/source/mod.rs","byte_start":1,"suggested_replacement":"/cargo/source/mod.rs"}"#);
        json.push_str(&"}}]}".repeat(150));
        let mut raw = RawValue::from_string(json)?;
        layout.host_spans(&mut raw);
        assert_eq!(raw.get().matches("/host checkout/mod.rs").count(), 151);
        assert_eq!(
            raw.get().matches("literal /cargo/source/mod.rs").count(),
            150
        );
        assert!(
            raw.get()
                .contains(r#""suggested_replacement":"/cargo/source/mod.rs""#)
        );
        Ok(())
    }
}
