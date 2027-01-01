//! Consumers may finish before the jobs that emitted their metadata.
//! Only release the index entry after *all* those jobs succeeded. Keep
//! pending records outside the shared index and scoped to a single attempt.

use super::*;

#[derive(Default)]
pub(super) enum Attempt {
    #[default]
    Active,
    Abandoned,
}

#[derive(Default)]
pub(super) struct Pipeline {
    pub(super) completed: BTreeSet<UnitIndex>,
    failed: BTreeSet<UnitIndex>,
    waiting: BTreeMap<UnitIndex, Pending>,
    leased: usize,
    // Index only unfinished edges. A completion should not rescan every
    // consumer's entire transitive dependency set.
    dependents: BTreeMap<UnitIndex, Vec<UnitIndex>>,
}

struct Pending {
    remaining: usize,
    // A waiting peer can only reuse the consumer after validation and
    // index publication. Keep this descriptor charged to the scheduler.
    lease: Option<crate::shared_storage::locking::StorageLock>,
    report: Option<Arc<report::Deferred>>,
    key: LookupKey,
    candidate: Candidate,
    local_registry: bool,
    receipt: Option<blake3::Hash>,
    validation: Box<Validation>,
}

// Never retain a Request here: its Arc<UnitCache> would form a cycle.
pub(super) struct Validation {
    consumer: UnitIndex,
    inputs: dependencies::Inputs,
    digest: ContentHash,
    package: PathBuf,
    resolved_registry: Option<PathBuf>,
    excluded: Vec<PathBuf>,
    links: Option<SourceLinks>,
    sources: PackageSources,
}

impl Validation {
    pub(super) fn capture(request: Request) -> Box<Self> {
        let recipe = request.recipe;
        Box::new(Self {
            consumer: recipe.unit,
            inputs: recipe.dependencies,
            digest: request.dependencies.digest,
            package: recipe.package,
            resolved_registry: recipe.registry.then_some(recipe.resolved_package),
            excluded: recipe.excluded,
            links: recipe.links,
            sources: request.sources,
        })
    }

    fn unchanged(&self, cache: &UnitCache) -> bool {
        if let Some(path) = &self.resolved_registry
            && self.package.canonicalize().ok().as_ref() != Some(path)
        {
            return false;
        }
        self.inputs
            .snapshot(cache)
            .is_some_and(|s| s.digest == self.digest)
            && unchanged_inputs(
                &self.package,
                &self.excluded,
                self.links.as_ref(),
                &self.sources,
            )
    }
}

impl UnitCache {
    /// Called by the scheduler, which also owns terminal producer events.
    pub(crate) fn abandon_attempt(&self) {
        *self.admission.write().unwrap() = Attempt::Abandoned;
        let mut pipeline = self.pipeline.lock().unwrap();
        pipeline.waiting.clear();
        pipeline.leased = 0;
        pipeline.dependents.clear();
    }

    pub(crate) fn waiting_for_inputs(&self, consumer: UnitIndex) -> bool {
        self.pipeline
            .lock()
            .unwrap()
            .waiting
            .contains_key(&consumer)
    }

    /// Discard pending consumers immediately. Other producer lists can
    /// still contain the discarded consumer IDs until their completion.
    /// A worker racing the failure also checks this set before deferring.
    pub(crate) fn failed_producer(&self, index: UnitIndex) -> usize {
        let mut pipeline = self.pipeline.lock().unwrap();
        pipeline.failed.insert(index);
        if let Some(consumers) = pipeline.dependents.remove(&index) {
            for consumer in consumers {
                if let Some(pending) = pipeline.waiting.remove(&consumer) {
                    pipeline.leased -= usize::from(pending.lease.is_some());
                }
            }
        }
        pipeline.leased
    }

    /// Called only on the scheduler thread after a successful terminal
    /// event. Other leases drop here without extending their lifetime.
    pub(crate) fn retain_deferred_lease(
        &self,
        consumer: UnitIndex,
        lease: Option<crate::shared_storage::locking::StorageLock>,
    ) -> usize {
        let mut pipeline = self.pipeline.lock().unwrap();
        if let Some(lease) = lease
            && let Some(pending) = pipeline.waiting.get_mut(&consumer)
        {
            debug_assert!(pending.lease.is_none());
            pending.lease = Some(lease);
            pipeline.leased += 1;
        }
        pipeline.leased
    }

