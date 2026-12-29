use super::*;

const DIR: &str = "leaf-abc/s-123-456-789";
const GRAPH: &str = "leaf-abc/s-123-456-789/dep-graph.bin";

fn populate(root: &Path) {
    fs::create_dir_all(root.join(DIR)).unwrap();
    fs::write(root.join("leaf-abc/s-123-456.lock"), []).unwrap();
    fs::write(root.join(GRAPH), vec![0x57; 256 * 1024 + 7]).unwrap();
    fs::write(root.join(DIR).join("query-cache.bin"), b"queries").unwrap();
}

#[test]
fn producer_stream_and_verified_restore_match_the_v1_digest() {
    let live = tempfile::tempdir().unwrap();
    let frozen = tempfile::tempdir().unwrap();
    let restored = tempfile::tempdir().unwrap();
    populate(live.path());
    let session = Session::read(live.path(), Origin::Compiler, false).unwrap();
    let mut expected = blake3::Hasher::new_derive_key("cargo.virtual-check.session.v1");
    for (file, size) in &session.files {
        let name = file.as_os_str().as_encoded_bytes();
        expected.update(&(name.len() as u64).to_le_bytes());
        expected.update(name);
        expected.update(&size.to_le_bytes());
        expected.update(&fs::read(live.path().join(file)).unwrap());
    }

    let capture = session.copy(live.path(), frozen.path()).unwrap();
    assert_eq!(capture.reflinked, 0);
    assert_eq!(capture.fallbacks, 0);
    assert_eq!(capture.digest, ContentHash::from(expected.finalize()));
    fs::write(live.path().join(GRAPH), b"changed").unwrap();

    let stored = Session::read(frozen.path(), Origin::Frozen, false).unwrap();
    let recent = tempfile::tempdir().unwrap();
    let streamed = stored
        .copy_with(frozen.path(), recent.path(), |_| true)
        .unwrap();
    assert_eq!(streamed.digest, capture.digest);
    assert_eq!((streamed.reflinked, streamed.fallbacks), (0, 0));
    let copy = stored
        .copy_with(frozen.path(), restored.path(), |_| false)
        .unwrap();
    assert_eq!(copy.digest, capture.digest);
    // Only the large file should have attempted a clone.
    assert_eq!(usize::from(copy.reflinked > 0) + copy.fallbacks, 1);
    fs::write(restored.path().join(GRAPH), b"edited").unwrap();
    assert_eq!(
        fs::read(frozen.path().join(GRAPH)).unwrap(),
        vec![0x57; 256 * 1024 + 7]
    );
}

#[test]
fn packed_sessions_preserve_identity_and_bound_each_output() {
    let live = tempfile::tempdir().unwrap();
    let raw = tempfile::tempdir().unwrap();
    let packed = tempfile::tempdir().unwrap();
    populate(live.path());
    let session = Session::read(live.path(), Origin::Compiler, false).unwrap();
    let expected = session.copy(live.path(), raw.path()).unwrap().digest;
    let capture = session
        .transfer(live.path(), packed.path(), Some(64 * 1024), |_| false)
        .unwrap();
    assert_eq!(capture.digest, expected);
    let read = |expanded| Session::read(packed.path(), Origin::Packed { expanded }, false);
    let stored = read(session.bytes).unwrap();
    assert_eq!(capture.stored, stored.bytes);
    assert!(stored.bytes < session.bytes);
    let target = tempfile::tempdir().unwrap();
    let copy = stored.copy(packed.path(), target.path()).unwrap();
    assert_eq!(copy.digest, expected);
    assert_eq!(copy.reflinked, 0);
    assert_eq!(
        fs::metadata(target.path().join(&session.lock))
            .unwrap()
            .len(),
        0
    );
    for expanded in [session.bytes - 1, session.bytes + 1] {
        let target = tempfile::tempdir().unwrap();
        assert!(
            read(expanded)
                .unwrap()
                .copy(packed.path(), target.path())
                .is_err()
        );
    }
    let graph = packed.path().join(GRAPH);
    for length in [0, u64::MAX] {
        File::options()
            .write(true)
            .open(&graph)
            .unwrap()
            .write_all(&length.to_le_bytes())
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        assert!(stored.copy(packed.path(), target.path()).is_err());
        assert!(!target.path().join(GRAPH).exists());
    }
    #[cfg(unix)]
    {
        fs::hard_link(graph, live.path().join("alias")).unwrap();
        assert!(read(session.bytes).is_err());
        assert!(
            stored
                .copy(packed.path(), tempfile::tempdir().unwrap().path())
                .is_err()
        );
    }
}

