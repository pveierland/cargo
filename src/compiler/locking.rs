//! This module handles the locking logic during compilation.

use crate::util::flock::{FileLockMode, TryFileLockOutcome};
use crate::{
    CargoResult,
    compiler::{BuildRunner, Unit},
    util::{FileLock, Filesystem},
};

use anyhow::bail;
use cargo_util::collections::HashMap;
use std::{
    fmt::{Display, Formatter},
    mem::DropGuard,
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tracing::instrument;

struct LockEntry {
    lock: FileLock,
    /// Number of active [`SharedLockGuard`]s (plus retained build-lifetime
    /// shared locks) holding this key. When `lock.mode() == Exclusive`, this
    /// preserves any prior in-process shared holders to restore when the
    /// exclusive lock is downgraded or released (possible when multiple
    /// `cargo doc` units share one `LockKey`).
    shared_holders: usize,
}

/// Manages RAII lock handles for build units during compilation.
///
/// Entries exist in `locks` only while this process holds an OS lock on the
/// unit; unlocked or unsupported keys are absent, preserving [`FileLock`]'s
/// locked invariant.
pub struct LockManager {
    locks: RwLock<HashMap<LockKey, LockEntry>>,
}

impl LockManager {
    pub fn new() -> Self {
        Self {
            locks: RwLock::new(HashMap::default()),
        }
    }

    /// Takes a blocking shared lock on a given [`Unit`], returning a
    /// [`SharedLockGuard`] that releases it when dropped unless retained via
    /// [`SharedLockGuard::keep_for_build`].
    #[instrument(skip_all, fields(key))]
    pub(crate) fn lock_shared(
        self: &Arc<Self>,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<(LockKey, SharedLockGuard)> {
        let key = LockKey::from_unit(build_runner, unit);
        tracing::Span::current().record("key", key.0.to_str());

        let mut locks = self.locks.write().unwrap();
        if let Some(entry) = locks.get_mut(&key) {
            entry.lock.downgrade_to_shared()?;
            entry.shared_holders += 1;
        } else {
            let fs = Filesystem::new(key.0.clone());
            let lock_msg = format!(
                "{} ({})",
                unit.pkg.name(),
                build_runner.files().unit_hash(unit)
            );
            let lock = fs.open_ro_shared_create(&key.0, build_runner.bcx.gctx, &lock_msg)?;
            locks.insert(
                key.clone(),
                LockEntry {
                    lock,
                    shared_holders: 1,
                },
            );
        }

        let guard = SharedLockGuard::new(Arc::clone(self), key.clone());
        Ok((key, guard))
    }

    /// Attempts to take a shared lock on `key` without blocking.
    ///
    /// Returns [`TryFileLockOutcome::WouldBlock`] while another process (or a
    /// sibling unit in this process sharing `key`) holds the unit exclusively.
    #[instrument(skip(self))]
    pub(crate) fn try_lock_shared(
        self: &Arc<Self>,
        key: LockKey,
    ) -> CargoResult<TryFileLockOutcome<SharedLockGuard>> {
        let mut locks = self.locks.write().unwrap();
        if let Some(entry) = locks.get_mut(&key) {
            return match entry.lock.mode() {
                FileLockMode::Shared => {
                    entry.shared_holders += 1;
                    Ok(TryFileLockOutcome::Acquired(SharedLockGuard::new(
                        Arc::clone(self),
                        key,
                    )))
                }
                FileLockMode::Exclusive => Ok(TryFileLockOutcome::WouldBlock),
            };
        }
        let fs = Filesystem::new(key.0.clone());
        match fs.try_open_create_lock(&key.0, FileLockMode::Shared)? {
            TryFileLockOutcome::Acquired(lock) => {
                locks.insert(
                    key.clone(),
                    LockEntry {
                        lock,
                        shared_holders: 1,
                    },
                );
                Ok(TryFileLockOutcome::Acquired(SharedLockGuard::new(
                    Arc::clone(self),
                    key,
                )))
            }
            TryFileLockOutcome::Unsupported => Ok(TryFileLockOutcome::Unsupported),
            TryFileLockOutcome::WouldBlock => Ok(TryFileLockOutcome::WouldBlock),
        }
    }

    /// Attempts to take an exclusive lock on `key` without blocking.
    ///
    /// Returns [`TryFileLockOutcome::WouldBlock`] if another process (or a
    /// sibling unit in this process sharing `key`) holds a conflicting lock.
    #[instrument(skip(self))]
    pub(crate) fn try_lock_exclusive(
        self: &Arc<Self>,
        key: LockKey,
    ) -> CargoResult<TryFileLockOutcome<ExclusiveLockGuard>> {
        let mut locks = self.locks.write().unwrap();
        if let Some(entry) = locks.get(&key) {
            if entry.lock.mode() == FileLockMode::Exclusive {
                return Ok(TryFileLockOutcome::WouldBlock);
            }
            let entry = locks.remove(&key).unwrap();
            return match entry.lock.try_upgrade_to_exclusive()? {
                TryFileLockOutcome::Acquired(lock) => {
                    locks.insert(
                        key.clone(),
                        LockEntry {
                            lock,
                            shared_holders: entry.shared_holders,
                        },
                    );
                    Ok(TryFileLockOutcome::Acquired(ExclusiveLockGuard::new(
                        Arc::clone(self),
                        key,
                    )))
                }
                TryFileLockOutcome::Unsupported => Ok(TryFileLockOutcome::Unsupported),
                TryFileLockOutcome::WouldBlock => Ok(TryFileLockOutcome::WouldBlock),
            };
        }
        let fs = Filesystem::new(key.0.clone());
        match fs.try_open_create_lock(&key.0, FileLockMode::Exclusive)? {
            TryFileLockOutcome::Acquired(lock) => {
                locks.insert(
                    key.clone(),
                    LockEntry {
                        lock,
                        shared_holders: 0,
                    },
                );
                Ok(TryFileLockOutcome::Acquired(ExclusiveLockGuard::new(
                    Arc::clone(self),
                    key,
                )))
            }
            TryFileLockOutcome::Unsupported => Ok(TryFileLockOutcome::Unsupported),
            TryFileLockOutcome::WouldBlock => Ok(TryFileLockOutcome::WouldBlock),
        }
    }

    #[instrument(skip(self))]
    fn downgrade_exclusive_to_shared(
        self: &Arc<Self>,
        key: LockKey,
    ) -> CargoResult<SharedLockGuard> {
        let mut locks = self.locks.write().unwrap();
        let Some(entry) = locks.get_mut(&key) else {
            bail!("lock was not found in lock manager: {key}");
        };
        if let Err(err) = entry.lock.downgrade_to_shared() {
            locks.remove(&key);
            return Err(err);
        }
        entry.shared_holders += 1;
        Ok(SharedLockGuard::new(Arc::clone(self), key))
    }

    #[instrument(skip(self))]
    fn release_shared(&self, key: &LockKey) {
        let mut locks = self.locks.write().unwrap();
        let should_remove = if let Some(entry) = locks.get_mut(key) {
            entry.shared_holders = entry.shared_holders.saturating_sub(1);
            entry.shared_holders == 0 && entry.lock.mode() == FileLockMode::Shared
        } else {
            false
        };
        if should_remove {
            locks.remove(key);
        }
    }

    #[instrument(skip(self))]
    fn release_exclusive(&self, key: &LockKey) {
        let mut locks = self.locks.write().unwrap();
        let Some(entry) = locks.get_mut(key) else {
            return;
        };
        if entry.shared_holders > 0 {
            if entry.lock.downgrade_to_shared().is_err() {
                locks.remove(key);
            }
        } else {
            locks.remove(key);
        }
    }
}

struct LockGuardData {
    manager: Arc<LockManager>,
    key: LockKey,
}

/// RAII guard for a currently held exclusive unit lock, constructed only by
/// [`LockManager::try_lock_exclusive`].
///
/// Dropping this guard releases the exclusive lock unless it is explicitly
/// downgraded via [`ExclusiveLockGuard::downgrade_to_shared`].
pub(crate) struct ExclusiveLockGuard(DropGuard<LockGuardData, fn(LockGuardData)>);

impl ExclusiveLockGuard {
    fn new(manager: Arc<LockManager>, key: LockKey) -> Self {
        Self(DropGuard::new(LockGuardData { manager, key }, |data| {
            data.manager.release_exclusive(&data.key);
        }))
    }

    /// Consumes this exclusive guard, downgrades the OS lock to shared in
    /// place, and returns a [`SharedLockGuard`].
    pub(crate) fn downgrade_to_shared(self) -> CargoResult<SharedLockGuard> {
        let data = DropGuard::dismiss(self.0);
        data.manager.downgrade_exclusive_to_shared(data.key)
    }
}

/// RAII guard for a currently held shared unit lock, constructed only by
/// [`LockManager::try_lock_shared`] or [`ExclusiveLockGuard::downgrade_to_shared`].
///
/// Dropping this guard releases the shared lock unless
/// [`SharedLockGuard::keep_for_build`] is called to retain it until
/// [`LockManager`] is dropped.
pub(crate) struct SharedLockGuard(DropGuard<LockGuardData, fn(LockGuardData)>);

impl SharedLockGuard {
    fn new(manager: Arc<LockManager>, key: LockKey) -> Self {
        Self(DropGuard::new(LockGuardData { manager, key }, |data| {
            data.manager.release_shared(&data.key);
        }))
    }

    /// Retains this shared lock in [`LockManager`] for the remainder of the
    /// build instead of releasing it on drop.
    pub(crate) fn keep_for_build(self) {
        let _ = DropGuard::dismiss(self.0);
    }
}

/// A build stopped waiting for build units that other Cargo processes hold
/// with different inputs, and released all of its locks.
///
/// Waiting longer could deadlock when such a process waits for a unit this
/// build holds. The caller retries with the build directory locked
/// exclusively, which waits for those builds without holding anything.
#[derive(Debug)]
pub struct UnitLockConflict;

impl Display for UnitLockConflict {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("build units are in use by another Cargo build with different inputs")
    }
}

impl std::error::Error for UnitLockConflict {}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct LockKey(PathBuf);

impl LockKey {
    pub(crate) fn from_unit(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Self {
        Self(build_runner.files().build_unit_lock(unit))
    }
}

impl Display for LockKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}
