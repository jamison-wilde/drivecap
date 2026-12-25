//! NTFS MFT `FILE` record parsing.
//!
//! The helper reads the raw `$MFT` in large chunks; each `record_size`
//! slice goes through [`apply_fixups`] (restores the sector tails the
//! update-sequence array protects) and then [`parse_record`], which pulls
//! out what tree aggregation needs: names and parents, the unnamed `$DATA`
//! stream's sizes, `$STANDARD_INFORMATION` times and attributes, and whether
//! the record is an extension of another or carries an `$ATTRIBUTE_LIST`.
//!
//! Input is untrusted: the volume can be written while it is read, so any
//! record may be torn or garbage. Every read is bounds-checked and every
//! failure is an [`MftError`]; nothing here panics on input.
//!
//! [`parse_runlist`] / [`unnamed_data_runlist`] decode data runs, used to
//! find `$MFT`'s own extents from record 0.

/// Synthetic record builder: unit tests here, and `drivecap-cli` tests
/// through the `testgen` feature.
#[cfg(any(test, feature = "testgen"))]
pub mod testgen;

/// Mask selecting the 48-bit record index from a file reference (the top
/// 16 bits are the sequence number).
const REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Smallest buffer that holds a `FILE` record header.
const HEADER_LEN: usize = 48;
const END_MARKER: u32 = 0xFFFF_FFFF;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;

const RECORD_IN_USE: u16 = 0x0001;
const RECORD_IS_DIR: u16 = 0x0002;

/// NTFS's compression-format mask (`ATTRIBUTE_FLAG_COMPRESSION_MASK`).
const ATTR_FLAG_COMPRESSION_MASK: u16 = 0x00FF;
const ATTR_FLAG_SPARSE: u16 = 0x8000;
/// Size of a non-resident attribute header without `total_allocated`.
const NONRES_HEADER_LEN: usize = 64;
/// End of the fixed record header fields; the update-sequence array starts
/// at or after it (0x2A on NTFS 3.0, 0x30 on 3.1).
const USA_MIN_OFFSET: usize = 0x28;

/// Seconds between 1601-01-01 (FILETIME epoch) and 1970-01-01.
const FILETIME_UNIX_OFFSET_S: i64 = 11_644_473_600;
const FILETIME_TICKS_PER_S: u64 = 10_000_000;

/// LCN reported by [`parse_runlist`] for a sparse run (no clusters on disk),
/// matching `FSCTL_GET_RETRIEVAL_POINTERS`' convention.
pub const SPARSE_LCN: i64 = -1;

/// Why a record or runlist could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MftError {
    /// The buffer ends before a field the record says is there.
    #[error("record truncated")]
    Truncated,
    /// The update-sequence array header is impossible for this record.
    #[error("invalid update sequence array")]
    BadUpdateSequence,
    /// A sector's tail does not match the update sequence number: the record
    /// was torn (written while being read) or is corrupt.
    #[error("update sequence mismatch in sector {sector}")]
    FixupMismatch {
        /// Zero-based sector (stride) index within the record.
        sector: usize,
    },
    /// The record header's offsets or lengths are inconsistent.
    #[error("invalid record header")]
    BadRecordHeader,
    /// An attribute at this byte offset is malformed.
    #[error("invalid attribute at offset {offset}")]
    BadAttribute {
        /// Byte offset of the attribute within the record.
        offset: usize,
    },
    /// A `$FILE_NAME` carries a namespace value outside 0..=3.
    #[error("unknown file name namespace {raw}")]
    UnknownNamespace {
        /// The raw namespace byte.
        raw: u8,
    },
    /// A data-run list is malformed.
    #[error("invalid runlist")]
    BadRunlist,
}

/// The volume parameters parsing needs (from `FSCTL_GET_NTFS_VOLUME_DATA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeGeometry {
    /// Cluster size in bytes.
    pub bytes_per_cluster: u32,
    /// MFT record size in bytes (usually 1024, 4096 on 4Kn volumes).
    pub record_size: u32,
}

/// `$FILE_NAME` namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    /// Case-sensitive POSIX name (also used for hard links).
    Posix,
    /// Long Win32 name with a separate DOS 8.3 alias.
    Win32,
    /// DOS 8.3 alias of a Win32 name.
    Dos,
    /// A name valid in both Win32 and DOS (no separate alias).
    Win32AndDos,
}

impl Namespace {
    fn from_raw(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Namespace::Posix),
            1 => Some(Namespace::Win32),
            2 => Some(Namespace::Dos),
            3 => Some(Namespace::Win32AndDos),
            _ => None,
        }
    }

    /// Sort key: Win32 names first, then POSIX, then DOS aliases.
    fn preference(self) -> u8 {
        match self {
            Namespace::Win32 | Namespace::Win32AndDos => 0,
            Namespace::Posix => 1,
            Namespace::Dos => 2,
        }
    }

    fn is_win32(self) -> bool {
        matches!(self, Namespace::Win32 | Namespace::Win32AndDos)
    }
}

/// One `$FILE_NAME` attribute: a name of this record inside one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    /// Parent directory's record index (48-bit, sequence number removed).
    pub parent_ref: u64,
    /// The name (UTF-16 decoded; unpaired surrogates become U+FFFD).
    pub name: String,
    /// Which namespace the name belongs to.
    pub namespace: Namespace,
}