#[test]
fn only_codegen_sessions_admit_rustc_object_names() {
    let live = tempfile::tempdir().unwrap();
    populate(live.path());
    for file in ["abc123.o", "abc123.dwo"] {
        fs::write(live.path().join(DIR).join(file), b"code").unwrap();
    }
    assert!(Session::read(live.path(), Origin::Compiler, false).is_err());
    assert!(Session::read(live.path(), Origin::Compiler, true).is_ok());
    for bad in [".o", "abc.def.dwo", "abc.so", "abc-123.o"] {
        let path = live.path().join(DIR).join(bad);
        fs::write(&path, b"unknown").unwrap();
        assert!(Session::read(live.path(), Origin::Compiler, true).is_err());
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn copying_is_bounded_by_the_inventory() {
    let live = tempfile::tempdir().unwrap();
    populate(live.path());
    let session = Session::read(live.path(), Origin::Compiler, false).unwrap();
    for size in [1, 512 * 1024] {
        fs::write(live.path().join(GRAPH), vec![0; size]).unwrap();
        let target = tempfile::tempdir().unwrap();
        assert!(session.copy(live.path(), target.path()).is_err());
    }
    let mut file = File::open(live.path().join(GRAPH)).unwrap();
    let mut bytes = 0;
    chunks(&mut file, 17, &mut [0; 10], |chunk| {
        bytes += chunk.len();
        Ok(())
    })
    .unwrap();
    assert_eq!(bytes, 17);
    assert_eq!(file.stream_position().unwrap(), 17);
    assert!(chunks(&mut file, 512 * 1024, &mut [0; 1024], |_| Ok(())).is_err());
}

#[cfg(target_os = "linux")]
mod store {
    use super::super::store::lock_store;
    use super::*;
    use crate::util::flock::test_support::locking_supported;

    fn plan(root: &Path, budget: u64) -> Plan {
        Plan {
            codegen: false,
            physical: None,
            observer: None,
            store: root.join("store"),
            live: root.join("live"),
            marker: root.join("marker"),
            locked: true,
            family: 1,
            checkout: Some(1),
            budget,
        }
    }

    #[test]
    fn pressure_packs_before_eviction_and_rejects_corrupt_private_state() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let mut seed = plan(root.path(), 440 * 1024)
            .bind(Some(ContentHash::of_bytes(b"context")))
            .unwrap();
        let first = ContentHash::of_bytes(b"first");
        let next = ContentHash::of_bytes(b"next");
        populate(&seed.plan.live);
        seed.capture(first, MIN_COMPILE);
        let first_pin = seed.plan.pin(seed.key(first)).unwrap();
        assert!(first_pin.source().ends_with(SESSION));
        seed.capture(next, MIN_COMPILE);
        let key = seed.key(next);
        let pin = seed.plan.pin(key).unwrap();
        assert!(pin.source().ends_with(PACKED));
        let session = pin.session(false).unwrap();
        let source = pin.source();
        assert!(session.bytes < session.logical_bytes());
        // Keep a reader through a budget change. A smaller-budget reader
        // cannot restore this generation or remove it while pinned.
        // The packed record still fits. Its expanded size no longer does.
        drop(first_pin);
        seed.plan.budget = 128 * 1024;
        assert!(seed.plan.pin(key).is_err());
        assert!(source.exists());
        drop(pin);
        assert!(seed.plan.pin(key).is_err());
        assert!(!source.exists());
        seed.plan.budget = 440 * 1024;
        seed.capture(first, MIN_COMPILE);
        seed.capture(next, MIN_COMPILE);
        assert!(source.exists());
        seed.previous = Some(Previous::Seed(next));
        fs::remove_dir_all(&seed.plan.live).unwrap();
        assert!(seed.private_session());
        assert_eq!(
            fs::read(seed.plan.live.join(GRAPH)).unwrap(),
            vec![0x57; 256 * 1024 + 7]
        );

        fs::remove_dir_all(&seed.plan.live).unwrap();
        File::options()
            .write(true)
            .open(source.join(GRAPH))
            .unwrap()
            .write_all(&u64::MAX.to_le_bytes())
            .unwrap();
        assert!(!seed.private_session());
        assert!(!seed.plan.live.exists());
        assert!(!source.exists());
    }

    #[test]
    fn failed_packing_releases_reservation_before_raw_admission() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let seed = plan(root.path(), 440 * 1024)
            .bind(Some(ContentHash::of_bytes(b"context")))
            .unwrap();
        let first = ContentHash::of_bytes(b"first");
        let next = ContentHash::of_bytes(b"next");
        populate(&seed.plan.live);
        seed.capture(first, MIN_COMPILE);
        let mut noise = vec![0; 256 * 1024];
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        fs::write(seed.plan.live.join(GRAPH), noise).unwrap();
        let first_pin = seed.plan.pin(seed.key(first)).unwrap();
        let next_key = seed.key(next);
        seed.capture(next, Duration::from_secs(3));
        assert!(seed.plan.pin(next_key).is_err());
        let history = History::read(&seed.plan.store);
        assert!(!history.can_pack(seed.plan.family, 400));
        assert!(history.admit(seed.plan.family, None));
        assert!(first_pin.source().exists());
        assert!(!fs::read_dir(&seed.plan.store).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".reserved-")
        }));
        drop(first_pin);
        seed.capture(next, Duration::from_secs(3));
        assert!(seed.plan.pin(next_key).unwrap().source().ends_with(SESSION));
        assert!(seed.plan.pin(seed.key(first)).is_err());
    }

    #[test]
    fn virtual_check_retries_a_busy_store_once_the_writer_releases_it() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let plan = plan(root.path(), 4096);
        let mut writer = Some(lock_store(&plan.store).unwrap());
        let _guard = plan
            .lock_membership_with(|pause| {
                assert_eq!(pause, Duration::from_micros(100));
                drop(writer.take().unwrap());
                true
            })
            .unwrap();
        assert!(writer.is_none());
    }

    #[test]
    fn reservations_survive_collection_and_count_against_the_budget() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let plan = plan(root.path(), 4096);
        let a = ContentHash::of_bytes(b"a");
        let b = ContentHash::of_bytes(b"b");
        let record = |key| Record::new(key, 2048, MIN_COMPILE).unwrap();
        let pending = plan.reserve(record(a)).unwrap();
        assert!(plan.reserve(record(a)).is_err());
        assert!(plan.reserve(record(b)).is_err());
        assert!(plan.pin(a).is_err());
        assert!(pending.path().exists());
        drop(pending);
        let reservation = plan.reserve(record(b)).unwrap();
        // Simulate a crash by leaving a staged record behind without a writer.
        let abandoned = plan.store.join(".reserved-abandoned");
        fs::rename(reservation.path(), &abandoned).unwrap();
        drop(reservation);
        let _next = plan.reserve(record(a)).unwrap();
        assert!(!abandoned.exists());
    }

    #[test]
    fn pinned_sessions_allow_concurrent_readers_and_block_eviction() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let mut plan = plan(root.path(), 512 * 1024);
        let key = ContentHash::of_bytes(b"key");
        populate(&plan.live);
        let session = Session::read(&plan.live, Origin::Compiler, false).unwrap();
        let record = Record::new(key, session.bytes, Duration::from_millis(200)).unwrap();
        let pending = plan.reserve(record).unwrap();
        let path = pending.path().join(SESSION);
        let copy = session.copy(&plan.live, &path).unwrap();
        pending
            .publish(&plan, copy.digest, Duration::from_millis(40))
            .unwrap();

        let first = plan.pin(key).unwrap();
        let second = plan.pin(key).unwrap();
        first.finish(&plan, None);
        assert_eq!(second.session(false).unwrap().bytes, session.bytes);
        second.finish(&plan, Some(Duration::from_millis(1)));
        // The known reuse amortizes the 40 ms capture, so the retained
        // session outranks a new 170 ms candidate of the same size.
        let other = ContentHash::of_bytes(b"other");
        let candidate = Record::new(other, session.bytes, Duration::from_millis(170)).unwrap();
        assert!(plan.reserve(candidate).is_err());
        let reader = plan.pin(key).unwrap();
        plan.budget = 1;
        assert!(plan.pin(key).is_err());
        assert!(reader.path.exists());
        drop(reader);
        assert!(plan.pin(key).is_err());
        assert!(!plan.store.join(key.to_string()).exists());
    }

    #[test]
    fn prefer_larger_savings_within_the_unpinned_budget() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let plan = plan(root.path(), 8192);
        let a = ContentHash::of_bytes(b"a");
        let b = ContentHash::of_bytes(b"b");
        let c = ContentHash::of_bytes(b"c");
        for key in [a, b] {
            let record = Record::new(key, 2560, Duration::from_millis(200)).unwrap();
            plan.reserve(record)
                .unwrap()
                .publish(&plan, key, Duration::from_millis(1))
                .unwrap();
        }
        let pinned = plan.pin(a).unwrap();
        // Each record costs another 512 bytes. Only 5120 bytes are free
        // after the pin, so c competes with b and cannot displace a.
        let larger = Record::new(c, 4608, Duration::from_millis(300)).unwrap();
        let pending = plan.reserve(larger).unwrap();
        assert!(pinned.path.exists());
        assert!(!plan.store.join(b.to_string()).exists());
        assert!(pending.path().exists());
        assert!(plan.reserve(larger).is_err());
    }

    #[test]
    fn evict_expensive_generations_before_promising_new_families() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let mut plan = plan(root.path(), 48 * 1024);
        let a = ContentHash::of_bytes(b"a");
        let b = ContentHash::of_bytes(b"b");
        let record = |key, ms| Record::new(key, 30 * 1024, Duration::from_millis(ms)).unwrap();
        plan.reserve(record(a, 500))
            .unwrap()
            .publish(&plan, a, Duration::from_millis(10))
            .unwrap();
        // One edit is insufficient evidence to evict the ostensibly
        // expensive-to-rebuild generation. A second confirms the low return.
        let edit = |plan: &Plan| {
            History::edited(plan, 500_000, 10_000, Duration::from_millis(475)).unwrap()
        };
        edit(&plan);
        plan.family = 2;
        assert!(plan.reserve(record(b, 150)).is_err());
        plan.family = 1;
        edit(&plan);
        plan.family = 2;
        let pending = plan.reserve(record(b, 150)).unwrap();
        assert!(!plan.store.join(a.to_string()).exists());
        assert!(pending.path().exists());
    }

    #[test]
    fn reject_outdated_capacity_snapshots() {
        use super::super::store::Snapshot;
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let mut plan = plan(root.path(), 128 * 1024);
        let a = ContentHash::of_bytes(b"a");
        let b = ContentHash::of_bytes(b"b");
        let record = |key| Record::new(key, 30 * 1024, MIN_COMPILE).unwrap();
        plan.reserve(record(a))
            .unwrap()
            .publish(&plan, a, Duration::from_millis(1))
            .unwrap();
        let snapshot = Snapshot::read(&plan, Some(record(b))).unwrap();
        assert!(snapshot.current(&plan.store).unwrap());
        assert!(Snapshot::read(&plan, Some(record(a))).is_err());
        let pending = plan.reserve(record(b)).unwrap();
        assert!(!snapshot.current(&plan.store).unwrap());
        assert!(Snapshot::read(&plan, None).is_err());
        pending.publish(&plan, b, Duration::from_millis(1)).unwrap();
        assert!(!snapshot.current(&plan.store).unwrap());
        let snapshot = Snapshot::read(&plan, None).unwrap();
        // The first restore atomically replaces the record under its
        // original name. A preflight racing that write must be rejected.
        plan.pin(a)
            .unwrap()
            .finish(&plan, Some(Duration::from_millis(1)));
        assert!(!snapshot.current(&plan.store).unwrap());
        plan.budget = 48 * 1024;
        assert!(Snapshot::read(&plan, None).is_err());
    }

    #[test]
    fn rejects_oversized_and_transfer_dominated_candidates() {
        let root = tempfile::tempdir().unwrap();
        if !locking_supported(root.path()) {
            return;
        }
        let plan = plan(root.path(), u64::MAX);
        let key = ContentHash::of_bytes(b"key");
        assert!(Record::new(key, u64::MAX, MIN_COMPILE).is_err());
        let large = Record::new(key, 64 * 1024 * 1024, MIN_COMPILE).unwrap();
        assert!(plan.reserve(large).is_err());
        let expensive = Record::new(key, 64 * 1024 * 1024, Duration::from_secs(1)).unwrap();
        assert!(plan.reserve(expensive).is_ok());
    }
}
