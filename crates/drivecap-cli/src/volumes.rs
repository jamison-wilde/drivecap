//! Volume enumeration, selection and local free-space query.
//!
//! The pure core is [`select`]: given the connected volumes, the resolved
//! `extraPaths` and the config, it decides which volumes are watched. The
//! Win32 adapter [`Win32Volumes`] produces the [`RawVolume`] inputs behind
//! the [`VolumeSource`] seam; [`query_free`] reads one volume's free bytes.
//!
//! Volumes are enumerated by GUID, so a volume mounted only in a folder
//! (`C:\dev` with no drive letter) is listed like a lettered one; extra
//! paths follow junctions and symlinks to the volume of their target.
//!
//! Local volumes are keyed by volume GUID path (`\\?\Volume{…}\`) so a rule
//! follows a USB device across drive letters; network folders have no GUID
//! and are keyed by [`normalize_network`] of their path.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    BusTypeUsb, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW, FindNextVolumeW,
    FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW, GetFinalPathNameByHandleW,
    GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    GetVolumePathNamesForVolumeNameW, OPEN_EXISTING, VOLUME_NAME_DOS,
};
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
};
use windows_core::PCWSTR;

use crate::config::{Config, VolumeId};

/// `GetDriveTypeW` result for removable media (USB sticks, card readers).
pub const DRIVE_REMOVABLE: u32 = 2;
/// `GetDriveTypeW` result for fixed disks (internal and USB HDDs alike).
pub const DRIVE_FIXED: u32 = 3;
/// `GetDriveTypeW` result for network drives.
pub const DRIVE_REMOTE: u32 = 4;

/// Labels for volumes without a name of their own (Explorer's wording).
const LOCAL_LABEL: &str = "Local Disk";
const USB_LABEL: &str = "USB Drive";

/// How a volume's free space is queried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeKind {
    /// Local volume — cheap query, safe on the UI thread.
    Local,
    /// Network folder — may hang; probe on a worker thread.
    Network,
}

/// Storage bus of the device backing a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bus {
    Usb,
    Other,
}

/// A watched volume, as the rest of the app sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub id: VolumeId,
    pub kind: VolumeKind,
    /// Path handed to [`query_free`] (`C:\`, `C:\mnt\data\`, `\\nas\builds`).
    pub root: String,
    /// `"C:"`, or `""` for mount points and network folders.
    pub letter: String,
    /// `"Windows"`, `"\\nas\builds"`, `"C:\dev"`.
    pub label: String,
    /// `DRIVE_REMOVABLE` or on a USB bus.
    pub removable: bool,
}

/// A volume as reported by a [`VolumeSource`], before selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawVolume {
    pub id: VolumeId,
    pub root: String,
    pub letter: String,
    pub label: String,
    /// `GetDriveTypeW` result: [`DRIVE_REMOVABLE`], [`DRIVE_FIXED`], [`DRIVE_REMOTE`], …
    pub drive_type: u32,
    pub bus: Bus,
}

/// Seam over the OS volume list (ADR-0002).
pub trait VolumeSource {
    /// Every connected fixed or removable volume with a mount path: drive
    /// letters and folder mount points (`C:\dev\`) alike.
    fn connected(&self) -> Vec<RawVolume>;
    /// Resolves a configured extra path to the volume that holds it; a
    /// network path (UNC or mapped drive letter) resolves to a
    /// [`DRIVE_REMOTE`] volume keyed by [`normalize_network`] without
    /// touching the share. The extra's `label` is the configured path.
    /// `None` when the path cannot be resolved. Local paths may touch
    /// slow local media (e.g. spin up a parked disk).
    fn resolve_path(&self, path: &str) -> Option<RawVolume>;
}

// ── Pure core ─────────────────────────────────────────────────────────────────

/// Network key: lowercase, without trailing `\`.
pub fn normalize_network(path: &str) -> String {
    path.trim_end_matches('\\').to_lowercase()
}

/// The [`RawVolume`] for a network folder (or mapped network drive path).
pub fn network_raw(path: &str) -> RawVolume {
    let key = normalize_network(path);
    RawVolume {
        id: VolumeId(key.clone()),
        root: key.clone(),
        letter: String::new(),
        label: key,
        drive_type: DRIVE_REMOTE,
        bus: Bus::Other,
    }
}

/// Chooses the watched volumes: defaults + opt-ins − disabled, then extras
/// collapsed by id. Connected volumes come first (lettered by letter, then
/// folder mounts by path), then extras in config order.
pub fn select(raw: &[RawVolume], extras: &[RawVolume], cfg: &Config) -> Vec<VolumeInfo> {
    let mut connected: Vec<&RawVolume> = raw.iter().filter(|r| watched(r, cfg)).collect();
    connected.sort_by(|a, b| mount_order(a).cmp(&mount_order(b)));
    let mut seen: HashSet<&VolumeId> = HashSet::new();
    let mut out = Vec::new();
    for r in connected.into_iter().chain(extras) {
        if cfg.entry_enabled(&r.id) == Some(false) {
            continue;
        }
        if !seen.insert(&r.id) {
            // Debug, not info: select runs on every rescan.
            log::debug!("volumes: extra path {} collapsed into {}", r.label, r.id.0);
            continue;
        }
        out.push(VolumeInfo {
            id: r.id.clone(),
            kind: if r.drive_type == DRIVE_REMOTE {
                VolumeKind::Network
            } else {
                VolumeKind::Local
            },
            root: r.root.clone(),
            letter: r.letter.clone(),
            label: r.label.clone(),
            removable: is_removable(r),
        });
    }
    out
}