/// Sizes of a record's unnamed `$DATA` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataSize {
    /// Bytes on disk of the VCN-0 fragment: its runlist's non-sparse
    /// clusters × cluster size (later fragments are in `other_allocated`);
    /// 0 for a resident stream (it lives in the record itself).
    pub allocated: u64,
    /// Logical file size. A sparse stream's `real` can far exceed
    /// `allocated` (and the volume).
    pub real: u64,
    /// The stream is stored inside the MFT record.
    pub resident: bool,
    /// The stream is sparse.
    pub sparse: bool,
    /// The stream is NTFS-compressed.
    pub compressed: bool,
}

/// `$STANDARD_INFORMATION` file attributes (`FILE_ATTRIBUTE_*` bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct AttrFlags(pub u32);

impl AttrFlags {
    /// `FILE_ATTRIBUTE_HIDDEN`.
    pub const HIDDEN: u32 = 0x0002;
    /// `FILE_ATTRIBUTE_SYSTEM`.
    pub const SYSTEM: u32 = 0x0004;
    /// `FILE_ATTRIBUTE_REPARSE_POINT`.
    pub const REPARSE_POINT: u32 = 0x0400;

    /// Hidden attribute set.
    pub fn is_hidden(self) -> bool {
        self.0 & Self::HIDDEN != 0
    }

    /// System attribute set.
    pub fn is_system(self) -> bool {
        self.0 & Self::SYSTEM != 0
    }

    /// The file or directory is a reparse point (junction, symlink, …).
    pub fn is_reparse_point(self) -> bool {
        self.0 & Self::REPARSE_POINT != 0
    }
}

/// What one in-use MFT `FILE` record says about its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    /// This record's 48-bit index in the MFT.
    pub ref_no: u64,
    /// The record's sequence number.
    pub seq: u16,
    /// Always `true` for a record returned by [`parse_record`] (free slots
    /// return `None`).
    pub in_use: bool,
    /// The record is a directory.
    pub is_dir: bool,
    /// For an extension record, the 48-bit index of its base record.
    pub base_ref: Option<u64>,
    /// For an extension record, the sequence number its base reference
    /// carries (`Some` exactly when `base_ref` is). An extension whose
    /// `base_seq` differs from the base record's `seq` is stale (left over
    /// from a reused slot) and must not be merged.
    pub base_seq: Option<u16>,
    /// `$FILE_NAME`s, Win32 names first, then POSIX, then DOS. A DOS alias is
    /// dropped when a Win32 name in the same parent exists; each remaining
    /// name in a distinct parent is a hard link.
    pub names: Vec<FileName>,
    /// Unnamed `$DATA` sizes, when this record holds the stream's first
    /// (VCN 0) fragment. Named streams are counted in `other_allocated`.
    pub data: Option<DataSize>,
    /// Bytes on disk of every other non-resident attribute fragment in this
    /// record (each fragment's runlist: non-sparse clusters × cluster size,
    /// later fragments of the unnamed stream included), summed saturating: named `$DATA` streams such as `WofCompressedData`,
    /// `$INDEX_ALLOCATION`, `$BITMAP`, `$EA`, `$LOGGED_UTILITY_STREAM`, a
    /// non-resident `$ATTRIBUTE_LIST`. A record's on-disk footprint is
    /// `data.allocated + other_allocated`.
    pub other_allocated: u64,
    /// The record carries an `$ATTRIBUTE_LIST` (its attributes are spread
    /// over extension records).
    pub has_attribute_list: bool,
    /// `$STANDARD_INFORMATION` file attributes (empty when absent, e.g. in an
    /// extension record).
    pub flags: AttrFlags,
    /// `$STANDARD_INFORMATION` last-modified time, Unix seconds.
    pub modified_unix: Option<i64>,
}

fn bytes<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N], MftError> {
    off.checked_add(N)
        .and_then(|end| b.get(off..end))
        .and_then(|s| <[u8; N]>::try_from(s).ok())
        .ok_or(MftError::Truncated)
}

fn u8_at(b: &[u8], off: usize) -> Result<u8, MftError> {
    b.get(off).copied().ok_or(MftError::Truncated)
}

fn u16_at(b: &[u8], off: usize) -> Result<u16, MftError> {
    bytes::<2>(b, off).map(u16::from_le_bytes)
}

fn u32_at(b: &[u8], off: usize) -> Result<u32, MftError> {
    bytes::<4>(b, off).map(u32::from_le_bytes)
}

fn u64_at(b: &[u8], off: usize) -> Result<u64, MftError> {
    bytes::<8>(b, off).map(u64::from_le_bytes)
}

fn slice_at(b: &[u8], off: usize, len: usize) -> Result<&[u8], MftError> {
    off.checked_add(len)
        .and_then(|end| b.get(off..end))
        .ok_or(MftError::Truncated)
}

