//! Fake [`VolumeApi`] for the volume tests (ADR-0002): volumes, network
//! letters and links, answered the way Win32 would.

use super::*;

pub(super) struct FakeVol {
    pub(super) guid: String,
    pub(super) paths: Vec<String>,
    pub(super) dtype: u32,
    pub(super) name: Option<String>,
    pub(super) bus: Bus,
}

#[derive(Default)]
pub(super) struct FakeApi {
    pub(super) vols: Vec<FakeVol>,
    pub(super) remote_letters: Vec<String>,
    /// (link path, final target): junctions and symlinks.
    pub(super) links: Vec<(String, String)>,
    pub(super) final_path_calls: std::cell::Cell<usize>,
}

/// `\\?\Volume{g}\`.
pub(super) fn guid(g: &str) -> String {
    format!(r"\\?\Volume{{{g}}}\")
}

impl FakeApi {
    pub(super) fn vol(mut self, g: &str, paths: &[&str], name: &str, bus: Bus) -> Self {
        self.vols.push(FakeVol {
            guid: guid(g),
            paths: paths.iter().map(|p| p.to_string()).collect(),
            dtype: DRIVE_FIXED,
            name: Some(name.to_string()),
            bus,
        });
        self
    }

    pub(super) fn link(mut self, from: &str, to: &str) -> Self {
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
pub(super) fn c_and_dev() -> FakeApi {
    FakeApi::default()
        .vol("c", &[r"C:\"], "Windows", Bus::Other)
        .vol("d", &[r"C:\dev\"], "", Bus::Other)
}
