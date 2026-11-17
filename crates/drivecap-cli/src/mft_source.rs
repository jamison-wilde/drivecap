//! Raw `$MFT` reader for one NTFS volume (the helper's only volume access).
//!
//! [`MftSource`] is the seam (ADR-0002): [`Win32MftSource`] opens the
//! volume device read-only (administrators only), asks NTFS for its
//! geometry (`FSCTL_GET_NTFS_VOLUME_DATA`), finds `$MFT`'s own extents from
//! record 0 (or `FSCTL_GET_RETRIEVAL_POINTERS` when record 0 has an
//! `$ATTRIBUTE_LIST`), then streams those extents in [`CHUNK_BYTES`] reads,
//! handing each record to the caller as it arrives. The whole MFT is never
//! held: memory stays at one chunk however large the volume.
//!
//! Records arrive raw (sector tails still hold the update sequence); the
//! caller applies `drivecap_snap::mft::apply_fixups` and parses. The volume
//! is live, so torn records are expected and are the caller's to count.
//!
//! The pure parts ([`NtfsVolumeData::parse`], [`plan_chunks`],
//! [`each_record`], [`parse_retrieval_pointers`]) are unit-tested; the
//! Win32 reads were validated against this machine's C: and `C:\dev`.

use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

use drivecap_snap::mft::{
    SPARSE_LCN, VolumeGeometry, apply_fixups, parse_record, unnamed_data_runlist,
};
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    SetFilePointerEx,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS};
use windows::core::HSTRING;

use crate::error::{DrivecapError, DrivecapResult};

/// Bytes per `$MFT` read: a multiple of every NTFS cluster and record size.
pub const CHUNK_BYTES: u64 = 4 << 20;
/// Read buffers are aligned to this (volume reads need sector alignment;
/// 4096 covers 4Kn disks).
const BUFFER_ALIGN: usize = 4096;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
/// `NTFS_VOLUME_DATA_BUFFER` is 96 bytes; the extended part that may
/// follow is not needed.
const NTFS_VOLUME_DATA_LEN: usize = 96;

/// Trait seam over one volume's raw MFT (ADR-0002).
pub trait MftSource {
    /// The volume's geometry and its bytes per sector (for fixups).
    fn geometry(&self) -> DrivecapResult<(VolumeGeometry, u32 /* bytes per sector */)>;
    /// Stream every record slot of the MFT, in index order, as
    /// `f(index, raw record)`. The buffer is the reader's: valid only for
    /// the call, and the caller may fix it up in place.
    fn read_records(&mut self, f: &mut dyn FnMut(u64, &mut [u8])) -> DrivecapResult<()>;
    /// Record slots `read_records` will visit, when known up front (lets
    /// the caller size its tables once).
    fn record_count(&self) -> Option<u64> {
        None
    }
}

/// `\\?\Volume{…}\` → `\\?\Volume{…}`: the device path a volume handle is
/// opened with (the trailing `\` would open the root directory instead).
/// A folder-mounted volume (`C:\dev`) has no drive letter, so its GUID
/// path is the only way to reach it.
pub fn volume_device_path(volume_guid: &str) -> String {
    volume_guid.trim_end_matches('\\').to_string()
}

/// What `FSCTL_GET_NTFS_VOLUME_DATA` reports that the reader needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtfsVolumeData {
    /// Sector size in bytes.
    pub bytes_per_sector: u32,
    /// Cluster size in bytes.
    pub bytes_per_cluster: u32,
    /// MFT record size in bytes.
    pub record_size: u32,
    /// Bytes of `$MFT` in use (`MftValidDataLength`).
    pub mft_valid_bytes: u64,
    /// First cluster of `$MFT` (where record 0 lives).
    pub mft_start_lcn: u64,
}

