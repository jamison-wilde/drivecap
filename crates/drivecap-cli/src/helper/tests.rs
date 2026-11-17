use std::cell::RefCell;

use drivecap_snap::mft::VolumeGeometry;
use drivecap_snap::mft::testgen::{NonResident, RECORD_SIZE, RecordBuilder};
use drivecap_snap::snapshot::SnapMeta;
use drivecap_snap::store::test_mocks::MemStore;

use super::*;
use crate::clock::test_mocks::MockClock;
use crate::mft_source::test_mocks::MockMft;
use crate::volumes::{DRIVE_FIXED, DRIVE_REMOVABLE};

/// In-memory [`AttemptLog`].
#[derive(Default)]
struct MemAttempts(RefCell<std::collections::HashMap<String, i64>>);

impl AttemptLog for MemAttempts {
    fn last(&self, id: &str) -> Option<i64> {
        self.0.borrow().get(id).copied()
    }
    fn record(&self, id: &str, at_unix: i64) {
        self.0.borrow_mut().insert(id.to_string(), at_unix);
    }
}
use crate::snapshot_requests::request_json;

const C: &str = r"\\?\Volume{4c1b2a3d-1111-2222-3333-444455556666}\";
const DEV: &str = r"\\?\Volume{029a6e9c-dc40-4ace-9515-5d9caeb7f755}\";
const NOW_MS: u64 = 1_800_000_000_000;
const NOW: i64 = 1_800_000_000;
const SID: &str = "S-1-5-21-1-2-3-1001";

fn vols() -> Vec<NtfsVolume> {
    vec![
        NtfsVolume {
            id: VolumeId(C.into()),
            mount: r"C:\".into(),
        },
        NtfsVolume {
            id: VolumeId(DEV.into()),
            mount: r"C:\dev\".into(),
        },
    ]
}

struct Queue(RefCell<Vec<(String, Result<String, String>)>>);

impl Queue {
    fn of(reqs: &[(&[&str], Reason)]) -> Self {
        Queue(RefCell::new(
            reqs.iter()
                .enumerate()
                .map(|(i, (v, r))| {
                    let ids: Vec<VolumeId> = v.iter().map(|s| VolumeId((*s).into())).collect();
                    (format!("{i}.json"), Ok(request_json(&ids, *r)))
                })
                .collect(),
        ))
    }

    fn push(self, name: &str, body: Result<String, String>) -> Self {
        self.0.borrow_mut().push((name.into(), body));
        self
    }
}

impl RequestQueue for Queue {
    fn take(&self, max: usize) -> Vec<(String, Result<String, String>)> {
        let mut q = self.0.borrow_mut();
        let n = max.min(q.len());
        q.drain(..n).collect()
    }
}

fn on_disk(b: RecordBuilder, index: u64) -> (u64, Vec<u8>) {
    (index, b.build_on_disk())
}

/// A non-resident stream of `allocated` bytes: 1 or 2 MiB, as one run of
/// 4 KiB clusters (allocation comes from the runlist).
fn data(allocated: u64) -> NonResident<'static> {
    let runlist: &'static [u8] = match allocated {
        0x10_0000 => &[0x12, 0x00, 0x01, 0x10], // 0x100 clusters at lcn 0x10
        0x20_0000 => &[0x12, 0x00, 0x02, 0x20], // 0x200 clusters
        _ => panic!("unsupported size {allocated}"),
    };
    NonResident {
        allocated,
        real: allocated,
        runlist,
        ..NonResident::default()
    }
}