/// Apply the update-sequence fixups of one `FILE` record in place.
///
/// The stride is derived from the record's own update-sequence count
/// (`record.len() / (count - 1)`, 512 on every NTFS seen so far) and must not
/// exceed `bytes_per_sector`. A buffer that is not a `FILE` record (zeroed
/// free slot, `BAAD`) is left alone and returns `Ok` — [`parse_record`] then
/// reports it as `None`. On error the record is unchanged.
pub fn apply_fixups(record: &mut [u8], bytes_per_sector: u32) -> Result<(), MftError> {
    if record.get(0..4) != Some(b"FILE".as_slice()) {
        return Ok(());
    }
    let usa_off = usize::from(u16_at(record, 4)?);
    let usa_count = usize::from(u16_at(record, 6)?);
    let sectors = usa_count
        .checked_sub(1)
        .filter(|&n| n > 0)
        .ok_or(MftError::BadUpdateSequence)?;
    if !record.len().is_multiple_of(sectors) {
        return Err(MftError::BadUpdateSequence);
    }
    let stride = record.len() / sectors;
    if stride < 2 || stride > bytes_per_sector as usize {
        return Err(MftError::BadUpdateSequence);
    }
    // The array must sit in the header: after the fixed fields, before the
    // first attribute, inside the first sector.
    let usa_end = usa_off + usa_count * 2;
    let first_attr = usize::from(u16_at(record, 20)?);
    if usa_off % 2 != 0 || usa_off < USA_MIN_OFFSET || usa_end > first_attr || usa_end > stride {
        return Err(MftError::BadUpdateSequence);
    }
    let usa: Vec<u8> = slice_at(record, usa_off, usa_count * 2)
        .map_err(|_| MftError::BadUpdateSequence)?
        .to_vec();
    let usn = slice_at(&usa, 0, 2)?;
    for sector in 0..sectors {
        let tail = (sector + 1) * stride - 2;
        if slice_at(record, tail, 2)? != usn {
            return Err(MftError::FixupMismatch { sector });
        }
    }
    for sector in 0..sectors {
        let tail = (sector + 1) * stride - 2;
        let orig = slice_at(&usa, 2 + sector * 2, 2)?;
        record
            .get_mut(tail..tail + 2)
            .ok_or(MftError::Truncated)?
            .copy_from_slice(orig);
    }
    Ok(())
}

/// The record header fields parsing needs.
struct Header {
    flags: u16,
    seq: u16,
    /// Full 64-bit base reference (index + sequence number).
    base_ref: u64,
}

/// Validate a fixed-up record's header and call `f(offset, attribute)` for
/// each attribute. `Ok(None)` for a non-`FILE` record.
fn walk_record<'a>(
    buf: &'a [u8],
    geo: &VolumeGeometry,
    mut f: impl FnMut(usize, &'a [u8]) -> Result<(), MftError>,
) -> Result<Option<Header>, MftError> {
    let rec = buf
        .get(..geo.record_size as usize)
        .ok_or(MftError::Truncated)?;
    if rec.len() < HEADER_LEN {
        return Err(MftError::Truncated);
    }
    if rec.get(0..4) != Some(b"FILE".as_slice()) {
        return Ok(None);
    }
    let header = Header {
        seq: u16_at(rec, 16)?,
        flags: u16_at(rec, 22)?,
        base_ref: u64_at(rec, 32)?,
    };
    if header.flags & RECORD_IN_USE == 0 {
        return Ok(Some(header));
    }
    let first = usize::from(u16_at(rec, 20)?);
    let used = u32_at(rec, 24)? as usize;
    if used > rec.len() || first < HEADER_LEN || first >= used {
        return Err(MftError::BadRecordHeader);
    }
    let rec = rec.get(..used).ok_or(MftError::BadRecordHeader)?;
    let mut off = first;
    loop {
        let bad = MftError::BadAttribute { offset: off };
        let ty = u32_at(rec, off).map_err(|_| bad.clone())?;
        if ty == END_MARKER {
            return Ok(Some(header));
        }
        let len = u32_at(rec, off + 4).map_err(|_| bad.clone())? as usize;
        if len < 16 {
            return Err(bad);
        }
        let attr = slice_at(rec, off, len).map_err(|_| bad.clone())?;
        f(off, attr).map_err(|_| bad)?;
        off += len;
    }
}

/// A resident attribute's value bytes.
fn resident_value(attr: &[u8]) -> Result<&[u8], MftError> {
    let len = u32_at(attr, 16)? as usize;
    let off = usize::from(u16_at(attr, 20)?);
    slice_at(attr, off, len)
}

fn is_nonresident(attr: &[u8]) -> Result<bool, MftError> {
    Ok(u8_at(attr, 8)? != 0)
}

fn is_named(attr: &[u8]) -> Result<bool, MftError> {
    Ok(u8_at(attr, 9)? != 0)
}

fn filetime_to_unix(ft: u64) -> Option<i64> {
    if ft == 0 {
        return None;
    }
    i64::try_from(ft / FILETIME_TICKS_PER_S)
        .ok()
        .map(|s| s - FILETIME_UNIX_OFFSET_S)
}

fn parse_file_name(value: &[u8]) -> Result<FileName, MftError> {
    let parent_ref = u64_at(value, 0)? & REF_MASK;
    let name_len = usize::from(u8_at(value, 64)?);
    let namespace = Namespace::from_raw(u8_at(value, 65)?).ok_or(MftError::UnknownNamespace {
        raw: u8_at(value, 65)?,
    })?;
    let raw = slice_at(value, 66, name_len * 2)?;
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    Ok(FileName {
        parent_ref,
        name: String::from_utf16_lossy(&units),
        namespace,
    })
}

/// A non-resident attribute's runlist offset, validated to lie after the
/// header and inside the attribute.
fn runlist_offset(attr: &[u8]) -> Result<usize, MftError> {
    let run_off = usize::from(u16_at(attr, 32)?);
    if run_off < NONRES_HEADER_LEN || run_off >= attr.len() {
        return Err(MftError::Truncated);
    }
    Ok(run_off)
}