fn is_removable(r: &RawVolume) -> bool {
    r.drive_type == DRIVE_REMOVABLE || r.bus == Bus::Usb
}

/// Whether a connected volume is watched: the config entry wins, else
/// internal fixed volumes (plus USB/removable with `includeUsb`).
fn watched(r: &RawVolume, cfg: &Config) -> bool {
    cfg.entry_enabled(&r.id).unwrap_or_else(|| {
        if is_removable(r) {
            cfg.include_usb
        } else {
            r.drive_type == DRIVE_FIXED
        }
    })
}

/// `path` without a `\\?\` / `\\.\` prefix that only wraps an ordinary
/// path: `\\?\UNC\srv\share` → `\\srv\share`, `\\?\Z:\x` → `Z:\x`. Other
/// device paths (`\\?\Volume{…}\`, `\\.\C:`) come back unchanged.
pub fn strip_device_prefix(path: &str) -> String {
    let b = path.as_bytes();
    if !(b.starts_with(br"\\?\") || b.starts_with(br"\\.\")) {
        return path.to_string();
    }
    // The prefixes are ASCII, so slicing after them is a char boundary.
    let rest = &path[4..];
    let r = rest.as_bytes();
    if r.len() >= 4 && r[..4].eq_ignore_ascii_case(br"UNC\") {
        return format!(r"\\{}", &rest[4..]);
    }
    if r.len() >= 3 && r[0].is_ascii_alphabetic() && &r[1..3] == br":\" {
        return rest.to_string();
    }
    path.to_string()
}

/// The `\\server\share…` form of a network path (`\\…`, `\\?\UNC\…` or
/// `\\.\UNC\…`); other `\\?\` and `\\.\` device paths are local. Mapped
/// drive letters are detected at runtime, not here.
pub fn network_path(path: &str) -> Option<String> {
    let path = strip_device_prefix(path);
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") {
        return None;
    }
    path.starts_with(r"\\").then_some(path)
}

/// `Some('Z')` when `path` starts with a drive letter and colon.
fn drive_letter_prefix(path: &str) -> Option<char> {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        .then(|| char::from(b[0].to_ascii_uppercase()))
}

/// A display label: the volume name, else a device-class default.
pub fn display_label(name: &str, drive_type: u32, bus: Bus) -> String {
    if !name.is_empty() {
        name.to_string()
    } else if drive_type == DRIVE_REMOVABLE || bus == Bus::Usb {
        USB_LABEL.to_string()
    } else {
        LOCAL_LABEL.to_string()
    }
}

// ── Win32 adapter ─────────────────────────────────────────────────────────────

/// Makes media errors (empty card-reader slot, ejected disc) fail the
/// call instead of raising the system "no disk in drive" modal. Call once
/// at process start, before any volume query. Keeps existing mode bits.
pub fn suppress_critical_error_dialogs() {
    let quiet = SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX;
    // SAFETY: no pointers; only changes this process's error mode.
    let prev = unsafe { SetErrorMode(quiet) };
    // SAFETY: as above; restores the previous bits alongside ours.
    unsafe { SetErrorMode(prev | quiet) };
}

/// The OS queries behind [`Win32Volumes`], so enumeration and path
/// resolution run against a fake in tests (ADR-0002). Roots and mount
/// points end in `\`.
trait VolumeApi {
    /// Every volume GUID path (`\\?\Volume{…}\`) on the machine.
    fn volumes(&self) -> Vec<String>;
    /// Where a volume is mounted: drive roots and folder mount points.
    fn mount_paths(&self, guid: &str) -> Vec<String>;
    /// `GetDriveTypeW` of a root or mount point.
    fn drive_type(&self, root: &str) -> u32;
    /// Volume name (possibly empty); `None` when the volume cannot be read.
    fn volume_name(&self, root: &str) -> Option<String>;
    /// GUID path of the volume mounted at `mount`.
    fn volume_guid(&self, mount: &str) -> Option<String>;
    /// The mount point holding `path`, by walking its components; links
    /// in the path are not followed.
    fn volume_path_name(&self, path: &str) -> Option<String>;
    /// `path` with every junction, symlink and mount resolved, in DOS
    /// form (`\\?\C:\dev\x`, `\\?\UNC\srv\share`); `None` when it cannot
    /// be opened (missing path, no DOS name).
    fn final_path(&self, path: &str) -> Option<String>;
    /// Storage bus behind `\\.\C:` or a GUID path without trailing `\`.
    fn bus(&self, device: &str) -> Bus;
}

/// Production [`VolumeSource`].
pub struct Win32Volumes;

impl VolumeSource for Win32Volumes {
    fn connected(&self) -> Vec<RawVolume> {
        connected_with(&Win32Api)
    }

    fn resolve_path(&self, configured: &str) -> Option<RawVolume> {
        resolve_with(&Win32Api, configured)
    }
}