/// Root, `Users\me\big.bin` (1 MiB), `Users\bob\secret.bin` (2 MiB),
/// `$Recycle.Bin\<SID>` and another account's bin, and one torn record.
fn records() -> Vec<(u64, Vec<u8>)> {
    let mut torn = RecordBuilder::file()
        .file_name(5, "torn.bin", 1)
        .build_on_disk();
    torn[RECORD_SIZE - 1] ^= 0xFF;
    vec![
        on_disk(RecordBuilder::dir().file_name(5, ".", 1), 5),
        on_disk(RecordBuilder::dir().file_name(5, "Users", 1), 30),
        on_disk(RecordBuilder::dir().file_name(30, "me", 1), 31),
        on_disk(RecordBuilder::dir().file_name(30, "bob", 1), 32),
        on_disk(
            RecordBuilder::file()
                .file_name(31, "big.bin", 1)
                .nonresident_data(data(1 << 20)),
            33,
        ),
        on_disk(
            RecordBuilder::file()
                .file_name(32, "secret.bin", 1)
                .nonresident_data(data(2 << 20)),
            34,
        ),
        (35, torn),
    ]
}

fn mock(fail: Option<&str>, record_count: Option<u64>) -> Box<dyn MftSource> {
    Box::new(MockMft {
        geo: VolumeGeometry {
            bytes_per_cluster: 4096,
            record_size: RECORD_SIZE as u32,
        },
        bytes_per_sector: 512,
        records: records(),
        fail: fail.map(str::to_string),
        record_count,
    })
}

struct Harness {
    store: MemStore,
    opened: RefCell<Vec<String>>,
    fail_open: Vec<&'static str>,
    fail_read: Vec<&'static str>,
    huge: Vec<&'static str>,
    attempts: MemAttempts,
    owner: Owner,
    volumes: Vec<NtfsVolume>,
    clock: MockClock,
}

impl Harness {
    fn new() -> Self {
        Harness {
            store: MemStore::new(),
            opened: RefCell::new(Vec::new()),
            fail_open: Vec::new(),
            fail_read: Vec::new(),
            huge: Vec::new(),
            attempts: MemAttempts::default(),
            owner: Owner {
                sid: Some(SID.into()),
                profile: Some(r"C:\Users\me".into()),
            },
            volumes: vols(),
            clock: MockClock::new(NOW_MS),
        }
    }

    fn run(&self, queue: &Queue) -> HelperOutcome {
        self.run_with(queue)
    }

    fn run_with(&self, queue: &dyn RequestQueue) -> HelperOutcome {
        let src_for = |guid: &str| -> DrivecapResult<Box<dyn MftSource>> {
            self.opened.borrow_mut().push(guid.to_string());
            if self.fail_open.contains(&guid) {
                return Err(DrivecapError::Config("access denied".into()));
            }
            let count = self.huge.contains(&guid).then_some(MAX_VOLUME_RECORDS + 1);
            Ok(mock(
                self.fail_read.contains(&guid).then_some("read failed"),
                count,
            ))
        };
        let space = |_: &NtfsVolume| Some((100 << 20, 90 << 20));
        let env = HelperEnv {
            volumes: &self.volumes,
            requests: queue,
            space: &space,
            clock: &self.clock,
            owner: &self.owner,
            attempts: &self.attempts,
            min_interval_secs: MIN_SNAPSHOT_INTERVAL_SECS,
        };
        run(&self.store, &src_for, &env)
    }

    fn snaps(&self, vol: &str) -> Vec<SnapMeta> {
        self.store.list(vol)
    }
}

#[test]
fn helper_drains_requests_and_dedups() {
    let h = Harness::new();
    let q = Queue::of(&[
        (&[C], Reason::Request),
        (&[C, DEV], Reason::Warning),
        (&[DEV, C], Reason::Daily),
    ])
    .push("9.json", Ok("garbage".into()));
    let out = h.run(&q);
    assert_eq!(out.requests_accepted, 3);
    assert_eq!(out.requests_rejected, 1);
    assert!(q.take(usize::MAX).is_empty(), "queue drained");
    // One read and one snapshot per volume, the strongest reason kept.
    assert_eq!(*h.opened.borrow(), vec![C.to_string(), DEV.to_string()]);
    for vol in [C, DEV] {
        let s = h.snaps(vol);
        assert_eq!(s.len(), 1, "{vol}");
        assert_eq!(s[0].reason, Reason::Warning);
        assert_eq!(s[0].taken_unix, NOW);
    }
    assert_eq!(out.taken.len(), 2);
    assert!(out.failed.is_empty());
}