impl NtfsVolumeData {
    /// Decode an `NTFS_VOLUME_DATA_BUFFER`, refusing sizes no NTFS volume
    /// has (powers of two; sector 512–64 KiB; cluster ≥ sector and ≤
    /// [`CHUNK_BYTES`]; record 512 B–64 KiB). A record larger than a cluster is
    /// "not supported" (`format /A:512` volumes).
    pub fn parse(buf: &[u8]) -> DrivecapResult<Self> {
        let bad = |what: &str| DrivecapError::Config(format!("NTFS volume data: {what}"));
        if buf.len() < NTFS_VOLUME_DATA_LEN {
            return Err(bad("too short"));
        }
        let u32_at = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
        let u64_at = |o: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&buf[o..o + 8]);
            u64::from_le_bytes(b)
        };
        let d = NtfsVolumeData {
            bytes_per_sector: u32_at(40),
            bytes_per_cluster: u32_at(44),
            record_size: u32_at(48),
            mft_valid_bytes: u64_at(56),
            mft_start_lcn: u64_at(64),
        };
        let pow2_in =
            |v: u32, lo: u32, hi: u64| v.is_power_of_two() && v >= lo && u64::from(v) <= hi;
        if !pow2_in(d.bytes_per_sector, 512, 65_536) {
            return Err(bad("bytes per sector"));
        }
        if !pow2_in(d.bytes_per_cluster, d.bytes_per_sector, CHUNK_BYTES) {
            return Err(bad("bytes per cluster"));
        }
        if !pow2_in(d.record_size, 512, 65_536) {
            return Err(bad("record size"));
        }
        if d.record_size > d.bytes_per_cluster {
            // Chunks and extents are cluster-aligned; a record bigger than
            // a cluster could straddle them and be lost silently.
            return Err(DrivecapError::Config(format!(
                "volume not supported: {} B MFT records on {} B clusters",
                d.record_size, d.bytes_per_cluster
            )));
        }
        if d.mft_valid_bytes < u64::from(d.record_size) || (d.mft_valid_bytes >> 62) != 0 {
            return Err(bad("MFT length"));
        }
        Ok(d)
    }

    /// The parser's view of these sizes.
    pub fn geometry(&self) -> VolumeGeometry {
        VolumeGeometry {
            bytes_per_cluster: self.bytes_per_cluster,
            record_size: self.record_size,
        }
    }
}

/// One read of the `$MFT` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// Offset of this chunk within `$MFT`.
    pub mft_offset: u64,
    /// Byte offset on the volume, or `None` for a sparse run (zeros).
    pub disk_offset: Option<u64>,
    /// Bytes to read (a multiple of the cluster size).
    pub len: u64,
}

/// Split `$MFT`'s extents (`(lcn, clusters)`, [`SPARSE_LCN`] for a hole)
/// into reads of at most `chunk` bytes, stopping once `mft_valid_bytes`
/// is covered (the last read rounded up to a whole cluster). Extents that
/// end early just leave the rest unread.
pub fn plan_chunks(
    runs: &[(i64, u64)],
    bytes_per_cluster: u64,
    mft_valid_bytes: u64,
    chunk: u64,
) -> DrivecapResult<Vec<Chunk>> {
    let overflow = || DrivecapError::Config("MFT extent overflows".into());
    let mut out = Vec::new();
    let mut vbyte = 0u64;
    for &(lcn, clusters) in runs {
        let run_bytes = clusters
            .checked_mul(bytes_per_cluster)
            .ok_or_else(overflow)?;
        let start = if lcn == SPARSE_LCN {
            None
        } else {
            let lcn = u64::try_from(lcn).map_err(|_| overflow())?;
            Some(lcn.checked_mul(bytes_per_cluster).ok_or_else(overflow)?)
        };
        let mut off = 0u64;
        while off < run_bytes && vbyte < mft_valid_bytes {
            let left = (mft_valid_bytes - vbyte).div_ceil(bytes_per_cluster) * bytes_per_cluster;
            let len = chunk.min(run_bytes - off).min(left);
            let disk_offset = match start {
                Some(s) => Some(s.checked_add(off).ok_or_else(overflow)?),
                None => None,
            };
            out.push(Chunk {
                mft_offset: vbyte,
                disk_offset,
                len,
            });
            off += len;
            vbyte = vbyte.checked_add(len).ok_or_else(overflow)?;
        }
        if vbyte >= mft_valid_bytes {
            break;
        }
    }
    Ok(out)
}