/// Every mounted fixed or removable volume, lettered ones first (by
/// letter), then folder mounts (by path). A volume with no mount path at
/// all (recovery, system reserved) is skipped.
fn connected_with(api: &dyn VolumeApi) -> Vec<RawVolume> {
    let mut out: Vec<RawVolume> = api
        .volumes()
        .into_iter()
        .filter_map(|guid| {
            let paths = api.mount_paths(&guid);
            let Some(primary) = primary_mount(&paths) else {
                log::debug!("volumes: {guid} has no mount path; skipped");
                return None;
            };
            local_volume(api, guid, primary)
        })
        .collect();
    out.sort_by(|a, b| mount_order(a).cmp(&mount_order(b)));
    out
}

/// [`VolumeSource::resolve_path`]: network forms first (never touched),
/// then the volume that finally holds the path, links followed.
fn resolve_with(api: &dyn VolumeApi, configured: &str) -> Option<RawVolume> {
    // `\\?\Z:\…` must reach the mapped-drive check below as `Z:\…`.
    let stripped = strip_device_prefix(configured);
    let path = stripped.as_str();
    if let Some(unc) = network_path(path) {
        return Some(network_raw(&unc));
    }
    // Mapped drives first: opening or walking a path on a disconnected
    // mapped drive stalls on the network; GetDriveTypeW does not.
    if let Some(letter) = drive_letter_prefix(path)
        && api.drive_type(&format!("{letter}:\\")) == DRIVE_REMOTE
    {
        return Some(network_raw(path));
    }
    // A junction or symlink counts against its target's volume.
    let target = api.final_path(path).map(|p| strip_device_prefix(&p));
    if let Some(unc) = target.as_deref().and_then(network_path) {
        return Some(network_raw(&unc));
    }
    let at = target.as_deref().unwrap_or(path);
    let Some(mount) = api.volume_path_name(at) else {
        log::warn!("volumes: cannot resolve extra path {path}");
        return None;
    };
    if api.drive_type(&mount) == DRIVE_REMOTE {
        return Some(network_raw(path));
    }
    let guid = api.volume_guid(&mount)?;
    let paths = api.mount_paths(&guid);
    let primary = primary_mount(&paths).unwrap_or(&mount).clone();
    let mut vol = local_volume(api, guid, &primary)?;
    vol.label = configured.to_string();
    Some(vol)
}

/// The fixed or removable volume `guid`, mounted at `primary`, or `None`
/// for other drive types and volumes [`skip_reason`] rejects. Call
/// [`suppress_critical_error_dialogs`] first so empty slots fail quietly.
fn local_volume(api: &dyn VolumeApi, guid: String, primary: &str) -> Option<RawVolume> {
    let dtype = api.drive_type(primary);
    if dtype != DRIVE_FIXED && dtype != DRIVE_REMOVABLE {
        return None;
    }
    let name = api.volume_name(primary);
    if let Some(why) = skip_reason(dtype, name.as_deref()) {
        log::debug!("volumes: {primary} {why}; skipped");
        return None;
    }
    let name = name.unwrap_or_default();
    let letter = drive_root_letter(primary);
    let (bus, label) = match letter {
        Some(l) => {
            let bus = api.bus(&format!(r"\\.\{l}:"));
            (bus, display_label(&name, dtype, bus))
        }
        None => (
            api.bus(guid.trim_end_matches('\\')),
            folder_label(primary, &name),
        ),
    };
    Some(RawVolume {
        id: VolumeId(guid),
        root: primary.to_string(),
        letter: letter.map(|l| format!("{l}:")).unwrap_or_default(),
        label,
        drive_type: dtype,
        bus,
    })
}

/// Where a volume is reached: its drive root if it has a letter, else its
/// first folder mount point.
fn primary_mount(paths: &[String]) -> Option<&String> {
    paths
        .iter()
        .find(|p| drive_root_letter(p).is_some())
        .or(paths.first())
}

/// Row label for a folder-mounted volume: the mount path, plus the volume
/// name when it adds something (`C:\dev`, `C:\mnt\data (Archive)`); a
/// name that just repeats the folder (`dev` at `C:\dev`) is left off.
fn folder_label(mount: &str, name: &str) -> String {
    let path = mount.trim_end_matches('\\');
    let folder = path.rsplit('\\').next().unwrap_or(path);
    if name.is_empty() || name.eq_ignore_ascii_case(folder) {
        path.to_string()
    } else {
        format!("{path} ({name})")
    }
}

/// Sort key: lettered volumes by letter, then folder mounts by path.
fn mount_order(r: &RawVolume) -> (bool, &str, &str) {
    (r.letter.is_empty(), &r.letter, &r.root)
}

/// Why a fixed or removable volume whose volume-info query returned
/// `name` is left out of the scan, or `None` to keep it. A failed query
/// means an empty slot (an empty card reader still has a GUID) or an
/// unreadable fixed volume (locked BitLocker, failing disk), which would
/// otherwise sit on the card as a permanent "?" row.
fn skip_reason(drive_type: u32, name: Option<&str>) -> Option<&'static str> {
    match name {
        Some(_) => None,
        None if drive_type == DRIVE_REMOVABLE => Some("has no media"),
        None => Some("is unreadable (locked or failing)"),
    }
}

/// `Some('C')` when `mount` is exactly a drive root like `C:\`.
fn drive_root_letter(mount: &str) -> Option<char> {
    let b = mount.as_bytes();
    (b.len() == 3 && b[0].is_ascii_alphabetic() && &b[1..] == b":\\")
        .then(|| char::from(b[0].to_ascii_uppercase()))
}