/// A queue whose files arrive in batches: each `take` returns the next
/// one (as if written while the helper was busy), then nothing.
struct Arriving {
    batches: RefCell<std::collections::VecDeque<Queue>>,
    takes: std::cell::Cell<usize>,
}

impl Arriving {
    fn of(batches: Vec<Queue>) -> Self {
        Arriving {
            batches: RefCell::new(batches.into()),
            takes: std::cell::Cell::new(0),
        }
    }
}

impl RequestQueue for Arriving {
    fn take(&self, max: usize) -> Vec<(String, Result<String, String>)> {
        self.takes.set(self.takes.get() + 1);
        self.batches
            .borrow_mut()
            .pop_front()
            .map(|q| q.take(max))
            .unwrap_or_default()
    }
}

#[test]
fn rescan_never_snapshots_a_volume_twice_in_one_run() {
    // A clock before the build floor turns the interval limit off; the
    // one-snapshot-per-volume-per-run limit must still hold.
    let h = Harness::new();
    h.clock.set(1_250_000_000_000);
    let batch = || Queue::of(&[(&[C], Reason::Warning)]);
    let q = Arriving::of(vec![batch(), batch(), batch()]);
    let out = h.run_with(&q);
    assert_eq!(out.requests_accepted, 3);
    assert_eq!(*h.opened.borrow(), vec![C.to_string()], "one read of C:");
    assert_eq!(out.taken.len(), 1);
}

#[test]
fn requests_per_run_are_capped_across_passes() {
    let h = Harness::new();
    let many = || Queue::of(&vec![(&[C][..], Reason::Request); 200]);
    let q = Arriving::of(vec![many(), many(), many()]);
    let out = h.run_with(&q);
    let read = out.requests_accepted + out.requests_rejected;
    assert_eq!(read, MAX_REQUESTS_PER_RUN);
    assert_eq!(q.takes.get(), 2, "the budget ran out in pass 2");
}

#[test]
fn requests_arriving_during_a_run_are_drained_before_it_ends() {
    let h = Harness::new();
    let q = Arriving::of(vec![
        Queue::of(&[(&[C], Reason::Daily)]),
        Queue::of(&[(&[DEV], Reason::Warning)]),
    ]);
    let out = h.run_with(&q);
    assert_eq!(out.requests_accepted, 2);
    assert_eq!(h.snaps(C).len(), 1);
    assert_eq!(h.snaps(DEV)[0].reason, Reason::Warning);
    assert_eq!(q.takes.get(), 3, "rescanned until empty");
}

#[test]
fn rescans_stop_after_four_passes() {
    let h = Harness::new();
    let batch = || Queue::of(&[(&[C], Reason::Request)]);
    let q = Arriving::of((0..10).map(|_| batch()).collect());
    let out = h.run_with(&q);
    assert_eq!(q.takes.get(), MAX_REQUEST_PASSES);
    assert_eq!(out.requests_accepted, MAX_REQUEST_PASSES);
    assert_eq!(out.taken.len(), 1, "C: once, whatever the passes");
}

#[test]
fn helper_continues_after_one_volume_fails() {
    let mut h = Harness::new();
    h.fail_open = vec![C];
    let out = h.run(&Queue::of(&[(&[C, DEV], Reason::Request)]));
    assert_eq!(out.failed.len(), 1);
    assert_eq!(out.failed[0].0, VolumeId(C.into()));
    assert!(h.snaps(C).is_empty());
    assert_eq!(h.snaps(DEV).len(), 1);
}