/// Bytes of `$MFT` the extents cover.
pub fn runs_cover(runs: &[(i64, u64)], bytes_per_cluster: u64) -> u64 {
    runs.iter()
        .map(|r| r.1.saturating_mul(bytes_per_cluster))
        .fold(0u64, u64::saturating_add)
}

/// Hand each whole record of `buf` (read at `mft_offset` within `$MFT`) to
/// `f(index, record)`, stopping at `mft_valid_bytes`.
pub fn each_record(
    buf: &mut [u8],
    mft_offset: u64,
    record_size: u32,
    mft_valid_bytes: u64,
    f: &mut dyn FnMut(u64, &mut [u8]),
) {
    let rs = u64::from(record_size);
    debug_assert_eq!(mft_offset % rs, 0, "chunk starts mid-record");
    for (i, rec) in buf.chunks_exact_mut(record_size as usize).enumerate() {
        let start = mft_offset + i as u64 * rs;
        if start + rs > mft_valid_bytes {
            break;
        }
        f(start / rs, rec);
    }
}

/// Decode one `RETRIEVAL_POINTERS_BUFFER` (`len` valid bytes) into
/// `(lcn, clusters)` extents ([`SPARSE_LCN`] for a hole) and the VCN after
/// the last one (where a follow-up call starts).
pub fn parse_retrieval_pointers(buf: &[u8]) -> DrivecapResult<(Vec<(i64, u64)>, i64)> {
    let bad = || DrivecapError::Config("bad retrieval pointers".into());
    let i64_at = |o: usize| -> DrivecapResult<i64> {
        let b = buf.get(o..o + 8).ok_or_else(bad)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(i64::from_le_bytes(a))
    };
    let count = buf.get(0..4).ok_or_else(bad)?;
    let count = u32::from_le_bytes([count[0], count[1], count[2], count[3]]) as usize;
    let mut prev = i64_at(8)?;
    let mut runs = Vec::with_capacity(count.min(4096));
    for i in 0..count {
        let next = i64_at(16 + i * 16)?;
        let lcn = i64_at(24 + i * 16)?;
        if next <= prev || prev < 0 {
            return Err(bad());
        }
        let lcn = if lcn < 0 { SPARSE_LCN } else { lcn };
        runs.push((lcn, (next - prev) as u64));
        prev = next;
    }
    Ok((runs, prev))
}

/// A heap buffer whose usable slice starts on a [`BUFFER_ALIGN`] boundary.
struct AlignedBuf {
    v: Vec<u8>,
    off: usize,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let v = vec![0u8; len + BUFFER_ALIGN];
        let off = (BUFFER_ALIGN - (v.as_ptr() as usize % BUFFER_ALIGN)) % BUFFER_ALIGN;
        AlignedBuf { v, off, len }
    }

    fn slice(&mut self, len: usize) -> &mut [u8] {
        let len = len.min(self.len);
        &mut self.v[self.off..self.off + len]
    }
}

/// Production [`MftSource`]: a read-only handle on the volume device.
pub struct Win32MftSource {
    handle: OwnedHandle,
    data: NtfsVolumeData,
    runs: Vec<(i64, u64)>,
    device: String,
}