/// Production [`VolumeApi`]: thin wrappers over the Win32 calls below.
struct Win32Api;

impl VolumeApi for Win32Api {
    fn volumes(&self) -> Vec<String> {
        volume_guids()
    }
    fn mount_paths(&self, guid: &str) -> Vec<String> {
        mount_paths(guid)
    }
    fn drive_type(&self, root: &str) -> u32 {
        drive_type(root)
    }
    fn volume_name(&self, root: &str) -> Option<String> {
        volume_name(root)
    }
    fn volume_guid(&self, mount: &str) -> Option<String> {
        volume_guid(mount)
    }
    fn volume_path_name(&self, path: &str) -> Option<String> {
        volume_path_name(path)
    }
    fn final_path(&self, path: &str) -> Option<String> {
        final_path(path)
    }
    fn bus(&self, device: &str) -> Bus {
        bus_type(device)
    }
}

/// Every volume GUID path, via `FindFirstVolumeW` / `FindNextVolumeW`.
fn volume_guids() -> Vec<String> {
    let mut buf = [0u16; 260];
    // SAFETY: `buf` is a valid writable slice; the handle is closed below.
    let handle = match unsafe { FindFirstVolumeW(&mut buf) } {
        Ok(h) => h,
        Err(e) => {
            log::warn!("volumes: FindFirstVolumeW failed: {e}");
            return Vec::new();
        }
    };
    let mut out = vec![from_wide(&buf)];
    // SAFETY: `handle` is a live find handle; `buf` as above.
    while unsafe { FindNextVolumeW(handle, &mut buf) }.is_ok() {
        out.push(from_wide(&buf));
    }
    // SAFETY: `handle` came from FindFirstVolumeW and is closed once.
    if let Err(e) = unsafe { FindVolumeClose(handle) } {
        log::debug!("volumes: FindVolumeClose failed: {e}");
    }
    out
}