    pub(super) fn defer(
        &self,
        key: LookupKey,
        candidate: Candidate,
        local_registry: bool,
        validation: Box<Validation>,
        report: Option<&report::Measurement>,
        receipt: Option<blake3::Hash>,
    ) -> PublicationStatus {
        let mut pipeline = self.pipeline.lock().unwrap();
        // A producer may have finished since the last check in the worker.
        if !validation.inputs.producers.is_disjoint(&pipeline.failed) {
            return PublicationStatus::Abandoned;
        }
        let Pipeline {
            completed,
            waiting,
            dependents,
            ..
        } = &mut *pipeline;
        let consumer = validation.consumer;
        let mut remaining = 0;
        for &producer in validation.inputs.producers.difference(completed) {
            dependents.entry(producer).or_default().push(consumer);
            remaining += 1;
        }
        if remaining != 0 {
            let previous = waiting.insert(
                consumer,
                Pending {
                    remaining,
                    lease: None,
                    report: report.map(report::Measurement::defer),
                    key,
                    candidate,
                    local_registry,
                    receipt,
                    validation,
                },
            );
            debug_assert!(previous.is_none());
            return PublicationStatus::Deferred;
        }
        drop(pipeline);
        if validation.unchanged(self) {
            self.publish(key, candidate, local_registry, receipt)
        } else {
            PublicationStatus::ChangedInputs
        }
    }