/// Where a non-resident attribute's fixed header ends: the name offset for
/// a named attribute (the name follows the header), else the runlist
/// offset.
fn nonresident_header_end(attr: &[u8]) -> Result<usize, MftError> {
    let run_off = runlist_offset(attr)?;
    if !is_named(attr)? {
        return Ok(run_off);
    }
    let name_off = usize::from(u16_at(attr, 10)?);
    if name_off < NONRES_HEADER_LEN || name_off > run_off {
        return Err(MftError::Truncated);
    }
    Ok(name_off)
}

/// Sizes of one non-resident attribute fragment.
///
/// `allocated` is this fragment's own runlist: the clusters of its
/// non-sparse runs × `bytes_per_cluster`. Each fragment (VCN 0 or later,
/// in the base or an extension record) owns distinct runs, so summing
/// fragments counts every cluster once. The header's `allocated_length`
/// and `total_allocated` are not used: `$BadClus:$Bad` carries the whole
/// volume as `allocated_length` with no sparse flag, and one sparse run.
/// `real` comes from the header of the VCN-0 fragment (0 for later ones).
/// A runlist that does not decode is an error (the record is unparsed).
fn nonresident_sizes(attr: &[u8], bytes_per_cluster: u32) -> Result<DataSize, MftError> {
    let flags = u16_at(attr, 12)?;
    // Validates the header / name layout before the runlist is read.
    nonresident_header_end(attr)?;
    let real = if u64_at(attr, 16)? == 0 {
        u64_at(attr, 48)?
    } else {
        0
    };
    Ok(DataSize {
        allocated: runlist_allocated(attr, bytes_per_cluster)?,
        real,
        resident: false,
        sparse: flags & ATTR_FLAG_SPARSE != 0,
        compressed: flags & ATTR_FLAG_COMPRESSION_MASK != 0,
    })
}

/// Bytes on disk of this fragment's runlist: non-sparse clusters ×
/// `bytes_per_cluster` (saturating).
fn runlist_allocated(attr: &[u8], bytes_per_cluster: u32) -> Result<u64, MftError> {
    let runs = attr
        .get(runlist_offset(attr)?..)
        .ok_or(MftError::Truncated)?;
    Ok(parse_runlist(runs)?
        .iter()
        .filter(|(lcn, _)| *lcn != SPARSE_LCN)
        .fold(0u64, |acc, (_, n)| {
            acc.saturating_add(n.saturating_mul(u64::from(bytes_per_cluster)))
        }))
}

/// Sizes of a resident unnamed `$DATA` attribute (no clusters).
fn resident_data(attr: &[u8]) -> Result<Option<DataSize>, MftError> {
    let real = u32_at(attr, 16)?;
    resident_value(attr)?;
    Ok(Some(DataSize {
        allocated: 0,
        real: u64::from(real),
        resident: true,
        sparse: false,
        compressed: false,
    }))
}

/// Order names Win32-first and drop DOS aliases shadowed by a Win32 name in
/// the same parent.
fn tidy_names(mut names: Vec<FileName>) -> Vec<FileName> {
    let win32_parents: Vec<u64> = names
        .iter()
        .filter(|n| n.namespace.is_win32())
        .map(|n| n.parent_ref)
        .collect();
    names.retain(|n| n.namespace != Namespace::Dos || !win32_parents.contains(&n.parent_ref));
    names.sort_by_key(|n| n.namespace.preference());
    names
}

/// Parse one fixed-up (see [`apply_fixups`]) MFT record of `geo.record_size`
/// bytes at MFT index `index`.
///
/// `Ok(None)` when the slot is not a `FILE` record or is not in use. Any
/// malformed header or attribute is an error; the caller counts the record
/// as unresolved and carries on.
pub fn parse_record(
    buf: &[u8],
    index: u64,
    geo: &VolumeGeometry,
) -> Result<Option<FileRecord>, MftError> {
    let mut names = Vec::new();
    let mut data = None;
    let mut has_attribute_list = false;
    let mut flags = AttrFlags::default();
    let mut modified_unix = None;
    let mut other_allocated: u64 = 0;
    let header = walk_record(buf, geo, |_, attr| {
        let ty = u32_at(attr, 0)?;
        let unnamed_data = ty == ATTR_DATA && !is_named(attr)?;
        if is_nonresident(attr)? {
            let sizes = nonresident_sizes(attr, geo.bytes_per_cluster)?;
            // The unnamed stream's VCN-0 fragment is the file's `data`;
            // every other fragment adds its own runs.
            if unnamed_data && data.is_none() && u64_at(attr, 16)? == 0 {
                data = Some(sizes);
            } else {
                other_allocated = other_allocated.saturating_add(sizes.allocated);
            }
        }
        match ty {
            ATTR_STANDARD_INFORMATION if !is_nonresident(attr)? => {
                let v = resident_value(attr)?;
                modified_unix = filetime_to_unix(u64_at(v, 8)?);
                flags = AttrFlags(u32_at(v, 32)?);
            }
            ATTR_ATTRIBUTE_LIST => has_attribute_list = true,
            ATTR_FILE_NAME if !is_nonresident(attr)? => {
                names.push(parse_file_name(resident_value(attr)?)?);
            }
            ATTR_DATA if unnamed_data && data.is_none() && !is_nonresident(attr)? => {
                data = resident_data(attr)?
            }
            _ => {}
        }
        Ok(())
    })?;
    let Some(header) = header else {
        return Ok(None);
    };
    if header.flags & RECORD_IN_USE == 0 {
        return Ok(None);
    }
    Ok(Some(FileRecord {
        ref_no: index & REF_MASK,
        seq: header.seq,
        in_use: true,
        is_dir: header.flags & RECORD_IS_DIR != 0,
        base_ref: (header.base_ref != 0).then_some(header.base_ref & REF_MASK),
        base_seq: (header.base_ref != 0).then_some((header.base_ref >> 48) as u16),
        names: tidy_names(names),
        data,
        other_allocated,
        has_attribute_list,
        flags,
        modified_unix,
    }))
}