/// Mount paths of `guid` (`C:\`, `C:\dev\`), from the NUL-separated list
/// `GetVolumePathNamesForVolumeNameW` returns. Empty on failure.
fn mount_paths(guid: &str) -> Vec<String> {
    let w = wide(guid);
    let mut len = 0u32;
    // SAFETY: `w` is NUL-terminated; a null buffer only asks for the size.
    let _ = unsafe { GetVolumePathNamesForVolumeNameW(PCWSTR(w.as_ptr()), None, &mut len) };
    if len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` chars as the call above asked for.
    let res =
        unsafe { GetVolumePathNamesForVolumeNameW(PCWSTR(w.as_ptr()), Some(&mut buf), &mut len) };
    if let Err(e) = res {
        log::debug!("volumes: no mount paths for {guid}: {e}");
        return Vec::new();
    }
    buf.split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// `path` with links resolved (see [`VolumeApi::final_path`]). Opened
/// with no access rights and backup semantics so directories open too.
fn final_path(path: &str) -> Option<String> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated; the handle is closed below.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            log::debug!("volumes: open {path} failed: {e}");
            return None;
        }
    };
    let mut buf = [0u16; 1024];
    // SAFETY: `handle` is live; `buf` is a valid writable slice.
    let n = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, VOLUME_NAME_DOS) } as usize;
    // SAFETY: `handle` came from a successful CreateFileW and is closed once.
    if let Err(e) = unsafe { CloseHandle(handle) } {
        log::debug!("volumes: close {path} failed: {e}");
    }
    if n == 0 || n >= buf.len() {
        log::debug!("volumes: no final path for {path}");
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n]))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn drive_type(root: &str) -> u32 {
    let w = wide(root);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) }
}

/// The mount point (with trailing `\`) of the volume containing `path`.
fn volume_path_name(path: &str) -> Option<String> {
    let w = wide(path);
    let mut buf = [0u16; 1024];
    // SAFETY: `w` is NUL-terminated; `buf` is a valid writable slice.
    unsafe { GetVolumePathNameW(PCWSTR(w.as_ptr()), &mut buf) }.ok()?;
    Some(from_wide(&buf))
}

/// `\\?\Volume{…}\` for a mount point that ends in `\`.
fn volume_guid(mount: &str) -> Option<String> {
    let w = wide(mount);
    let mut buf = [0u16; 64];
    // SAFETY: `w` is NUL-terminated; 50 chars is the documented maximum.
    match unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(w.as_ptr()), &mut buf) } {
        Ok(()) => Some(from_wide(&buf)),
        Err(e) => {
            log::debug!("volumes: no GUID for {mount}: {e}");
            None
        }
    }
}

/// The volume name (possibly empty), or `None` when the query fails —
/// for removable drives, the no-media signal.
fn volume_name(root: &str) -> Option<String> {
    let w = wide(root);
    let mut name = [0u16; 261];
    // SAFETY: `w` is NUL-terminated; `name` is a valid writable slice.
    let res = unsafe {
        GetVolumeInformationW(PCWSTR(w.as_ptr()), Some(&mut name), None, None, None, None)
    };
    match res {
        Ok(()) => Some(from_wide(&name)),
        Err(e) => {
            log::debug!("volumes: no volume info for {root}: {e}");
            None
        }
    }
}

/// Bus type of the device behind `device` (`\\.\C:` or a GUID path without
/// trailing `\`). Opened with no access rights, so no elevation is needed.
/// Any failure reads as [`Bus::Other`].
fn bus_type(device: &str) -> Bus {
    let w = wide(device);
    // SAFETY: `w` is NUL-terminated; the handle is closed below.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            log::debug!("volumes: open {device} failed: {e}");
            return Bus::Other;
        }
    };
    let bus = query_bus(handle, device);
    // SAFETY: `handle` came from a successful CreateFileW and is closed once.
    if let Err(e) = unsafe { CloseHandle(handle) } {
        log::debug!("volumes: close {device} failed: {e}");
    }
    bus
}

fn query_bus(handle: HANDLE, device: &str) -> Bus {
    #[repr(C, align(8))]
    struct Buf([u8; 1024]);
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut out = Buf([0; 1024]);
    let mut returned = 0u32;
    // SAFETY: input/output pointers and sizes describe live local buffers.
    let res = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&raw const query).cast()),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some((&raw mut out).cast()),
            size_of::<Buf>() as u32,
            Some(&mut returned),
            None,
        )
    };
    if let Err(e) = res {
        log::debug!("volumes: storage query on {device} failed: {e}");
        return Bus::Other;
    }
    let offset = std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
    if (returned as usize) < offset + size_of::<i32>() {
        log::debug!("volumes: short storage descriptor ({returned} bytes) on {device}");
        return Bus::Other;
    }
    let bytes = [
        out.0[offset],
        out.0[offset + 1],
        out.0[offset + 2],
        out.0[offset + 3],
    ];
    if i32::from_ne_bytes(bytes) == BusTypeUsb.0 {
        Bus::Usb
    } else {
        Bus::Other
    }
}

/// Free bytes available to the caller at `root` (`lpFreeBytesAvailableToCaller`).
/// `None` when the query fails. Blocks for network paths — call those off
/// the UI thread.
pub fn query_free(root: &str) -> Option<u64> {
    query_free_timed(root).0
}

/// [`query_free`] plus how long the query took, for the caller's single
/// info poll line. A failure adds a debug line with the OS error.
pub fn query_free_timed(root: &str) -> (Option<u64>, Duration) {
    let w = wide(root);
    let mut free = 0u64;
    let start = Instant::now();
    // SAFETY: `w` is NUL-terminated; `free` is a valid out pointer.
    let res = unsafe { GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None) };
    let took = start.elapsed();
    match res {
        Ok(()) => (Some(free), took),
        Err(e) => {
            log::debug!("poll {root}: query failed: {e}");
            (None, took)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VolumeEntry;

    fn raw(letter: &str, guid: &str, drive_type: u32, bus: Bus) -> RawVolume {
        RawVolume {
            id: VolumeId(format!(r"\\?\Volume{{{guid}}}\")),
            root: format!("{letter}\\"),
            letter: letter.to_string(),
            label: LOCAL_LABEL.to_string(),
            drive_type,
            bus,
        }
    }

    fn with_entry(id: &VolumeId, enabled: bool) -> Config {
        let mut cfg = Config::default();
        cfg.set_enabled(id, "test", enabled);
        cfg
    }

    fn letters(v: &[VolumeInfo]) -> Vec<&str> {
        v.iter().map(|i| i.letter.as_str()).collect()
    }

    #[test]
    fn fixed_internal_included() {
        let c = raw("C:", "c", DRIVE_FIXED, Bus::Other);
        let out = select(std::slice::from_ref(&c), &[], &Config::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, c.id);
        assert_eq!(out[0].kind, VolumeKind::Local);
        assert!(!out[0].removable);
    }

    #[test]
    fn usb_fixed_excluded_by_default() {
        let vols = [
            raw("C:", "c", DRIVE_FIXED, Bus::Other),
            raw("E:", "e", DRIVE_FIXED, Bus::Usb),
            raw("F:", "f", DRIVE_REMOVABLE, Bus::Other),
        ];
        let out = select(&vols, &[], &Config::default());
        assert_eq!(letters(&out), ["C:"]);
    }

    #[test]
    fn include_usb_adds_usb_and_removable() {
        let vols = [
            raw("F:", "f", DRIVE_REMOVABLE, Bus::Other),
            raw("C:", "c", DRIVE_FIXED, Bus::Other),
            raw("E:", "e", DRIVE_FIXED, Bus::Usb),
        ];
        let cfg = Config {
            include_usb: true,
            ..Config::default()
        };
        let out = select(&vols, &[], &cfg);
        assert_eq!(letters(&out), ["C:", "E:", "F:"]);
        assert!(out[1].removable && out[2].removable);
    }

    #[test]
    fn entry_enabled_true_forces_in() {
        let usb = raw("E:", "e", DRIVE_FIXED, Bus::Usb);
        let out = select(std::slice::from_ref(&usb), &[], &with_entry(&usb.id, true));
        assert_eq!(letters(&out), ["E:"]);
    }

    #[test]
    fn entry_disabled_forces_out() {
        let c = raw("C:", "c", DRIVE_FIXED, Bus::Other);
        let out = select(std::slice::from_ref(&c), &[], &with_entry(&c.id, false));
        assert!(out.is_empty());
    }

    #[test]
    fn mount_extra_collapses_into_parent() {
        let c = raw("C:", "c", DRIVE_FIXED, Bus::Other);
        // `C:\dev` resolves to C:'s own volume — same id.
        let dev = RawVolume {
            letter: String::new(),
            label: r"C:\dev".to_string(),
            ..c.clone()
        };
        let data = RawVolume {
            id: VolumeId(r"\\?\Volume{d}\".to_string()),
            root: r"C:\mnt\data\".to_string(),
            letter: String::new(),
            label: r"C:\mnt\data".to_string(),
            drive_type: DRIVE_FIXED,
            bus: Bus::Other,
        };
        let out = select(
            std::slice::from_ref(&c),
            &[dev, data.clone()],
            &Config::default(),
        );
        let ids: Vec<_> = out.iter().map(|v| &v.id).collect();
        assert_eq!(ids, [&c.id, &data.id]);
        assert_eq!(out[0].letter, "C:");
    }

    #[test]
    fn network_extra_keyed_by_normalized_path() {
        let c = raw("C:", "c", DRIVE_FIXED, Bus::Other);
        let extras = [network_raw(r"\\NAS\Builds\"), network_raw(r"\\nas\builds")];
        let out = select(&[c], &extras, &Config::default());
        assert_eq!(out.len(), 2, "duplicate network extras collapse");
        let net = &out[1];
        assert_eq!(net.id, VolumeId(r"\\nas\builds".to_string()));
        assert_eq!(net.kind, VolumeKind::Network);
        assert_eq!(net.root, r"\\nas\builds");
        assert_eq!(net.letter, "");
    }

    #[test]
    fn disabled_entry_drops_extra_too() {
        let net = network_raw(r"\\nas\builds");
        let mut cfg = Config::default();
        cfg.volumes.push(VolumeEntry {
            id: net.id.clone(),
            enabled: Some(false),
            ..VolumeEntry::default()
        });
        assert!(select(&[], &[net], &cfg).is_empty());
    }

    #[test]
    fn normalize_network_lowercases_and_trims() {
        assert_eq!(normalize_network(r"\\NAS\Builds\"), r"\\nas\builds");
        assert_eq!(normalize_network(r"\\nas\builds"), r"\\nas\builds");
        assert_eq!(normalize_network(r"Z:\Share\\"), r"z:\share");
    }

    #[test]
    fn network_path_recognises_unc_forms_only() {
        assert_eq!(
            network_path(r"\\nas\builds").as_deref(),
            Some(r"\\nas\builds")
        );
        assert_eq!(
            network_path(r"\\?\UNC\nas\builds").as_deref(),
            Some(r"\\nas\builds")
        );
        assert_eq!(network_path(r"\\?\unc\NAS\b").as_deref(), Some(r"\\NAS\b"));
        assert_eq!(network_path(r"\\?\Volume{x}\data"), None);
        assert_eq!(network_path(r"\\?\C:\dev"), None);
        assert_eq!(network_path(r"\\.\C:"), None);
        assert_eq!(network_path(r"C:\dev"), None);
        assert_eq!(network_path(r"Z:\share"), None);
    }

    #[test]
    fn drive_letter_prefix_reads_leading_letter() {
        assert_eq!(drive_letter_prefix(r"z:\share\x"), Some('Z'));
        assert_eq!(drive_letter_prefix("Z:"), Some('Z'));
        assert_eq!(drive_letter_prefix(r"\\?\C:\dev"), None);
        assert_eq!(drive_letter_prefix(r"dev\x"), None);
    }

    #[test]
    fn display_label_prefers_volume_name() {
        assert_eq!(display_label("Windows", DRIVE_FIXED, Bus::Other), "Windows");
        assert_eq!(display_label("Stick", DRIVE_REMOVABLE, Bus::Usb), "Stick");
    }

    #[test]
    fn display_label_defaults_by_device_class() {
        assert_eq!(display_label("", DRIVE_FIXED, Bus::Other), "Local Disk");
        assert_eq!(display_label("", DRIVE_FIXED, Bus::Usb), "USB Drive");
        assert_eq!(display_label("", DRIVE_REMOVABLE, Bus::Other), "USB Drive");
    }

    #[test]
    fn drive_root_letter_only_matches_bare_roots() {
        assert_eq!(drive_root_letter(r"c:\"), Some('C'));
        assert_eq!(drive_root_letter(r"C:\dev\"), None);
        assert_eq!(drive_root_letter(r"\\?\Volume{x}\"), None);
    }

    #[test]
    #[ignore = "touches the real machine; run with --include-ignored"]
    fn win32_lists_c_drive() {
        let vols = Win32Volumes.connected();
        let c = vols.iter().find(|v| v.letter == "C:").expect("C: listed");
        assert!(c.id.0.starts_with(r"\\?\Volume{"), "{:?}", c.id);
        assert!(query_free(&c.root).unwrap_or(0) > 0);
        let dev = Win32Volumes.resolve_path(r"C:\Windows").expect("resolves");
        assert_eq!(dev.id, c.id);
    }

    #[test]
    fn device_prefixes_strip_to_plain_paths() {
        assert_eq!(strip_device_prefix(r"\\?\UNC\nas\b"), r"\\nas\b");
        assert_eq!(strip_device_prefix(r"\\.\UNC\nas\b"), r"\\nas\b");
        assert_eq!(strip_device_prefix(r"\\.\unc\NAS\b"), r"\\NAS\b");
        assert_eq!(strip_device_prefix(r"\\?\Z:\share"), r"Z:\share");
        assert_eq!(strip_device_prefix(r"\\.\z:\share"), r"z:\share");
        assert_eq!(
            strip_device_prefix(r"\\?\Volume{x}\data"),
            r"\\?\Volume{x}\data"
        );
        assert_eq!(strip_device_prefix(r"\\.\C:"), r"\\.\C:");
        assert_eq!(strip_device_prefix(r"C:\dev"), r"C:\dev");
        assert_eq!(strip_device_prefix(r"\\nas\b"), r"\\nas\b");
    }

    #[test]
    fn dot_unc_prefix_is_a_network_path() {
        assert_eq!(network_path(r"\\.\UNC\nas\b").as_deref(), Some(r"\\nas\b"));
    }

    #[test]
    fn unreadable_volumes_are_skipped_whatever_their_type() {
        assert!(skip_reason(DRIVE_REMOVABLE, None).is_some(), "empty slot");
        assert!(skip_reason(DRIVE_FIXED, None).is_some(), "locked BitLocker");
        assert_eq!(skip_reason(DRIVE_FIXED, Some("")), None);
        assert_eq!(skip_reason(DRIVE_REMOVABLE, Some("Stick")), None);
    }
    // ── VolumeApi fake ──────────────────────────────────────────────────

    struct FakeVol {
        guid: String,
        paths: Vec<String>,
        dtype: u32,
        name: Option<String>,
        bus: Bus,
    }

    /// Volumes, network letters and links, answered the way Win32 would.
    #[derive(Default)]
    struct FakeApi {
        vols: Vec<FakeVol>,
        remote_letters: Vec<String>,
        /// (link path, final target): junctions and symlinks.
        links: Vec<(String, String)>,
        final_path_calls: std::cell::Cell<usize>,
    }

    fn guid(g: &str) -> String {
        format!(r"\\?\Volume{{{g}}}\")
    }

    impl FakeApi {
        fn vol(mut self, g: &str, paths: &[&str], name: &str, bus: Bus) -> Self {
            self.vols.push(FakeVol {
                guid: guid(g),
                paths: paths.iter().map(|p| p.to_string()).collect(),
                dtype: DRIVE_FIXED,
                name: Some(name.to_string()),
                bus,
            });
            self
        }

        fn link(mut self, from: &str, to: &str) -> Self {
            self.links.push((from.to_string(), to.to_string()));
            self
        }

        fn by_mount(&self, mount: &str) -> Option<&FakeVol> {
            self.vols
                .iter()
                .find(|v| v.guid == mount || v.paths.iter().any(|p| p.eq_ignore_ascii_case(mount)))
        }
    }

    impl VolumeApi for FakeApi {
        fn volumes(&self) -> Vec<String> {
            self.vols.iter().map(|v| v.guid.clone()).collect()
        }
        fn mount_paths(&self, guid: &str) -> Vec<String> {
            self.by_mount(guid)
                .map(|v| v.paths.clone())
                .unwrap_or_default()
        }
        fn drive_type(&self, root: &str) -> u32 {
            if self.remote_letters.iter().any(|l| l == root) {
                return DRIVE_REMOTE;
            }
            self.by_mount(root).map_or(1, |v| v.dtype)
        }
        fn volume_name(&self, root: &str) -> Option<String> {
            self.by_mount(root).and_then(|v| v.name.clone())
        }
        fn volume_guid(&self, mount: &str) -> Option<String> {
            self.by_mount(mount).map(|v| v.guid.clone())
        }
        fn volume_path_name(&self, path: &str) -> Option<String> {
            let probe = format!("{}\\", path.trim_end_matches('\\')).to_lowercase();
            self.vols
                .iter()
                .flat_map(|v| v.paths.iter())
                .filter(|p| probe.starts_with(&p.to_lowercase()))
                .max_by_key(|p| p.len())
                .cloned()
        }
        fn final_path(&self, path: &str) -> Option<String> {
            self.final_path_calls.set(self.final_path_calls.get() + 1);
            let resolved = self
                .links
                .iter()
                .find(|(from, _)| path.to_lowercase().starts_with(&from.to_lowercase()))
                .map_or(path.to_string(), |(from, to)| {
                    format!("{to}{}", &path[from.len()..])
                });
            Some(match network_path(&resolved) {
                Some(unc) => format!(r"\\?\UNC\{}", &unc[2..]),
                None => format!(r"\\?\{resolved}"),
            })
        }
        fn bus(&self, device: &str) -> Bus {
            let by_letter = device
                .strip_prefix(r"\\.\")
                .and_then(|d| self.by_mount(&format!("{d}\\")));
            let by_guid = self.by_mount(&format!("{device}\\"));
            by_letter.or(by_guid).map_or(Bus::Other, |v| v.bus)
        }
    }

    /// C: (Windows) plus a volume mounted only at `C:\dev\`.
    fn c_and_dev() -> FakeApi {
        FakeApi::default()
            .vol("c", &[r"C:\"], "Windows", Bus::Other)
            .vol("d", &[r"C:\dev\"], "", Bus::Other)
    }

    #[test]
    fn folder_mounted_volume_is_listed_with_its_path_as_label() {
        let connected = connected_with(&c_and_dev());
        assert_eq!(connected.len(), 2);
        let dev = &connected[1];
        assert_eq!(dev.id, VolumeId(guid("d")));
        assert_eq!((dev.letter.as_str(), dev.root.as_str()), ("", r"C:\dev\"));
        assert_eq!(dev.label, r"C:\dev");
    }

    #[test]
    fn folder_mounted_internal_volume_is_watched_by_default() {
        let connected = connected_with(&c_and_dev());
        let out = select(&connected, &[], &Config::default());
        let roots: Vec<&str> = out.iter().map(|v| v.root.as_str()).collect();
        assert_eq!(roots, [r"C:\", r"C:\dev\"]);
    }

    #[test]
    fn usb_folder_mount_is_left_out_by_default() {
        let api = FakeApi::default()
            .vol("c", &[r"C:\"], "Windows", Bus::Other)
            .vol("u", &[r"C:\usb\"], "Stick", Bus::Usb);
        let out = select(&connected_with(&api), &[], &Config::default());
        assert_eq!(letters(&out), ["C:"]);
    }

    #[test]
    fn folder_label_appends_the_volume_name() {
        assert_eq!(folder_label(r"C:\dev\", ""), r"C:\dev");
        assert_eq!(
            folder_label(r"C:\mnt\data\", "Archive"),
            r"C:\mnt\data (Archive)"
        );
    }

    #[test]
    fn folder_label_skips_a_name_that_repeats_the_folder() {
        assert_eq!(folder_label(r"C:\dev\", "dev"), r"C:\dev");
        assert_eq!(folder_label(r"C:\dev\", "DEV"), r"C:\dev");
    }

    #[test]
    fn a_drive_letter_wins_over_a_folder_mount() {
        let api = FakeApi::default().vol("e", &[r"C:\mnt\e\", r"E:\"], "Data", Bus::Other);
        let e = &connected_with(&api)[0];
        assert_eq!((e.letter.as_str(), e.root.as_str()), ("E:", r"E:\"));
        assert_eq!(e.label, "Data");
    }

    #[test]
    fn volume_without_a_mount_path_is_skipped() {
        let api = c_and_dev().vol("r", &[], "Recovery", Bus::Other);
        assert_eq!(connected_with(&api).len(), 2);
    }

    #[test]
    fn unreadable_folder_mount_is_skipped() {
        let mut api = c_and_dev();
        api.vols[1].name = None;
        assert_eq!(connected_with(&api).len(), 1);
    }

    #[test]
    fn extra_path_on_a_folder_mounted_volume_collapses_into_its_row() {
        let api = c_and_dev();
        let extra = resolve_with(&api, r"C:\dev").expect("resolves");
        assert_eq!(extra.id, VolumeId(guid("d")));
        let out = select(&connected_with(&api), &[extra], &Config::default());
        assert_eq!(out.len(), 2, "no second row for the same volume");
    }

    #[test]
    fn junction_resolves_to_the_target_volume() {
        let api = c_and_dev().link(r"C:\link", r"C:\dev\stuff");
        let vol = resolve_with(&api, r"C:\link").expect("resolves");
        assert_eq!(vol.id, VolumeId(guid("d")));
        assert_eq!(vol.root, r"C:\dev\");
        assert_eq!(vol.label, r"C:\link");
    }

    #[test]
    fn link_inside_a_path_resolves_to_the_target_volume() {
        let api = c_and_dev().link(r"C:\work", r"C:\dev");
        let vol = resolve_with(&api, r"C:\work\repo").expect("resolves");
        assert_eq!(vol.id, VolumeId(guid("d")));
    }

    #[test]
    fn symlink_to_a_share_resolves_to_a_network_volume() {
        let api = c_and_dev().link(r"C:\share", r"\\nas\builds");
        let vol = resolve_with(&api, r"C:\share").expect("resolves");
        assert_eq!(vol.id, VolumeId(r"\\nas\builds".into()));
        assert_eq!(vol.drive_type, DRIVE_REMOTE);
    }

    #[test]
    fn mapped_and_unc_paths_never_open_the_path() {
        let mut api = c_and_dev();
        api.remote_letters.push(r"Z:\".into());
        assert_eq!(
            resolve_with(&api, r"Z:\builds").map(|v| v.drive_type),
            Some(DRIVE_REMOTE)
        );
        assert!(resolve_with(&api, r"\\nas\b").is_some());
        assert_eq!(api.final_path_calls.get(), 0, "a dead share would stall");
    }

    #[test]
    fn plain_path_resolves_to_its_lettered_volume() {
        let vol = resolve_with(&c_and_dev(), r"C:\Windows").expect("resolves");
        assert_eq!(vol.id, VolumeId(guid("c")));
        assert_eq!(vol.letter, "C:");
    }

    #[test]
    #[ignore = "touches the real machine; run with --include-ignored"]
    fn win32_folder_mounts_resolve_to_their_own_row() {
        let vols = Win32Volumes.connected();
        for v in vols.iter().filter(|v| v.letter.is_empty()) {
            let r = Win32Volumes.resolve_path(&v.root).expect("resolves");
            assert_eq!(r.id, v.id, "{} ({})", v.root, v.label);
            assert!(query_free(&v.root).is_some(), "{}", v.root);
            eprintln!("folder mount {} = {} {}", v.root, v.label, v.id.0);
        }
    }
}