#[test]
fn a_failed_mft_read_fails_only_that_volume() {
    let mut h = Harness::new();
    h.fail_read = vec![DEV];
    let out = h.run(&Queue::of(&[(&[C, DEV], Reason::Request)]));
    assert_eq!(
        out.failed,
        vec![(VolumeId(DEV.into()), "config error: read failed".into())]
    );
    assert_eq!(h.snaps(C).len(), 1);
    assert!(h.snaps(DEV).is_empty());
}

#[test]
fn rejected_requests_snapshot_nothing() {
    let h = Harness::new();
    let unknown = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\";
    let q = Queue::of(&[(&[unknown], Reason::Request)])
        .push("2.json", Err("has 2 hard links; left in place".into()));
    let out = h.run(&q);
    assert_eq!(out.requests_rejected, 2);
    assert!(h.opened.borrow().is_empty());
    assert!(out.taken.is_empty());
}

#[test]
fn folder_mounted_volume_is_read_by_guid_and_labelled_by_mount() {
    let h = Harness::new();
    h.run(&Queue::of(&[(&[DEV], Reason::Request)]));
    assert_eq!(*h.opened.borrow(), vec![DEV.to_string()]);
    let s = h.store.load(&h.snaps(DEV)[0]).unwrap();
    assert_eq!(s.mount, r"C:\dev\");
    let paths = s.tree.paths();
    assert!(paths.iter().any(|p| p == r"C:\dev\Users"), "{paths:?}");
    assert!(paths.iter().all(|p| p.starts_with(r"C:\dev\")), "{paths:?}");
    // `C:\dev\Users\me` is not the owner's profile (`C:\Users\me`): any
    // other `\Users\*` folder on any volume is aggregated.
    assert_eq!(s.tree.other_users_bytes, 3 << 20);
}

#[test]
fn snapshot_records_space_totals_and_owner_privacy() {
    let h = Harness::new();
    let out = h.run(&Queue::of(&[(&[C], Reason::Request)]));
    let s = h.store.load(&h.snaps(C)[0]).unwrap();
    assert_eq!((s.volume_total, s.volume_free), (100 << 20, 90 << 20));
    // The owner's profile is visible; bob's is one aggregate, unnamed.
    let paths = s.tree.paths();
    assert!(paths.iter().any(|p| p == r"C:\Users\me"), "{paths:?}");
    assert!(!paths.iter().any(|p| p.contains("bob")), "{paths:?}");
    assert_eq!(s.tree.other_users_bytes, 2 << 20);
    assert_eq!(s.tree.total_allocated, 3 << 20);
    let r = &out.taken[0];
    assert_eq!((r.records, r.torn, r.used), (7, 1, 10 << 20));
}

#[test]
fn recent_snapshot_rate_limits_the_volume() {
    let h = Harness::new();
    h.run(&Queue::of(&[(&[C], Reason::Request)]));
    h.clock
        .advance((MIN_SNAPSHOT_INTERVAL_SECS as u64 - 1) * 1000);
    let out = h.run(&Queue::of(&[(&[C, DEV], Reason::Warning)]));
    assert_eq!(out.rate_limited, vec![VolumeId(C.into())]);
    assert_eq!(h.snaps(C).len(), 1);
    assert_eq!(h.snaps(DEV).len(), 1);
    h.clock.advance(1000);
    let out = h.run(&Queue::of(&[(&[C], Reason::Warning)]));
    assert!(out.rate_limited.is_empty());
    assert_eq!(h.snaps(C).len(), 2);
}

#[test]
fn every_run_prunes_the_store() {
    let h = Harness::new();
    // One of C:'s four snapshots is past retention.
    for days in [60, 3, 2, 1] {
        h.store
            .save(&Snapshot {
                version: SNAPSHOT_VERSION,
                volume_id: C.into(),
                mount: r"C:\".into(),
                taken_unix: NOW - days * 86_400,
                reason: Reason::Daily,
                volume_total: 1,
                volume_free: 0,
                tree: Default::default(),
            })
            .unwrap();
    }
    let out = h.run(&Queue::of(&[]));
    assert_eq!(out.pruned, 1);
    assert_eq!(h.snaps(C).len(), 3);
}

#[test]
fn only_fixed_non_usb_ntfs_volumes_are_snapshottable() {
    let c = |id: &str, mount: &str, fs: Option<&str>, drive_type: u32, usb: bool| Candidate {
        id: VolumeId(id.into()),
        mount: mount.into(),
        fs: fs.map(str::to_string),
        drive_type,
        usb,
    };
    let got = ntfs_only(vec![
        c(C, r"C:\", Some("NTFS"), DRIVE_FIXED, false),
        c("e", r"E:\", Some("exFAT"), DRIVE_FIXED, false),
        c("f", r"F:\", Some("ReFS"), DRIVE_FIXED, false),
        c("g", r"G:\", None, DRIVE_FIXED, false),
        c("u", r"U:\", Some("NTFS"), DRIVE_REMOVABLE, false),
        c("h", r"H:\", Some("NTFS"), DRIVE_FIXED, true),
        c(DEV, r"C:\dev\", Some("NTFS"), DRIVE_FIXED, false),
    ]);
    assert_eq!(got, vols());
}

#[test]
fn oversized_mft_fails_only_that_volume() {
    let mut h = Harness::new();
    h.huge = vec![C];
    let out = h.run(&Queue::of(&[(&[C, DEV], Reason::Request)]));
    assert_eq!(out.failed.len(), 1);
    assert_eq!(out.failed[0].0, VolumeId(C.into()));
    assert!(
        out.failed[0].1.contains("not supported"),
        "{:?}",
        out.failed
    );
    assert_eq!(h.snaps(DEV).len(), 1);
}

#[test]
fn a_far_future_attempt_does_not_block_the_volume() {
    // The clock once jumped 10 years ahead while a run recorded C:.
    let h = Harness::new();
    let ten_years = 10 * 365 * 86_400;
    h.attempts.record(C, NOW + ten_years);
    let out = h.run(&Queue::of(&[(&[C], Reason::Request)]));
    assert!(out.rate_limited.is_empty());
    assert_eq!(h.snaps(C).len(), 1);
    assert_eq!(h.attempts.last(C), Some(NOW), "overwritten by this run");
    // Slightly ahead (within the interval) still counts as recent.
    h.attempts.record(DEV, NOW + 30);
    let out = h.run(&Queue::of(&[(&[DEV], Reason::Request)]));
    assert_eq!(out.rate_limited, vec![VolumeId(DEV.into())]);
}

#[test]
fn a_far_future_snapshot_does_not_block_the_volume() {
    let h = Harness::new();
    h.store
        .save(&Snapshot {
            version: SNAPSHOT_VERSION,
            volume_id: C.into(),
            mount: r"C:\".into(),
            taken_unix: NOW + 10 * 365 * 86_400,
            reason: Reason::Daily,
            volume_total: 1,
            volume_free: 0,
            tree: Default::default(),
        })
        .unwrap();
    let out = h.run(&Queue::of(&[(&[C], Reason::Request)]));
    assert!(out.rate_limited.is_empty());
}

#[test]
fn a_clock_before_the_build_floor_skips_the_rate_limit() {
    // 2009: no trustworthy "now", so no interval can be judged.
    let h = Harness::new();
    let y2009_ms = 1_250_000_000_000;
    h.clock.set(y2009_ms);
    h.attempts.record(C, 1_250_000_000 - 10);
    let out = h.run(&Queue::of(&[(&[C], Reason::Request)]));
    assert!(out.rate_limited.is_empty());
    assert_eq!(out.taken.len(), 1);
}

#[test]
fn a_failed_volume_is_rate_limited_like_a_snapshotted_one() {
    let mut h = Harness::new();
    h.fail_open = vec![C];
    h.run(&Queue::of(&[(&[C], Reason::Request)]));
    h.clock.advance(1000);
    let out = h.run(&Queue::of(&[(&[C], Reason::Request)]));
    assert_eq!(out.rate_limited, vec![VolumeId(C.into())]);
    assert_eq!(h.opened.borrow().len(), 1, "not re-read");
    h.clock.advance(MIN_SNAPSHOT_INTERVAL_SECS as u64 * 1000);
    h.run(&Queue::of(&[(&[C], Reason::Request)]));
    assert_eq!(h.opened.borrow().len(), 2);
}

#[test]
fn mount_inside_another_users_profile_is_labelled_by_guid() {
    let mut h = Harness::new();
    h.volumes = vec![NtfsVolume {
        id: VolumeId(DEV.into()),
        mount: r"C:\Users\bob\disk\".into(),
    }];
    let out = h.run(&Queue::of(&[(&[DEV], Reason::Request)]));
    let s = h.store.load(&h.snaps(DEV)[0]).unwrap();
    assert_eq!(s.mount, DEV);
    assert!(s.tree.paths().iter().all(|p| !p.contains("bob")));
    assert_eq!(out.taken[0].mount, DEV);
    let me = Some(r"C:\Users\me");
    assert_eq!(
        safe_mount_label(r"C:\Users\me\disk\", DEV, me),
        r"C:\Users\me\disk\"
    );
    assert_eq!(
        safe_mount_label(r"C:\Windows.old\Users\me\d\", DEV, me),
        DEV
    );
    assert_eq!(safe_mount_label(r"C:\dev\", DEV, me), r"C:\dev\");
}

#[test]
fn owner_json_parses_and_refuses_bad_sids() {
    let f =
        parse_owner_json(br#"{"sid":"S-1-5-21-1-2-3-1001","profile":"C:\\Users\\me"}"#).unwrap();
    assert_eq!(
        f,
        OwnerFile {
            sid: SID.into(),
            profile: Some(r"C:\Users\me".into())
        }
    );
    assert!(
        parse_owner_json(br#"{"sid":"S-1-5-21-1-2-3-1001"}"#)
            .unwrap()
            .profile
            .is_none()
    );
    for bad in [
        &br#"{"sid":"S-1-5-21-1)(A;;FA;;;WD"}"#[..],
        br#"{"sid":"S-1-5-18","profile":"x","extra":1}"#,
        br#"{"profile":"x"}"#,
        b"",
    ] {
        assert!(
            parse_owner_json(bad).is_err(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn stale_owner_profile_resolves_through_profile_list() {
    let file = |p: Option<&str>| OwnerFile {
        sid: SID.into(),
        profile: p.map(str::to_string),
    };
    let listed = |sid: &str| (sid == SID).then(|| r"C:\Users\renamed".to_string());
    let exists = |p: &str| p == r"C:\Users\renamed" || p == r"D:\Users\me";
    // Current: kept as written (another volume is fine).
    let o = resolve_owner(file(Some(r"D:\Users\me")), &listed, &exists);
    assert_eq!(o.profile.as_deref(), Some(r"D:\Users\me"));
    // Renamed account: the old folder is gone, ProfileList knows the new one.
    let o = resolve_owner(file(Some(r"C:\Users\old")), &listed, &exists);
    assert_eq!(o.profile.as_deref(), Some(r"C:\Users\renamed"));
    assert_eq!(o.sid.as_deref(), Some(SID));
    let o = resolve_owner(file(None), &listed, &exists);
    assert_eq!(o.profile.as_deref(), Some(r"C:\Users\renamed"));
    // Neither exists: no profile (every profile is aggregated).
    let o = resolve_owner(file(Some(r"C:\Users\old")), &|_| None, &exists);
    assert_eq!(o.profile, None);
}
