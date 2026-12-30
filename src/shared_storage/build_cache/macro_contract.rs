//! Explicit claims about the inputs of particular procedural macro binaries.
//!
//! The decision is made on the entire compiler-visible set, including
//! re-exports. A declaration never changes what the compiler receives.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;

use anyhow::{Context as _, bail};

use super::{ContentHash, Recipe, TomlTrimPaths, macros::Macros, valid_env_name};
use crate::{CargoResult, GlobalContext};

#[derive(Default)]
pub(super) struct Contracts {
    binaries: BTreeMap<ContentHash, Contract>,
    lease_env: BTreeSet<String>,
}

#[derive(Clone, Default)]
pub(super) struct Contract {
    workspace_env: BTreeSet<String>,
    independent_of_build_dir: bool,
}

impl Contracts {
    pub(super) fn load(gctx: &GlobalContext) -> CargoResult<Self> {
        let mut contracts = Self::default();
        for entry in super::super::tier::macro_contracts(gctx)? {
            contracts.add(&entry).with_context(|| {
                format!("invalid contract `{entry}` in storage.build-cache-macro-contracts")
            })?;
        }
        Ok(contracts)
    }

    fn add(&mut self, entry: &str) -> CargoResult<()> {
        let Some((digest, property)) = entry.split_once(':') else {
            bail!("expected a BLAKE3 digest followed by a declaration");
        };
        let contract = self
            .binaries
            .entry(ContentHash::from_hex(digest)?)
            .or_default();
        if property == "independent-of-build-dir" {
            contract.independent_of_build_dir = true;
        } else if let Some(name) = property.strip_prefix("independent-of-env:")
            && valid_env_name(name)
        {
            if crate::compiler::build_environment::reserved_setting(name) {
                bail!(
                    "cannot declare independence from tool or build environment variable `{name}`"
                );
            }
            contract.workspace_env.insert(name.to_string());
            self.lease_env.insert(name.to_string());
        } else {
            bail!("expected `independent-of-build-dir` or `independent-of-env:NAME`");
        }
        Ok(())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.binaries.is_empty()
    }

    pub(super) fn common(
        &self,
        macros: &Macros,
        libraries: &[ContentHash],
    ) -> Option<Box<Contract>> {
        if libraries.is_empty() || libraries.len() != macros.libraries().count() {
            return None;
        }
        self.intersection(libraries)
    }

    fn intersection(&self, libraries: &[ContentHash]) -> Option<Box<Contract>> {
        let (first, rest) = libraries.split_first()?;
        let mut common = self.binaries.get(first)?.clone();
        for digest in rest {
            let other = self.binaries.get(digest)?;
            common.independent_of_build_dir &= other.independent_of_build_dir;
            common
                .workspace_env
                .retain(|name| other.workspace_env.contains(name));
        }
        Some(Box::new(common))
    }
}

impl Recipe {
    pub(super) fn accepts_contracts(&self) -> bool {
        !self.product.is_linked()
            && self.cache.virtual_paths.is_none()
            && !self.cache.environment.is_closed()
    }

    /// Only the root spelling from an effective relative setting can move.
    /// Do not conflate e.g. a literal override with a relative setting.
    pub(super) fn workspace_suffix<'a>(&self, name: &str, value: &'a OsStr) -> Option<&'a [u8]> {
        if !self.cache.relative_environment.contains(name)
            || self.cache.configured.get(name)?.as_os_str() != value
        {
            return None;
        }
        let suffix = value
            .as_encoded_bytes()
            .strip_prefix(self.workspace.as_os_str().as_encoded_bytes())?;
        matches!(suffix, b"" | b"/" | b"/.").then_some(suffix)
    }

    pub(super) fn approved_workspace_env<'a>(
        &self,
        name: &str,
        value: &'a OsStr,
    ) -> Option<&'a [u8]> {
        let contract = self.macro_contract.as_ref()?;
        if !contract.workspace_env.contains(name) {
            return None;
        }
        self.relocatable_root(name, value)
    }

    /// Predict a possible match using only configuration. The scheduler must
    /// choose the same lease before and after a worker hashes a library.
    /// A declaration for an unrelated binary can cause an unnecessary wait,
    /// never a hit. Only the worker intersects verified binary declarations.
    pub(super) fn lease_workspace_env<'a>(&self, name: &str, value: &'a OsStr) -> Option<&'a [u8]> {
        if !self.cache.macro_contracts.lease_env.contains(name) || !self.accepts_contracts() {
            return None;
        }
        self.relocatable_root(name, value)
    }

    fn relocatable_root<'a>(&self, name: &str, value: &'a OsStr) -> Option<&'a [u8]> {
        if self.cache.environment.tracks(name)
            || (self.cwd == self.workspace && !matches!(self.trim, TomlTrimPaths::All))
        {
            return None;
        }
        self.workspace_suffix(name, value)
    }

    pub(super) fn independent_of_build_dir(&self) -> bool {
        self.registry
            && self
                .macro_contract
                .as_ref()
                .is_some_and(|contract| contract.independent_of_build_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_use_exact_binaries_and_inputs() {
        let a = ContentHash::of_bytes(b"first");
        let b = ContentHash::of_bytes(b"second");
        let mut contracts = Contracts::default();
        contracts
            .add(&format!("{a}:independent-of-build-dir"))
            .unwrap();
        assert!(contracts.lease_env.is_empty());
        for entry in [
            format!("{a}:independent-of-env:ROOT"),
            format!("{b}:independent-of-env:ROOT"),
            format!("{a}:independent-of-env:OTHER"),
        ] {
            contracts.add(&entry).unwrap();
        }
        assert_eq!(
            contracts.lease_env,
            BTreeSet::from(["ROOT".into(), "OTHER".into()])
        );
        let both = contracts.intersection(&[a, b]).unwrap();
        assert_eq!(both.workspace_env, BTreeSet::from(["ROOT".into()]));
        assert!(!both.independent_of_build_dir);
        assert!(
            contracts
                .intersection(&[a])
                .unwrap()
                .independent_of_build_dir
        );
        let changed = ContentHash::of_bytes(b"changed");
        assert!(contracts.intersection(&[a, changed]).is_none());
        assert!(contracts.intersection(&[]).is_none());

        for entry in [
            format!("{a}:independent-of-env:"),
            format!("{a}:independent-of-env:ROOT*"),
            format!("{a}:independent-of-env:ROOT:OTHER"),
            format!("{a}:independent-of-env:PATH"),
            format!("{a}:independent-of-env:RUSTC_BOOTSTRAP"),
            format!("{a}:independent-of-env:TMPDIR"),
            format!("{a}:independent-of-env:LD_PRELOAD"),
            format!("{a}:independent-of-build-dir:"),
            format!("{a}:"),
            "probe@1.2.3:independent-of-build-dir".into(),
        ] {
            assert!(contracts.add(&entry).is_err(), "{entry}");
        }
    }
}