/// Read a little-endian integer of `len` (1..=8) bytes, sign-extending when
/// `signed`.
fn read_varint(b: &[u8], len: usize, signed: bool) -> Option<i64> {
    let raw = b.get(..len)?;
    let mut v: u64 = 0;
    for (i, byte) in raw.iter().enumerate() {
        v |= u64::from(*byte) << (8 * i);
    }
    let last = *raw.last()?;
    if signed && len < 8 && last & 0x80 != 0 {
        v |= u64::MAX << (8 * len);
    }
    Some(v as i64)
}

/// Decode a data-run list into `(lcn, clusters)` pairs; a sparse run has
/// lcn [`SPARSE_LCN`].
///
/// Stops at the `0x00` terminator (or the end of `attr_value`). A run whose
/// size fields are invalid or truncated, or whose LCN goes negative or
/// overflows, is an error.
pub fn parse_runlist(attr_value: &[u8]) -> Result<Vec<(i64, u64)>, MftError> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    let mut off = 0usize;
    while let Some(&head) = attr_value.get(off) {
        if head == 0 {
            break;
        }
        let len_size = usize::from(head & 0x0F);
        let off_size = usize::from(head >> 4);
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return Err(MftError::BadRunlist);
        }
        off += 1;
        let rest = attr_value.get(off..).ok_or(MftError::BadRunlist)?;
        let clusters = read_varint(rest, len_size, false).ok_or(MftError::BadRunlist)? as u64;
        off += len_size;
        if off_size == 0 {
            runs.push((SPARSE_LCN, clusters));
            continue;
        }
        let rest = attr_value.get(off..).ok_or(MftError::BadRunlist)?;
        let delta = read_varint(rest, off_size, true).ok_or(MftError::BadRunlist)?;
        off += off_size;
        lcn = lcn.checked_add(delta).ok_or(MftError::BadRunlist)?;
        if lcn < 0 {
            return Err(MftError::BadRunlist);
        }
        runs.push((lcn, clusters));
    }
    Ok(runs)
}