impl Win32MftSource {
    /// Open `volume_device` (`\\?\Volume{…}`, see [`volume_device_path`])
    /// and locate `$MFT`. Needs an administrator (or SYSTEM) token.
    pub fn open(volume_device: &str) -> DrivecapResult<Self> {
        if !volume_device.starts_with(r"\\?\Volume{") || !volume_device.ends_with('}') {
            return Err(DrivecapError::Config(format!(
                "not a volume device path: {volume_device:?}"
            )));
        }
        let handle = open_handle(volume_device, GENERIC_READ, FILE_FLAGS_AND_ATTRIBUTES(0))?;
        let mut vd = [0u8; 128];
        let n = ioctl(raw(&handle), FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut vd)?;
        let data = NtfsVolumeData::parse(&vd[..n.min(vd.len())])?;
        let mut src = Win32MftSource {
            handle,
            data,
            runs: Vec::new(),
            device: volume_device.to_string(),
        };
        src.runs = src.mft_runs()?;
        Ok(src)
    }

    /// `$MFT`'s extents: from record 0's runlist, or from the file system
    /// when record 0 has an `$ATTRIBUTE_LIST` (later fragments live in
    /// extension records) or its runlist falls short.
    fn mft_runs(&self) -> DrivecapResult<Vec<(i64, u64)>> {
        let d = self.data;
        let geo = d.geometry();
        let len = d.record_size.max(d.bytes_per_cluster) as usize;
        let mut buf = AlignedBuf::new(len);
        let at = d
            .mft_start_lcn
            .checked_mul(u64::from(d.bytes_per_cluster))
            .ok_or_else(|| DrivecapError::Config("MFT start overflows".into()))?;
        let n = read_at(raw(&self.handle), at, buf.slice(len))?;
        let rec = buf
            .slice(n)
            .get_mut(..d.record_size as usize)
            .ok_or_else(|| DrivecapError::Config("short read of MFT record 0".into()))?;
        let bad = |e| DrivecapError::Config(format!("MFT record 0: {e}"));
        apply_fixups(rec, d.bytes_per_sector).map_err(bad)?;
        let has_list = parse_record(rec, 0, &geo)
            .map_err(bad)?
            .is_some_and(|r| r.has_attribute_list);
        let runs = unnamed_data_runlist(rec, &geo)
            .map_err(bad)?
            .unwrap_or_default();
        if !has_list && runs_cover(&runs, u64::from(d.bytes_per_cluster)) >= d.mft_valid_bytes {
            return Ok(runs);
        }
        match self.retrieval_pointers() {
            Ok(rp) if !rp.is_empty() => Ok(rp),
            Ok(_) => Ok(runs),
            Err(e) => {
                log::warn!(
                    "helper: $MFT retrieval pointers on {}: {e}; using record 0",
                    self.device
                );
                Ok(runs)
            }
        }
    }

    /// `FSCTL_GET_RETRIEVAL_POINTERS` on `<device>\$MFT`.
    fn retrieval_pointers(&self) -> DrivecapResult<Vec<(i64, u64)>> {
        let path = format!(r"{}\$MFT", self.device);
        let h = open_handle(&path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS)?;
        let mut out = vec![0u8; 64 * 1024];
        let mut runs = Vec::new();
        let mut vcn: i64 = 0;
        loop {
            let (n, more) = match ioctl(
                raw(&h),
                FSCTL_GET_RETRIEVAL_POINTERS,
                &vcn.to_le_bytes(),
                &mut out,
            ) {
                Ok(n) => (n, false),
                Err(DrivecapError::Win32(e)) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                    (out.len(), true)
                }
                Err(e) => return Err(e),
            };
            let (mut part, next) = parse_retrieval_pointers(&out[..n.min(out.len())])?;
            let progressed = next > vcn && !part.is_empty();
            runs.append(&mut part);
            if !more || !progressed {
                return Ok(runs);
            }
            vcn = next;
        }
    }
}

impl MftSource for Win32MftSource {
    fn geometry(&self) -> DrivecapResult<(VolumeGeometry, u32)> {
        Ok((self.data.geometry(), self.data.bytes_per_sector))
    }

