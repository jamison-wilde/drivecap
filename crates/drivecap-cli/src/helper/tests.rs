use std::cell::RefCell;

use drivecap_snap::mft::VolumeGeometry;
use drivecap_snap::mft::testgen::{NonResident, RECORD_SIZE, RecordBuilder};
use drivecap_snap::snapshot::SnapMeta;
use drivecap_snap::store::test_mocks::MemStore;

use super::*;
use crate::clock::test_mocks::MockClock;
use crate::mft_source::test_mocks::MockMft;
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
    fn take(&self) -> Vec<(String, Result<String, String>)> {
        std::mem::take(&mut *self.0.borrow_mut())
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

fn mock(fail: Option<&str>) -> Box<dyn MftSource> {
    Box::new(MockMft {
        geo: VolumeGeometry {
            bytes_per_cluster: 4096,
            record_size: RECORD_SIZE as u32,
        },
        bytes_per_sector: 512,
        records: records(),
        fail: fail.map(str::to_string),
    })
}

struct Harness {
    store: MemStore,
    opened: RefCell<Vec<String>>,
    fail_open: Vec<&'static str>,
    fail_read: Vec<&'static str>,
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
            owner: Owner {
                sid: Some(SID.into()),
                profile: Some(r"C:\Users\me".into()),
            },
            volumes: vols(),
            clock: MockClock::new(NOW_MS),
        }
    }

    fn run(&self, queue: &Queue) -> HelperOutcome {
        let src_for = |guid: &str| -> DrivecapResult<Box<dyn MftSource>> {
            self.opened.borrow_mut().push(guid.to_string());
            if self.fail_open.contains(&guid) {
                return Err(DrivecapError::Config("access denied".into()));
            }
            Ok(mock(
                self.fail_read.contains(&guid).then_some("read failed"),
            ))
        };
        let space = |_: &NtfsVolume| Some((100 << 20, 90 << 20));
        let env = HelperEnv {
            volumes: &self.volumes,
            requests: queue,
            space: &space,
            clock: &self.clock,
            owner: &self.owner,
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
    assert!(q.take().is_empty(), "queue drained");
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
fn ntfs_only_keeps_ntfs_volumes() {
    let got = ntfs_only(vec![
        (VolumeId(C.into()), r"C:\".into(), Some("NTFS".into())),
        (VolumeId("e".into()), r"E:\".into(), Some("exFAT".into())),
        (VolumeId("f".into()), r"F:\".into(), Some("ReFS".into())),
        (VolumeId("g".into()), r"G:\".into(), None),
        (VolumeId(DEV.into()), r"C:\dev\".into(), Some("NTFS".into())),
    ]);
    assert_eq!(got, vols());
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