/// The decoded runlist of a fixed-up record's unnamed non-resident `$DATA`
/// fragment starting at VCN 0 (record 0 → `$MFT`'s own extents). `Ok(None)`
/// when the record has none (free, not `FILE`, resident data, or only a
/// later fragment).
///
/// Only this record's fragment is returned; when record 0 carries an
/// `$ATTRIBUTE_LIST`, later fragments live in extension records and the
/// caller falls back to `FSCTL_GET_RETRIEVAL_POINTERS`.
pub fn unnamed_data_runlist(
    buf: &[u8],
    geo: &VolumeGeometry,
) -> Result<Option<Vec<(i64, u64)>>, MftError> {
    let mut found = None;
    let header = walk_record(buf, geo, |_, attr| {
        if found.is_none()
            && u32_at(attr, 0)? == ATTR_DATA
            && !is_named(attr)?
            && is_nonresident(attr)?
            && u64_at(attr, 16)? == 0
        {
            let run_off = runlist_offset(attr)?;
            let runs = attr.get(run_off..).ok_or(MftError::Truncated)?;
            found = Some(parse_runlist(runs)?);
        }
        Ok(())
    })?;
    match header {
        Some(h) if h.flags & RECORD_IN_USE != 0 => Ok(found),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::testgen::{NonResident, RECORD_SIZE, RecordBuilder, STRIDE, USN};
    use super::*;

    const GEO: VolumeGeometry = VolumeGeometry {
        bytes_per_cluster: 4096,
        record_size: RECORD_SIZE as u32,
    };

    fn parse(b: &RecordBuilder) -> FileRecord {
        parse_record(&b.build(), 40, &GEO)
            .expect("valid record parses")
            .expect("in-use FILE record")
    }

    /// 2024-01-01T00:00:00Z as a FILETIME.
    const FT_2024: u64 = 133_485_408_000_000_000;

    fn full_record() -> RecordBuilder {
        RecordBuilder::file()
            .std_info(FT_2024, 0x20)
            .file_name(5, "PROGRA~1.TXT", 2)
            .file_name(5, &"long name ".repeat(20), 1)
            .attribute_list()
            .nonresident_data(NonResident {
                flags: 0x8000,
                total_allocated: Some(4096),
                ..NonResident::default()
            })
    }

    #[test]
    fn fixups_restore_sector_tails() {
        let b = full_record();
        let mem = b.build();
        let mut disk = b.build_on_disk();
        assert_eq!(disk[STRIDE - 2..STRIDE], USN.to_le_bytes());
        assert_ne!(disk, mem, "the long name crosses a sector tail");
        apply_fixups(&mut disk, 512).expect("fixups apply");
        assert_eq!(disk, mem);
    }

    #[test]
    fn fixup_mismatch_is_error() {
        let mut disk = full_record().build_on_disk();
        disk[RECORD_SIZE - 1] ^= 0xFF;
        let before = disk.clone();
        assert!(matches!(
            apply_fixups(&mut disk, 512),
            Err(MftError::FixupMismatch { .. })
        ));
        assert_eq!(disk, before, "a torn record is left untouched");
    }

    #[test]
    fn update_sequence_array_outside_header_is_error() {
        for (usa_off, why) in [
            (49u16, "odd"),
            (0x20, "inside fixed header"),
            (54, "overlaps attributes"),
        ] {
            let mut disk = full_record().build_on_disk();
            disk[4..6].copy_from_slice(&usa_off.to_le_bytes());
            assert_eq!(
                apply_fixups(&mut disk, 512),
                Err(MftError::BadUpdateSequence),
                "{why}"
            );
        }
    }

    #[test]
    fn unknown_namespace_is_its_own_error() {
        let mut v = vec![0u8; 66];
        v[65] = 9;
        assert_eq!(
            parse_file_name(&v),
            Err(MftError::UnknownNamespace { raw: 9 })
        );
    }

    #[test]
    fn non_file_record_is_skipped() {
        let mut zero = vec![0u8; RECORD_SIZE];
        assert!(apply_fixups(&mut zero, 512).is_ok());
        assert!(parse_record(&zero, 3, &GEO).expect("ok").is_none());
    }

    #[test]
    fn not_in_use_record_is_none() {
        let r = RecordBuilder::file()
            .file_name(5, "gone.txt", 1)
            .not_in_use()
            .build();
        assert!(parse_record(&r, 3, &GEO).expect("ok").is_none());
    }

    #[test]
    fn parses_dir_and_file_names_prefers_win32() {
        let dir = parse(
            &RecordBuilder::dir()
                .seq(9)
                .file_name(5, "posix-link", 0)
                .file_name(77, "Win32 Name", 1),
        );
        assert!(dir.is_dir);
        assert!(dir.in_use);
        assert_eq!(dir.ref_no, 40);
        assert_eq!(dir.seq, 9);
        assert_eq!(dir.names.len(), 2, "a POSIX name is a hard link, kept");
        assert_eq!(dir.names[0].name, "Win32 Name");
        assert_eq!(dir.names[0].namespace, Namespace::Win32);
        assert_eq!(dir.names[0].parent_ref, 77, "sequence bits masked off");
        assert_eq!(dir.names[1].namespace, Namespace::Posix);

        let file = parse(&RecordBuilder::file().file_name(12, "a.txt", 3));
        assert!(!file.is_dir);
        assert_eq!(file.names[0].name, "a.txt");
        assert_eq!(file.names[0].namespace, Namespace::Win32AndDos);
    }

    #[test]
    fn dos_only_name_skipped_when_win32_present() {
        let both = parse(&RecordBuilder::dir().file_name(5, "PROGRA~1", 2).file_name(
            5,
            "Program Files",
            1,
        ));
        assert_eq!(both.names.len(), 1);
        assert_eq!(both.names[0].name, "Program Files");

        let dos_only = parse(&RecordBuilder::file().file_name(5, "ODD~1", 2));
        assert_eq!(dos_only.names.len(), 1, "a lone DOS name is still a name");
        assert_eq!(dos_only.names[0].namespace, Namespace::Dos);
    }

    #[test]
    fn nonresident_data_sizes() {
        let plain = parse(&RecordBuilder::file().nonresident_data(NonResident::default()));
        assert_eq!(
            plain.data,
            Some(DataSize {
                allocated: 8192,
                real: 5000,
                resident: false,
                sparse: false,
                compressed: false
            })
        );

        let sparse = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 1 << 40,
            real: 1 << 40,
            flags: 0x8000,
            total_allocated: Some(4096),
            // 1 real cluster, then a 2^20-cluster hole.
            runlist: &[0x11, 0x01, 0x10, 0x03, 0x00, 0x00, 0x10],
            ..NonResident::default()
        }));
        let s = sparse.data.expect("data");
        assert!(s.sparse && !s.compressed);
        assert_eq!(s.allocated, 4096, "sparse counts its real runs");
        assert_eq!(s.real, 1 << 40);

        let compressed = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 65536,
            real: 60000,
            flags: 0x0001,
            total_allocated: Some(12288),
            // 3 real clusters, 13-cluster hole.
            runlist: &[0x11, 0x03, 0x10, 0x01, 0x0D],
            ..NonResident::default()
        }));
        let c = compressed.data.expect("data");
        assert!(c.compressed && !c.sparse);
        assert_eq!(c.allocated, 12288);
    }

    #[test]
    fn named_streams_ignored() {
        let r = parse(
            &RecordBuilder::file()
                .resident_data("Zone.Identifier", 26)
                .nonresident_data(NonResident {
                    name: "$Bad",
                    allocated: 1 << 40,
                    ..NonResident::default()
                }),
        );
        assert_eq!(r.data, None, "data is the unnamed stream only");
        assert_eq!(
            r.other_allocated, 8192,
            "named streams count in other_allocated (their runlist)"
        );
    }

    #[test]
    fn wof_compressed_file_counts_its_named_stream() {
        let r = parse(
            &RecordBuilder::file()
                .nonresident_data(NonResident {
                    allocated: 1 << 20,
                    real: 1 << 20,
                    flags: 0x8000,
                    total_allocated: Some(0),
                    runlist: &[0x02, 0x00, 0x01],
                    ..NonResident::default()
                })
                .nonresident_data(NonResident {
                    name: "WofCompressedData",
                    allocated: 40_960,
                    real: 38_000,
                    runlist: &[0x11, 0x0A, 0x20],
                    ..NonResident::default()
                }),
        );
        assert_eq!(r.data.expect("data").allocated, 0, "sparse stub");
        assert_eq!(r.other_allocated, 40_960);
    }

    #[test]
    fn directory_index_allocation_counted() {
        let r = parse(
            &RecordBuilder::dir()
                .nonresident_data(NonResident {
                    ty: 0xA0,
                    name: "$I30",
                    allocated: 3 * 4096,
                    ..NonResident::default()
                })
                .nonresident_data(NonResident {
                    ty: 0xB0,
                    name: "$I30",
                    allocated: 4096,
                    ..NonResident::default()
                }),
        );
        assert_eq!(r.data, None);
        assert_eq!(r.other_allocated, 4 * 4096);
    }

    #[test]
    fn sparse_named_stream_counts_total_allocated_not_real() {
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            name: "$Bad",
            allocated: 1 << 40,
            real: 1 << 40,
            flags: 0x8000,
            total_allocated: Some(8192),
            ..NonResident::default()
        }));
        assert_eq!(r.other_allocated, 8192);
    }

    #[test]
    fn named_sparse_stream_with_64_byte_header_skips_total_allocated() {
        // No total_allocated field: the name sits at +64, where a naive read
        // of total_allocated would pick up the name's UTF-16 as bytes.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            name: "$Bad",
            allocated: 1 << 30,
            real: 1 << 40,
            flags: 0x8000,
            total_allocated: None,
            ..NonResident::default()
        }));
        // The default runlist holds 2 clusters.
        assert_eq!(r.other_allocated, 8192, "the runlist, not name bytes");
    }

    #[test]
    fn bad_clus_style_sparse_stream_counts_only_allocated_runs() {
        // `$BadClus:$Bad` on a real volume: named, sparse, 64-byte header
        // (no total_allocated), allocated_length = the whole volume, one
        // sparse run. It occupies nothing.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            name: "$Bad",
            allocated: 549 << 30,
            real: 549 << 30,
            flags: 0x8000,
            total_allocated: None,
            runlist: &[0x03, 0x00, 0x00, 0x89],
            ..NonResident::default()
        }));
        assert_eq!(r.other_allocated, 0);
        // A sparse stream with one real run: only that run's clusters.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 1 << 30,
            flags: 0x8000,
            total_allocated: None,
            // 3 clusters at lcn 0x10, then a 0x40-cluster hole.
            runlist: &[0x11, 0x03, 0x10, 0x01, 0x40],
            ..NonResident::default()
        }));
        assert_eq!(r.data.expect("data").allocated, 3 * 4096);
    }

    #[test]
    fn unnamed_sparse_stream_with_64_byte_header_skips_total_allocated() {
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            flags: 0x8000,
            total_allocated: None,
            ..NonResident::default()
        }));
        let d = r.data.expect("record still parses");
        assert!(d.sparse);
        assert_eq!(d.allocated, 8192, "from the runlist's 2 clusters");
    }

    #[test]
    fn other_allocated_counts_continuation_fragments_by_their_runs() {
        // Each fragment owns distinct runs: a later fragment's 2 clusters
        // are its own, counted once.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            name: "s",
            start_vcn: 100,
            ..NonResident::default()
        }));
        assert_eq!(r.other_allocated, 8192);
    }

    #[test]
    fn bad_clus_without_sparse_flag_counts_only_allocated_runs() {
        // The real `$BadClus:$Bad`: attribute flags 0, allocated_length the
        // whole volume, one sparse run.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            name: "$Bad",
            allocated: 549 << 30,
            real: 549 << 30,
            flags: 0,
            runlist: &[0x03, 0x00, 0x00, 0x89],
            ..NonResident::default()
        }));
        assert_eq!(r.other_allocated, 0);
    }

    #[test]
    fn data_split_across_base_and_extension_sums_each_fragment_once() {
        // Header claims 10 clusters; the base holds VCN 0-1 (2 clusters),
        // the extension VCN 2-4 (3 clusters).
        let base = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 10 * 4096,
            real: 5 * 4096,
            runlist: &[0x11, 0x02, 0x10],
            ..NonResident::default()
        }));
        let ext = parse(
            &RecordBuilder::file()
                .extension_of(40, 1)
                .nonresident_data(NonResident {
                    start_vcn: 2,
                    allocated: 10 * 4096,
                    runlist: &[0x11, 0x03, 0x30],
                    ..NonResident::default()
                }),
        );
        let d = base.data.expect("base data");
        assert_eq!((d.allocated, d.real), (8192, 5 * 4096));
        assert_eq!(ext.other_allocated, 12_288);
        let mut b = crate::tree::TreeBuilder::new(r"C:\");
        let mut base = base;
        base.names = vec![FileName {
            parent_ref: 5,
            name: "f".into(),
            namespace: Namespace::Win32,
        }];
        b.add(base);
        b.add(ext);
        let t = b.finish(&crate::tree::BuildOpts::default());
        assert_eq!(t.total_allocated, 20_480);
    }

    #[test]
    fn compressed_stream_counts_only_real_runs() {
        // 4 real clusters then a 12-cluster hole (one compression unit);
        // total_allocated is not trusted over the runlist.
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 16 * 4096,
            flags: 0x0001,
            total_allocated: Some(99 << 20),
            runlist: &[0x11, 0x04, 0x10, 0x01, 0x0C],
            ..NonResident::default()
        }));
        let d = r.data.expect("data");
        assert!(d.compressed);
        assert_eq!(d.allocated, 4 * 4096);
    }

    #[test]
    fn any_compression_format_bit_counts_as_compressed() {
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            allocated: 65536,
            flags: 0x0002,
            total_allocated: Some(4096),
            runlist: &[0x11, 0x01, 0x10, 0x01, 0x0F],
            ..NonResident::default()
        }));
        let d = r.data.expect("data");
        assert!(d.compressed);
        assert_eq!(d.allocated, 4096);
    }

    #[test]
    fn nonresident_runlist_offset_inside_header_is_error() {
        let mut r = RecordBuilder::file()
            .nonresident_data(NonResident::default())
            .build();
        // The only attribute starts at 56; runlist offset at +32.
        r[56 + 32..56 + 34].copy_from_slice(&16u16.to_le_bytes());
        assert!(parse_record(&r, 3, &GEO).is_err());
        assert!(unnamed_data_runlist(&r, &GEO).is_err());
    }

    #[test]
    fn continuation_fragment_has_no_size() {
        let r = parse(&RecordBuilder::file().nonresident_data(NonResident {
            start_vcn: 100,
            ..NonResident::default()
        }));
        assert_eq!(r.data, None, "sizes live only in the VCN-0 fragment");
    }

    #[test]
    fn resident_data_counts_zero_allocated() {
        let r = parse(&RecordBuilder::file().resident_data("", 300));
        assert_eq!(
            r.data,
            Some(DataSize {
                allocated: 0,
                real: 300,
                resident: true,
                sparse: false,
                compressed: false
            })
        );
    }

    #[test]
    fn extension_record_reports_base_ref() {
        let ext = parse(&RecordBuilder::file().extension_of(42, 3));
        assert_eq!(ext.base_ref, Some(42));
        assert_eq!(
            ext.base_seq,
            Some(3),
            "base sequence kept to spot stale extensions"
        );
        let base = parse(&RecordBuilder::file());
        assert_eq!(base.base_ref, None);
        assert_eq!(base.base_seq, None);
    }

    #[test]
    fn attribute_list_flagged() {
        assert!(parse(&RecordBuilder::file().attribute_list()).has_attribute_list);
        assert!(!parse(&RecordBuilder::file()).has_attribute_list);
    }

    #[test]
    fn standard_information_gives_modified_and_flags() {
        let r = parse(&RecordBuilder::file().std_info(FT_2024, 0x0402));
        assert_eq!(r.modified_unix, Some(1_704_067_200));
        assert!(r.flags.is_hidden());
        assert!(r.flags.is_reparse_point());
        assert!(!r.flags.is_system());
        let bare = parse(&RecordBuilder::file());
        assert_eq!(bare.modified_unix, None);
        assert_eq!(bare.flags, AttrFlags::default());
    }

    #[test]
    fn runlist_decodes_signed_offsets() {
        // len 0x18 @ 0x5634; len 0x10 @ -0x10 relative; sparse len 4; end.
        let b = [
            0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xF0, 0x01, 0x04, 0x00, 0xEE,
        ];
        assert_eq!(
            parse_runlist(&b).expect("valid"),
            vec![(0x5634, 0x18), (0x5624, 0x10), (SPARSE_LCN, 4)]
        );
        assert!(parse_runlist(&[0x21, 0x18, 0x34]).is_err(), "truncated run");
        assert!(parse_runlist(&[0x11, 0x01, 0x80]).is_err(), "negative LCN");
        assert!(parse_runlist(&[]).expect("empty").is_empty());
    }

    #[test]
    fn unnamed_data_runlist_locates_extents() {
        let r = RecordBuilder::file()
            .resident_data("named", 8)
            .nonresident_data(NonResident {
                runlist: &[0x21, 0x18, 0x34, 0x56],
                ..NonResident::default()
            })
            .build();
        assert_eq!(
            unnamed_data_runlist(&r, &GEO).expect("ok"),
            Some(vec![(0x5634, 0x18)])
        );
        let later = RecordBuilder::file()
            .nonresident_data(NonResident {
                start_vcn: 9,
                ..NonResident::default()
            })
            .build();
        assert_eq!(
            unnamed_data_runlist(&later, &GEO).expect("ok"),
            None,
            "only the VCN-0 fragment"
        );
        let resident = RecordBuilder::file().resident_data("", 8).build();
        assert_eq!(unnamed_data_runlist(&resident, &GEO).expect("ok"), None);
    }

    /// Fixed-seed xorshift64 so failures reproduce.
    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn exercise(mem: &[u8], disk: &[u8]) {
        let geo_n = VolumeGeometry {
            bytes_per_cluster: 4096,
            record_size: mem.len() as u32,
        };
        let _ = parse_record(mem, 7, &GEO);
        let _ = parse_record(mem, 7, &geo_n);
        let _ = unnamed_data_runlist(mem, &geo_n);
        let mut d = disk.to_vec();
        let _ = apply_fixups(&mut d, 512);
        let _ = parse_record(&d, 7, &geo_n);
        let _ = parse_runlist(mem);
    }

    #[test]
    fn corrupt_and_truncated_records_never_panic() {
        let b = full_record();
        let mem = b.build();
        let disk = b.build_on_disk();
        for n in 0..=mem.len() {
            exercise(&mem[..n], &disk[..n]);
        }
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            let (mut m, mut d) = (mem.clone(), disk.clone());
            for _ in 0..=(rng.next() % 4) {
                let at = (rng.next() % mem.len() as u64) as usize;
                let v = rng.next() as u8;
                m[at] = v;
                d[at] = v;
            }
            exercise(&m, &d);
        }
        for _ in 0..5_000 {
            let len = (rng.next() % 40) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let _ = parse_runlist(&bytes);
        }
    }
}