    fn record_count(&self) -> Option<u64> {
        Some(self.data.mft_valid_bytes / u64::from(self.data.record_size))
    }

    fn read_records(&mut self, f: &mut dyn FnMut(u64, &mut [u8])) -> DrivecapResult<()> {
        let d = self.data;
        let bpc = u64::from(d.bytes_per_cluster);
        let cover = runs_cover(&self.runs, bpc);
        if cover < d.mft_valid_bytes {
            log::warn!(
                "helper: $MFT extents on {} cover {cover} of {} bytes; the rest is unread",
                self.device,
                d.mft_valid_bytes
            );
        }
        let chunks = plan_chunks(&self.runs, bpc, d.mft_valid_bytes, CHUNK_BYTES)?;
        let mut buf = AlignedBuf::new(CHUNK_BYTES as usize);
        for c in chunks {
            let len = c.len as usize;
            let n = match c.disk_offset {
                Some(at) => read_at(raw(&self.handle), at, buf.slice(len))?,
                None => {
                    buf.slice(len).fill(0);
                    len
                }
            };
            if n < len {
                log::warn!(
                    "helper: short $MFT read on {} ({n} of {len} bytes)",
                    self.device
                );
            }
            each_record(
                buf.slice(n),
                c.mft_offset,
                d.record_size,
                d.mft_valid_bytes,
                f,
            );
        }
        Ok(())
    }
}

fn raw(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn open_handle(
    path: &str,
    access: u32,
    flags: FILE_FLAGS_AND_ATTRIBUTES,
) -> DrivecapResult<OwnedHandle> {
    // SAFETY: the path string outlives the call; the handle is owned below.
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )?
    };
    // SAFETY: a fresh, valid handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(h.0) })
}

/// `DeviceIoControl` with no input when `inp` is empty; bytes written.
fn ioctl(h: HANDLE, code: u32, inp: &[u8], out: &mut [u8]) -> DrivecapResult<usize> {
    let mut n = 0u32;
    // SAFETY: the input/output pointers and lengths describe live slices.
    unsafe {
        DeviceIoControl(
            h,
            code,
            (!inp.is_empty()).then_some(inp.as_ptr().cast()),
            inp.len() as u32,
            Some(out.as_mut_ptr().cast()),
            out.len() as u32,
            Some(&mut n),
            None,
        )?;
    }
    Ok(n as usize)
}

/// Read into `buf` at byte `offset` of the volume; bytes read.
fn read_at(h: HANDLE, offset: u64, buf: &mut [u8]) -> DrivecapResult<usize> {
    let offset =
        i64::try_from(offset).map_err(|_| DrivecapError::Config("read offset overflows".into()))?;
    let mut n = 0u32;
    // SAFETY: synchronous handle; `buf` is a live, writable slice.
    unsafe {
        SetFilePointerEx(h, offset, None, FILE_BEGIN)?;
        ReadFile(h, Some(buf), Some(&mut n), None)?;
    }
    Ok(n as usize)
}

/// A scripted [`MftSource`] for tests.
#[cfg(test)]
pub mod test_mocks {
    use super::*;

    /// Serves `records` (raw, on-disk form) in order, or fails.
    pub struct MockMft {
        pub geo: VolumeGeometry,
        pub bytes_per_sector: u32,
        pub records: Vec<(u64, Vec<u8>)>,
        /// Fail `read_records` with this message.
        pub fail: Option<String>,
        /// What `record_count` reports.
        pub record_count: Option<u64>,
    }

    impl MftSource for MockMft {
        fn geometry(&self) -> DrivecapResult<(VolumeGeometry, u32)> {
            Ok((self.geo, self.bytes_per_sector))
        }

        fn read_records(&mut self, f: &mut dyn FnMut(u64, &mut [u8])) -> DrivecapResult<()> {
            if let Some(m) = &self.fail {
                return Err(DrivecapError::Config(m.clone()));
            }
            for (i, r) in &mut self.records {
                f(*i, r);
            }
            Ok(())
        }