    pub(super) fn complete_producer(&self, index: UnitIndex) -> bool {
        let mut pipeline = self.pipeline.lock().unwrap();
        if !pipeline.completed.insert(index) {
            return false;
        }
        let mut ready = Vec::new();
        if let Some(consumers) = pipeline.dependents.remove(&index) {
            for consumer in consumers {
                let Some(entry) = pipeline.waiting.get_mut(&consumer) else {
                    continue;
                };
                entry.remaining -= 1;
                if entry.remaining == 0 {
                    let pending = pipeline.waiting.remove(&consumer).unwrap();
                    pipeline.leased -= usize::from(pending.lease.is_some());
                    ready.push(pending);
                }
            }
        }
        drop(pipeline);
        for pending in ready {
            let status = if pending.validation.unchanged(self) {
                self.publish(
                    pending.key,
                    pending.candidate,
                    pending.local_registry,
                    pending.receipt,
                )
            } else {
                PublicationStatus::ChangedInputs
            };
            if let Some(report) = pending.report {
                report.resolve(status);
            }
            tracing::trace!(key = %pending.key, ?status, "completed deferred publication");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the actual index and input verification, controlling terminal
    // events directly instead of racing rustc's metadata and link stages.
    fn setup() -> (tempfile::TempDir, Arc<UnitCache>, LookupKey, Candidate) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("store")).unwrap());
        let (entry, _pin) = store
            .write_manifest(&serde_json::json!({"files":{}}))
            .unwrap();
        let cache = Arc::new(UnitCache {
            check: Default::default(),
            history: false,
            report: None,
            host_link_id: None,
            observe_links: false,
            native_folders: Default::default(),
            immutable: Default::default(),
            folders: crate::shared_storage::folders::Folders::new(&store.layout),
            virtual_paths: None,
            #[cfg(target_os = "linux")]
            physical_scanner: OnceLock::new(),
            compilations: Default::default(),
            scripts: Default::default(),
            persistence: None,
            local_archives: false,
            checksum_freshness: false,
            metadata_only: Default::default(),
            edit_roots: Default::default(),
            publish_edits: None,
            publication_wait: None,
            lookups: Default::default(),
            store,
            toolchains: Default::default(),
            pipeline: Default::default(),
            admission: Default::default(),
            artifacts: Default::default(),
            mentions: Default::default(),
            environment: Arc::new(BuildEnvironment::Open {
                user: Arc::default(),
                selection: Default::default(),
            }),
            configured: Arc::default(),
            macro_environment: BTreeSet::new(),
            macro_contracts: Default::default(),
            relative_environment: BTreeSet::new(),
            verification: None,
        });
        (
            dir,
            cache,
            LookupKey::from_hash(entry),
            Candidate::unconditional(entry),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn receipt_requires_opt_in_and_successful_index_update() {
        let (_dir, cache, key, candidate) = setup();
        let root = &cache.store.layout.root;
        let receipt = blake3::hash(b"receipt");
        assert!(matches!(
            cache.publish(key, candidate.clone(), false, None),
            PublicationStatus::Local
        ));
        assert!(!root.join(".check-build-v1").exists());
        let missing = Candidate::unconditional(ContentHash::of_bytes(b"missing"));
        assert!(matches!(
            cache.publish(key, missing, false, Some(receipt)),
            PublicationStatus::IndexError
        ));
        assert!(!root.join(".check-build-v1").exists());
        let entry = candidate.entry;
        assert!(matches!(
            cache.publish(key, candidate, false, Some(receipt)),
            PublicationStatus::Local
        ));
        assert_eq!(authorship::read(root, entry), Some(receipt));
    }

    #[test]
    fn provisional_publication() {
        enum Finish {
            Success,
            Private,
            MovedRegistry,
            Failure,
            EarlyFailure,
            Edited,
            Retry,
            DuringCapture,
        }
        for case in [
            Finish::Success,
            Finish::Private,
            Finish::MovedRegistry,
            Finish::Failure,
            Finish::EarlyFailure,
            Finish::Edited,
            Finish::Retry,
            Finish::DuringCapture,
        ] {
            let (dir, cache, key, candidate) = setup();
            let package = dir.path().join("package");
            fs::create_dir(&package).unwrap();
            let source = package.join("lib.rs");
            fs::write(&source, "before").unwrap();
            let inputs = dependencies::Inputs::for_test([UnitIndex(1), UnitIndex(2)]);
            let digest = inputs.snapshot(&cache).unwrap().digest;
            let validation = Box::new(Validation {
                consumer: UnitIndex(3),
                inputs,
                digest,
                sources: package_snapshot(&package, &[], None).unwrap(),
                resolved_registry: matches!(case, Finish::MovedRegistry)
                    .then(|| dir.path().join("moved")),
                package,
                excluded: vec![],
                links: None,
            });
            let receipt = blake3::hash(b"receipt");
            #[cfg(target_os = "linux")]
            let issued = || authorship::read(&cache.store.layout.root, candidate.entry);
            let publish = |validation| {
                Publication {
                    local_turn: None,
                    local_registry: matches!(case, Finish::Private),
                    cache: cache.clone(),
                    key,
                    candidate: candidate.clone(),
                    validation,
                }
                .publish(None, Some(receipt))
            };
            let available = || {
                !cache
                    .store
                    .current_index(key)
                    .unwrap()
                    .candidates
                    .is_empty()
            };
            if matches!(case, Finish::EarlyFailure) {
                assert_eq!(cache.failed_producer(UnitIndex(1)), 0);
                assert!(matches!(
                    publish(Some(validation)),
                    PublicationStatus::Abandoned
                ));
                assert!(!cache.waiting_for_inputs(UnitIndex(3)));
                #[cfg(target_os = "linux")]
                assert_eq!(issued(), None);
                continue;
            }
            if !matches!(case, Finish::Failure) {
                cache.completed(UnitIndex(1));
            }
            if matches!(case, Finish::DuringCapture) {
                cache.completed(UnitIndex(2));
                fs::write(source, "after").unwrap();
                assert!(matches!(
                    publish(Some(validation)),
                    PublicationStatus::ChangedInputs
                ));
                assert!(!available());
                #[cfg(target_os = "linux")]
                assert_eq!(issued(), None);
                continue;
            }
            assert!(matches!(
                publish(Some(validation)),
                PublicationStatus::Deferred
            ));
            cache.completed(UnitIndex(3));
            assert!(cache.waiting_for_inputs(UnitIndex(3)));
            assert_eq!(
                cache.pipeline.lock().unwrap().waiting[&UnitIndex(3)].local_registry,
                matches!(case, Finish::Private)
            );
            assert!(!available());
            #[cfg(target_os = "linux")]
            assert_eq!(issued(), None);
            let owner = dir.path().join("owner.lock");
            let supported = crate::util::flock::test_support::locking_supported(dir.path());
            let acquire = || crate::shared_storage::locking::try_lock_exclusive(&owner).unwrap();
            if supported {
                assert_eq!(cache.retain_deferred_lease(UnitIndex(3), acquire()), 1);
                assert!(acquire().is_none());
            }
            match case {
                Finish::Failure => {
                    assert_eq!(cache.failed_producer(UnitIndex(1)), 0);
                    assert!(!cache.waiting_for_inputs(UnitIndex(3)));
                    if supported {
                        assert!(acquire().is_some());
                    }
                }
                Finish::Retry => {
                    cache.abandon_attempt();
                    assert!(matches!(publish(None), PublicationStatus::Abandoned));
                }
                Finish::Edited => fs::write(&source, "after").unwrap(),
                _ => {}
            }
            cache.completed(UnitIndex(2));
            assert!(!cache.waiting_for_inputs(UnitIndex(3)));
            assert_eq!(
                available(),
                matches!(case, Finish::Success | Finish::Private)
            );
            #[cfg(target_os = "linux")]
            assert_eq!(issued(), available().then_some(receipt));
            if supported {
                assert_eq!(cache.retain_deferred_lease(UnitIndex(2), None), 0);
                assert!(acquire().is_some());
            }
        }
    }
}