        fn record_count(&self) -> Option<u64> {
            self.record_count
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_device_path_for_folder_mount() {
        // C:\dev has no drive letter: its volume is opened by GUID path,
        // without the trailing `\` (which would name the root directory).
        let guid = r"\\?\Volume{029a6e9c-dc40-4ace-9515-5d9caeb7f755}\";
        assert_eq!(
            volume_device_path(guid),
            r"\\?\Volume{029a6e9c-dc40-4ace-9515-5d9caeb7f755}"
        );
        assert_eq!(
            volume_device_path(&volume_device_path(guid)),
            volume_device_path(guid)
        );
    }

    #[test]
    fn open_refuses_anything_but_a_volume_device() {
        for p in [
            r"C:\",
            r"\\.\C:",
            r"\\.\PhysicalDrive0",
            r"\\?\Volume{x}\",
            r"C:\Windows\x",
        ] {
            assert!(Win32MftSource::open(p).is_err(), "{p}");
        }
    }

    fn volume_data(bps: u32, bpc: u32, rs: u32, valid: u64, lcn: u64) -> Vec<u8> {
        let mut b = vec![0u8; NTFS_VOLUME_DATA_LEN];
        b[40..44].copy_from_slice(&bps.to_le_bytes());
        b[44..48].copy_from_slice(&bpc.to_le_bytes());
        b[48..52].copy_from_slice(&rs.to_le_bytes());
        b[56..64].copy_from_slice(&valid.to_le_bytes());
        b[64..72].copy_from_slice(&lcn.to_le_bytes());
        b
    }

    #[test]
    fn ntfs_volume_data_decodes() {
        let d = NtfsVolumeData::parse(&volume_data(512, 4096, 1024, 3 << 30, 786_432)).unwrap();
        assert_eq!(
            d,
            NtfsVolumeData {
                bytes_per_sector: 512,
                bytes_per_cluster: 4096,
                record_size: 1024,
                mft_valid_bytes: 3 << 30,
                mft_start_lcn: 786_432,
            }
        );
        assert_eq!(d.geometry().record_size, 1024);
    }

    #[test]
    fn records_larger_than_a_cluster_are_not_supported() {
        // `format /A:512`: 1 KiB records on 512 B clusters would straddle
        // chunk and extent boundaries and be lost silently.
        let e = NtfsVolumeData::parse(&volume_data(512, 512, 1024, 1 << 20, 1)).unwrap_err();
        assert!(e.to_string().contains("not supported"), "{e}");
        assert!(NtfsVolumeData::parse(&volume_data(512, 1024, 1024, 1 << 20, 1)).is_ok());
        assert!(NtfsVolumeData::parse(&volume_data(4096, 4096, 4096, 1 << 20, 1)).is_ok());
    }

    #[test]
    fn impossible_ntfs_volume_data_is_refused() {
        for b in [
            volume_data(0, 4096, 1024, 1 << 20, 1),
            volume_data(500, 4096, 1024, 1 << 20, 1),
            volume_data(4096, 512, 1024, 1 << 20, 1),
            volume_data(512, 8 << 20, 1024, 1 << 20, 1),
            volume_data(512, 4096, 1000, 1 << 20, 1),
            volume_data(512, 4096, 1024, 0, 1),
            volume_data(512, 4096, 1024, u64::MAX, 1),
        ] {
            assert!(NtfsVolumeData::parse(&b).is_err(), "{b:?}");
        }
        assert!(NtfsVolumeData::parse(&[0u8; 50]).is_err());
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn chunks_follow_extents_and_stop_at_valid_length() {
        // 3 MiB at lcn 100 (cluster 4 KiB), then 6 MiB at lcn 5000;
        // valid 7 MiB + 100 bytes (rounded up to the cluster).
        let runs = [(100, 768), (5000, 1536)];
        let c = plan_chunks(&runs, 4096, 7 * MIB + 100, 4 * MIB).unwrap();
        assert_eq!(
            c,
            vec![
                Chunk {
                    mft_offset: 0,
                    disk_offset: Some(100 * 4096),
                    len: 3 * MIB
                },
                Chunk {
                    mft_offset: 3 * MIB,
                    disk_offset: Some(5000 * 4096),
                    len: 4 * MIB
                },
                Chunk {
                    mft_offset: 7 * MIB,
                    disk_offset: Some(5000 * 4096 + 4 * MIB),
                    len: 4096
                },
            ]
        );
    }

    #[test]
    fn sparse_extent_is_planned_without_a_disk_offset() {
        let c = plan_chunks(&[(SPARSE_LCN, 2), (9, 2)], 4096, 16_384, 4 * MIB).unwrap();
        assert_eq!(c[0].disk_offset, None);
        assert_eq!(
            c[1],
            Chunk {
                mft_offset: 8192,
                disk_offset: Some(9 * 4096),
                len: 8192
            }
        );
    }

    #[test]
    fn overflowing_extents_are_an_error_not_a_panic() {
        assert!(plan_chunks(&[(i64::MAX, 1)], 4096, MIB, 4 * MIB).is_err());
        assert!(plan_chunks(&[(1, u64::MAX)], 4096, MIB, 4 * MIB).is_err());
    }

    #[test]
    fn short_extents_cover_less_than_the_mft() {
        let runs = [(10, 2)];
        assert_eq!(runs_cover(&runs, 4096), 8192);
        let c = plan_chunks(&runs, 4096, MIB, 4 * MIB).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].len, 8192);
    }

    #[test]
    fn records_are_indexed_by_mft_offset_and_cut_at_valid_length() {
        let mut buf = vec![0u8; 4096];
        let mut seen = Vec::new();
        each_record(&mut buf, 8192, 1024, 8192 + 3 * 1024, &mut |i, r| {
            seen.push((i, r.len()))
        });
        assert_eq!(seen, vec![(8, 1024), (9, 1024), (10, 1024)]);
    }

    fn rp_buf(start: i64, extents: &[(i64, i64)]) -> Vec<u8> {
        let mut b = vec![0u8; 16 + 16 * extents.len()];
        b[0..4].copy_from_slice(&(extents.len() as u32).to_le_bytes());
        b[8..16].copy_from_slice(&start.to_le_bytes());
        for (i, (next, lcn)) in extents.iter().enumerate() {
            b[16 + i * 16..24 + i * 16].copy_from_slice(&next.to_le_bytes());
            b[24 + i * 16..32 + i * 16].copy_from_slice(&lcn.to_le_bytes());
        }
        b
    }

    #[test]
    fn retrieval_pointers_decode_to_extents() {
        let (runs, next) =
            parse_retrieval_pointers(&rp_buf(0, &[(16, 786_432), (20, -1), (50, 9)])).unwrap();
        assert_eq!(runs, vec![(786_432, 16), (SPARSE_LCN, 4), (9, 30)]);
        assert_eq!(next, 50);
    }

    #[test]
    fn bad_retrieval_pointers_are_an_error() {
        assert!(
            parse_retrieval_pointers(&rp_buf(10, &[(5, 1)])).is_err(),
            "VCN goes back"
        );
        let mut b = rp_buf(0, &[(5, 1)]);
        b[0] = 9; // claims 9 extents, holds 1
        assert!(parse_retrieval_pointers(&b).is_err());
        assert!(parse_retrieval_pointers(&[0u8; 3]).is_err());
    }

    #[test]
    fn aligned_buffer_is_aligned() {
        let mut b = AlignedBuf::new(8192);
        let s = b.slice(8192);
        assert_eq!(s.as_ptr() as usize % BUFFER_ALIGN, 0);
        assert_eq!(s.len(), 8192);
        assert_eq!(b.slice(1 << 30).len(), 8192);
    }
}
