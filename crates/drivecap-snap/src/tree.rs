//! Tree aggregation: MFT records in, a pruned per-folder size tree out.
//!
//! [`TreeBuilder`] collects every parsed [`FileRecord`] of one volume, then
//! [`TreeBuilder::finish`] resolves parents, sums each record's on-disk
//! footprint (`data.allocated + other_allocated`) into its folder and every
//! ancestor, folds other accounts' profiles into one total (see
//! [`crate::privacy`]), and prunes the folder list to a size budget.
//!
//! Accounting — every footprint lands in exactly one of:
//! - a folder's subtree ([`DirEntry::allocated`], rolled up to the root);
//! - [`VolumeTree::metadata_bytes`]: records 0–23 (the NTFS metafiles,
//!   `$BadClus` included) and everything beneath them (`$Extend\…`);
//!   root-level `$` folders such as `$Recycle.Bin` are ordinary folders;
//! - [`VolumeTree::other_users_bytes`]: other accounts' profiles and
//!   recycle bins;
//! - [`VolumeTree::unresolved_bytes`]: records whose parent chain is
//!   missing, not a directory or cyclic (the volume changed while it was
//!   read), and stale extension records.
//!
//! Other users' bytes are in no folder's total (`Users` holds only what
//! is visible); their folders and files never appear by name.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::mft::FileRecord;
use crate::privacy::{is_other_user_profile_under, is_other_user_recycle_bin};

mod nodes;
use nodes::{Node, NodeStore};

/// MFT index of the volume's root directory.
pub const ROOT_REF: u64 = 5;
/// MFT index of `$BadClus`, whose `$Bad` stream holds the bad clusters.
pub const BAD_CLUS_REF: u64 = 8;
/// First MFT index that is not a reserved NTFS metafile slot.
pub const FIRST_USER_REF: u64 = 24;

/// Pruning and privacy options for [`TreeBuilder::finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOpts {
    /// The owner's full profile path (e.g. `C:\Users\slain`); every other
    /// profile is aggregated. `None` aggregates every profile.
    pub owner_profile: Option<String>,
    /// The owner's account SID (`S-1-5-21-…`, `S-1-12-1-…`); every
    /// `$Recycle.Bin` child but `$Recycle.Bin\<owner_sid>` is aggregated.
    /// `None` aggregates the whole bin.
    pub owner_sid: Option<String>,
    /// Folders below this subtree size are pruned (unless shallow enough).
    pub floor_bytes: u64,
    /// Folders at or above this depth (root = 0) are always kept.
    pub always_depth: u8,
    /// At most this many folders are kept, largest first.
    pub max_entries: usize,
    /// Length of the largest-files list.
    pub top_files: usize,
}

impl Default for BuildOpts {
    fn default() -> Self {
        BuildOpts {
            owner_profile: None,
            owner_sid: None,
            floor_bytes: 64 << 20,
            always_depth: 2,
            max_entries: 20_000,
            top_files: 500,
        }
    }
}

/// Facts about a folder's direct children that cleanup categories need.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct DirFlags {
    /// The folder holds a file named `.git` (a git worktree's link file).
    pub has_git_file: bool,
    /// The folder holds a directory named `.git` (a repository).
    pub has_git_dir: bool,
    /// The folder's parent is named `.worktrees` or `worktrees`.
    pub under_worktrees_dir: bool,
    /// The folder holds a project marker file (`Cargo.toml`,
    /// `package.json`, `build.gradle[.kts]`, `settings.gradle`, `pom.xml`,
    /// `CMakeLists.txt`, `pubspec.yaml`, `*.sln`, `*.csproj`), so its
    /// `target` / `build` / `node_modules` child is build output.
    pub has_project_marker: bool,
}

/// File names that mark a folder as a project root.
const PROJECT_MARKERS: [&str; 8] = [
    "cargo.toml",
    "package.json",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "pom.xml",
    "cmakelists.txt",
    "pubspec.yaml",
];
const PROJECT_MARKER_EXTS: [&str; 2] = [".sln", ".csproj"];

fn is_project_marker(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    PROJECT_MARKERS.contains(&n.as_str()) || PROJECT_MARKER_EXTS.iter().any(|e| n.ends_with(e))
}

impl DirFlags {
    const GIT_FILE: u8 = 1;
    const GIT_DIR: u8 = 2;
    const UNDER_WORKTREES: u8 = 4;
    const PROJECT_MARKER: u8 = 8;

    /// No flag is set.
    pub fn is_empty(&self) -> bool {
        *self == DirFlags::default()
    }

    fn bits(self) -> u8 {
        let bit = |on: bool, b: u8| if on { b } else { 0 };
        bit(self.has_git_file, Self::GIT_FILE)
            | bit(self.has_git_dir, Self::GIT_DIR)
            | bit(self.under_worktrees_dir, Self::UNDER_WORKTREES)
            | bit(self.has_project_marker, Self::PROJECT_MARKER)
    }

    fn from_bits(b: u8) -> Self {
        DirFlags {
            has_git_file: b & Self::GIT_FILE != 0,
            has_git_dir: b & Self::GIT_DIR != 0,
            under_worktrees_dir: b & Self::UNDER_WORKTREES != 0,
            has_project_marker: b & Self::PROJECT_MARKER != 0,
        }
    }
}

/// Serialized as one bit-set integer to keep snapshots small.
impl Serialize for DirFlags {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(self.bits())
    }
}

impl<'de> Deserialize<'de> for DirFlags {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        u8::deserialize(d).map(DirFlags::from_bits)
    }
}

/// One kept folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
    /// Index of this entry in [`VolumeTree::dirs`] (the root is 0). Not
    /// stored: rebuilt from the position when a tree is deserialized.
    #[serde(skip)]
    pub id: u32,
    /// Parent's id; `None` for the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    /// Folder name; the root's is the mount label (`C:\`, `C:\dev\`).
    pub name: String,
    /// Allocated bytes of the whole subtree, pruned descendants included
    /// (their bytes are the implicit remainder `allocated − Σ kept
    /// children`).
    pub allocated: u64,
    /// Files in the whole subtree (a hard-linked file once).
    pub files: u64,
    /// Child facts for cleanup categories.
    #[serde(default, skip_serializing_if = "DirFlags::is_empty")]
    pub flags: DirFlags,
}

/// One of the largest files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    /// Full path under the mount label.
    pub path: String,
    /// Allocated bytes.
    pub allocated: u64,
    /// `$STANDARD_INFORMATION` last-modified time, Unix seconds (0 when
    /// unknown).
    pub modified_unix: i64,
}

/// A volume's aggregated, pruned folder tree.
///
/// Deserializing validates the shape — one root first, every other
/// folder's parent earlier in the list — and rebuilds the ids, so code
/// walking a loaded tree can rely on `parent < id`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "TreeRepr")]
pub struct VolumeTree {
    /// Kept folders, parents before children; `dirs[i].id == i`.
    pub dirs: Vec<DirEntry>,
    /// Largest files (other users' excluded), largest first.
    pub top_files: Vec<FileEntry>,
    /// NTFS metafiles (records 0–23 and their contents).
    pub metadata_bytes: u64,
    /// Other accounts' profiles and recycle bins (in no folder's total).
    pub other_users_bytes: u64,
    /// Records that could not be placed in the tree.
    pub unresolved_bytes: u64,
    /// Root subtree + metadata + other users + unresolved.
    pub total_allocated: u64,
    /// Bytes NTFS has marked bad: the footprint of MFT record 8
    /// (`$BadClus`, identified by number), already inside
    /// [`VolumeTree::metadata_bytes`]. A drive-health signal, never a
    /// cleanup item. 0 in snapshots written before it existed.
    #[serde(default)]
    pub bad_cluster_bytes: u64,
}

/// [`VolumeTree`] as stored, before validation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TreeRepr {
    dirs: Vec<DirEntry>,
    top_files: Vec<FileEntry>,
    metadata_bytes: u64,
    other_users_bytes: u64,
    unresolved_bytes: u64,
    total_allocated: u64,
    #[serde(default)]
    bad_cluster_bytes: u64,
}

impl TryFrom<TreeRepr> for VolumeTree {
    type Error = String;

    fn try_from(r: TreeRepr) -> Result<Self, String> {
        let mut dirs = r.dirs;
        for (i, d) in dirs.iter_mut().enumerate() {
            let ok = match d.parent {
                None => i == 0,
                Some(p) => (p as usize) < i,
            };
            if !ok {
                return Err(format!("folder {i} has an invalid parent {:?}", d.parent));
            }
            d.id = u32::try_from(i).map_err(|_| "too many folders".to_string())?;
        }
        Ok(VolumeTree {
            dirs,
            top_files: r.top_files,
            metadata_bytes: r.metadata_bytes,
            other_users_bytes: r.other_users_bytes,
            unresolved_bytes: r.unresolved_bytes,
            total_allocated: r.total_allocated,
            bad_cluster_bytes: r.bad_cluster_bytes,
        })
    }
}

/// `parent` joined with `name` by one `\`.
pub(crate) fn join(parent: &str, name: &str) -> String {
    if parent.ends_with('\\') {
        format!("{parent}{name}")
    } else {
        format!("{parent}\\{name}")
    }
}

impl VolumeTree {
    /// Full path of every kept folder, indexed by id.
    pub fn paths(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(self.dirs.len());
        for d in &self.dirs {
            let p = match d.parent.and_then(|p| out.get(p as usize)) {
                Some(parent) => join(parent, &d.name),
                None => d.name.clone(),
            };
            out.push(p);
        }
        out
    }
}

/// An extension record, merged into its base in [`TreeBuilder::finish`].
struct Ext {
    base: u64,
    base_seq: u16,
    footprint: u64,
    link: Option<(u64, String)>,
}

/// Where a record's bytes are counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Normal,
    OtherUser,
    Metadata,
    Unresolved,
}

#[derive(Debug, Clone, Copy)]
struct DirInfo {
    class: Class,
    depth: u32,
}

const UNRESOLVED: DirInfo = DirInfo {
    class: Class::Unresolved,
    depth: 0,
};

fn footprint(rec: &FileRecord) -> u64 {
    rec.data
        .map_or(0, |d| d.allocated)
        .saturating_add(rec.other_allocated)
}

/// Collects one volume's records; see the module docs.
pub struct TreeBuilder {
    label: String,
    nodes: NodeStore,
    exts: Vec<Ext>,
    /// Bytes of records whose index is beyond [`nodes::MAX_REF`].
    dropped: u64,
    /// Files below this footprint keep their parent but not their name
    /// (see [`TreeBuilder::set_file_name_floor`]).
    name_floor: u64,
    /// Bytes extension records may hold (see [`TreeBuilder::set_budget`]).
    ext_cap: usize,
    ext_bytes: usize,
    exts_exceeded: bool,
    /// Child facts per parent, gathered as names arrive:
    /// (.git file, .git dir, project marker).
    facts: HashMap<u64, (bool, bool, bool)>,
}

impl TreeBuilder {
    /// A builder whose root is shown as `volume_root_label` (`C:\`, or
    /// `C:\dev\` for a folder-mounted volume).
    pub fn new(volume_root_label: &str) -> Self {
        let mut label = volume_root_label.to_string();
        if !label.ends_with('\\') {
            label.push('\\');
        }
        TreeBuilder {
            label,
            nodes: NodeStore::default(),
            exts: Vec::new(),
            dropped: 0,
            name_floor: 0,
            ext_cap: usize::MAX,
            ext_bytes: 0,
            exts_exceeded: false,
            facts: HashMap::new(),
        }
    }

    /// Keep the names of files whose footprint is under `bytes` only as
    /// far as folder flags need them; such files never appear in
    /// [`VolumeTree::top_files`]. Files with an `$ATTRIBUTE_LIST` (whose
    /// size may live in extension records) always keep their name. The
    /// helper sets 1 MiB: most of a system drive's millions of names are
    /// small files, and the name arena is most of the builder's memory.
    /// Default 0 keeps every name.
    pub fn set_file_name_floor(&mut self, bytes: u64) {
        self.name_floor = bytes;
    }

    /// Record what a child named `name` tells its parent's flags.
    fn note_child(&mut self, parent: u64, name: &str, is_dir: bool) {
        let git = name.eq_ignore_ascii_case(".git");
        let marker = !is_dir && is_project_marker(name);
        if git || marker {
            let g = self.facts.entry(parent).or_default();
            g.0 |= git && !is_dir;
            g.1 |= git && is_dir;
            g.2 |= marker;
        }
    }

    /// Whether a file of footprint `fp` keeps its name.
    fn keeps_name(&self, is_dir: bool, fp: u64, has_attribute_list: bool) -> bool {
        is_dir || has_attribute_list || fp >= self.name_floor
    }

    /// Reserve room for `records` MFT slots up front (the reader knows the
    /// MFT length), so growing never holds two copies of the store at once.
    /// Names are sized for what is kept: 32 bytes a slot with every name,
    /// 8 with a file-name floor (folders and large files only). Fails,
    /// rather than aborting the process, when the memory is not there.
    pub fn try_reserve(&mut self, records: usize) -> Result<(), std::collections::TryReserveError> {
        let per_record = if self.name_floor > 0 { 8 } else { 32 };
        self.nodes
            .try_reserve(records, records.saturating_mul(per_record))
    }

    /// Cap what an untrusted MFT can make the builder hold: `name_bytes` of
    /// names and `ext_bytes` of extension records. Past either, more input
    /// is dropped and [`TreeBuilder::over_budget`] reports it, so the
    /// caller can fail that volume instead of running out of memory.
    pub fn set_budget(&mut self, name_bytes: usize, ext_bytes: usize) {
        self.nodes.set_name_cap(name_bytes);
        self.ext_cap = ext_bytes;
    }

    /// Input was dropped for the [`TreeBuilder::set_budget`] limits: the
    /// tree would be incomplete.
    pub fn over_budget(&self) -> bool {
        self.exts_exceeded || self.nodes.names_exceeded()
    }

    /// Add one parsed record (base or extension, in any order). A record
    /// added twice under one index replaces the earlier one.
    pub fn add(&mut self, rec: FileRecord) {
        let fp = footprint(&rec);
        let link = rec.names.into_iter().next().map(|n| (n.parent_ref, n.name));
        if let (Some(base), Some(base_seq)) = (rec.base_ref, rec.base_seq) {
            let bytes = size_of::<Ext>() + link.as_ref().map_or(0, |(_, n)| n.len());
            self.ext_bytes = self.ext_bytes.saturating_add(bytes);
            if self.ext_bytes > self.ext_cap {
                self.exts_exceeded = true;
                return;
            }
            self.exts.push(Ext {
                base,
                base_seq,
                footprint: fp,
                link,
            });
            return;
        }
        if let Some((p, n)) = &link {
            self.note_child(*p, n, rec.is_dir);
        }
        let keep = self.keeps_name(rec.is_dir, fp, rec.has_attribute_list);
        let link = link
            .as_ref()
            .map(|(p, n)| (*p, if keep { n.as_str() } else { "" }));
        if !self
            .nodes
            .insert(rec.ref_no, rec.seq, rec.is_dir, link, fp, rec.modified_unix)
        {
            self.dropped = self.dropped.saturating_add(fp);
        }
    }

    /// Resolve, aggregate and prune.
    pub fn finish(mut self, opts: &BuildOpts) -> VolumeTree {
        let mut acc = Accounts {
            unresolved: self.merge_extensions().saturating_add(self.dropped),
            ..Accounts::default()
        };
        let infos = self.classify_dirs(opts);
        let mut sums = self.sum_records(&infos, &mut acc);
        self.roll_up(&infos, &mut sums);
        let kept = prune(&infos, &sums, opts);
        let dirs = self.dir_entries(&kept, &sums);
        let top_files = self.top_files(&infos, opts.top_files);
        let root_bytes = dirs.first().map_or(0, |d| d.allocated);
        let bad_cluster_bytes = self.nodes.get(BAD_CLUS_REF).map_or(0, |n| n.footprint);
        VolumeTree {
            bad_cluster_bytes,
            dirs,
            top_files,
            metadata_bytes: acc.metadata,
            other_users_bytes: acc.other_users,
            unresolved_bytes: acc.unresolved,
            total_allocated: root_bytes
                .saturating_add(acc.metadata)
                .saturating_add(acc.other_users)
                .saturating_add(acc.unresolved),
        }
    }

    /// Fold each extension into its base when the base's sequence number
    /// matches; returns the bytes of stale or homeless extensions.
    fn merge_extensions(&mut self) -> u64 {
        let mut lost: u64 = 0;
        for e in std::mem::take(&mut self.exts) {
            let is_dir = match self.nodes.get_mut(e.base) {
                Some(n) if n.seq == e.base_seq => {
                    n.footprint = n.footprint.saturating_add(e.footprint);
                    n.is_dir()
                }
                _ => {
                    lost = lost.saturating_add(e.footprint);
                    continue;
                }
            };
            if self.nodes.link(e.base).is_none()
                && let Some((p, name)) = &e.link
            {
                self.note_child(*p, name, is_dir);
                // An extension exists only alongside an attribute list.
                self.nodes.set_link(e.base, (*p, name));
            }
        }
        lost
    }

    /// Class and depth of every directory reachable from the root; the
    /// root is synthesized when its record is missing.
    fn classify_dirs(&self, opts: &BuildOpts) -> HashMap<u64, DirInfo> {
        let mut infos: HashMap<u64, DirInfo> = HashMap::new();
        infos.insert(
            ROOT_REF,
            DirInfo {
                class: Class::Normal,
                depth: 0,
            },
        );
        let mut chain = Vec::new();
        let mut in_chain = HashSet::new();
        for (start, node) in self.nodes.iter() {
            if !node.is_dir() || infos.contains_key(&start) {
                continue;
            }
            chain.clear();
            in_chain.clear();
            let mut cur = start;
            // Walk up to the first known ancestor; a missing or non-dir
            // parent, or a cycle, makes the whole chain unresolved.
            let mut info = loop {
                if let Some(&i) = infos.get(&cur) {
                    break i;
                }
                if !in_chain.insert(cur) {
                    break UNRESOLVED;
                }
                match self.nodes.get(cur) {
                    Some(n) if n.is_dir() => match self.nodes.node_link(n) {
                        Some((p, _)) => {
                            chain.push(cur);
                            cur = p;
                        }
                        None => {
                            chain.push(cur);
                            break UNRESOLVED;
                        }
                    },
                    _ => break UNRESOLVED,
                }
            };
            for &r in chain.iter().rev() {
                info = self.child_info(r, info, opts);
                infos.insert(r, info);
            }
        }
        infos
    }

    /// A directory's class from its parent's.
    fn child_info(&self, r: u64, parent: DirInfo, opts: &BuildOpts) -> DirInfo {
        let depth = parent.depth + 1;
        let Some((parent_ref, name)) = self.nodes.link(r) else {
            return UNRESOLVED;
        };
        let class = match parent.class {
            Class::Normal if r < FIRST_USER_REF => Class::Metadata,
            Class::Normal if self.is_other_users(r, parent_ref, name, depth, opts) => {
                Class::OtherUser
            }
            c => c,
        };
        DirInfo { class, depth }
    }

    /// The record `r` is named `$Recycle.Bin` (callers check it sits at the
    /// volume root).
    fn is_recycle_bin(&self, r: u64) -> bool {
        self.nodes
            .link(r)
            .is_some_and(|(_, n)| n.eq_ignore_ascii_case("$recycle.bin"))
    }

    /// The directory `r` (named `name`, at `depth`) is another account's
    /// profile (a `Users` or `Windows.old*\Users` child) or recycle bin (any
    /// `$Recycle.Bin` child but the owner's SID).
    fn is_other_users(
        &self,
        r: u64,
        parent_ref: u64,
        name: &str,
        depth: u32,
        opts: &BuildOpts,
    ) -> bool {
        let Some((_, parent_name)) = self.nodes.link(parent_ref) else {
            return false;
        };
        if depth == 2 && self.is_recycle_bin(parent_ref) {
            return is_other_user_recycle_bin(name, opts.owner_sid.as_deref());
        }
        (depth == 2 || depth == 3)
            && parent_name.eq_ignore_ascii_case("users")
            && is_other_user_profile_under(
                &self.label,
                &self.path_of(r),
                opts.owner_profile.as_deref(),
            )
    }

    /// Class of a file: its parent directory's, except that a file directly
    /// in the root-level `$Recycle.Bin` is never the owner's bin, so it is
    /// other users' (fail closed).
    fn file_class(&self, node: &Node, infos: &HashMap<u64, DirInfo>) -> (Class, Option<u64>) {
        let Some((p, _)) = self.nodes.node_link(node) else {
            return (Class::Unresolved, None);
        };
        match infos.get(&p) {
            Some(i) if i.class == Class::Normal && i.depth == 1 && self.is_recycle_bin(p) => {
                (Class::OtherUser, Some(p))
            }
            Some(i) => (i.class, Some(p)),
            None => (Class::Unresolved, None),
        }
    }

    /// Book every record's footprint: metadata / unresolved totals, or its
    /// directory's own sum (a directory's own bytes, a file's bytes in its
    /// parent).
    fn sum_records(&self, infos: &HashMap<u64, DirInfo>, acc: &mut Accounts) -> HashMap<u64, Sum> {
        let mut sums: HashMap<u64, Sum> = HashMap::new();
        for (r, node) in self.nodes.iter() {
            let (class, into, is_file) = if r < FIRST_USER_REF {
                (Class::Metadata, None, false)
            } else if node.is_dir() {
                let class = infos.get(&r).map_or(Class::Unresolved, |i| i.class);
                (class, Some(r), false)
            } else {
                let (class, parent) = self.file_class(node, infos);
                (class, parent, true)
            };
            let fp = node.footprint;
            match (class, into) {
                (Class::Metadata, _) => acc.metadata = acc.metadata.saturating_add(fp),
                (Class::OtherUser, _) => acc.other_users = acc.other_users.saturating_add(fp),
                (Class::Normal, Some(d)) => {
                    let s = sums.entry(d).or_default();
                    s.allocated = s.allocated.saturating_add(fp);
                    s.files += u64::from(is_file);
                }
                _ => acc.unresolved = acc.unresolved.saturating_add(fp),
            }
        }
        sums
    }

    /// Add every visible directory's sum into its ancestors, deepest first
    /// (other users' bytes are a separate bucket, in no ancestor).
    fn roll_up(&self, infos: &HashMap<u64, DirInfo>, sums: &mut HashMap<u64, Sum>) {
        let mut order: Vec<(u32, u64)> = infos
            .iter()
            .filter(|(r, i)| i.class == Class::Normal && **r != ROOT_REF)
            .map(|(r, i)| (i.depth, *r))
            .collect();
        order.sort_unstable_by(|a, b| b.cmp(a));
        for (_, r) in order {
            let Some((p, _)) = self.nodes.link(r) else {
                continue;
            };
            let s = sums.get(&r).copied().unwrap_or_default();
            let ps = sums.entry(p).or_default();
            ps.allocated = ps.allocated.saturating_add(s.allocated);
            ps.files += s.files;
        }
    }

    /// Kept directories (sorted parents first) as entries with dense ids.
    fn dir_entries(&self, kept: &[(u64, u32)], sums: &HashMap<u64, Sum>) -> Vec<DirEntry> {
        let mut ids: HashMap<u64, u32> = HashMap::with_capacity(kept.len());
        let facts = &self.facts;
        let mut out = Vec::with_capacity(kept.len());
        for (i, &(r, _)) in kept.iter().enumerate() {
            let id = i as u32;
            ids.insert(r, id);
            let link = (r != ROOT_REF).then(|| self.nodes.link(r)).flatten();
            let parent_name = link.and_then(|(p, _)| self.nodes.link(p)).map(|(_, n)| n);
            let (has_git_file, has_git_dir, has_project_marker) =
                facts.get(&r).copied().unwrap_or_default();
            let s = sums.get(&r).copied().unwrap_or_default();
            out.push(DirEntry {
                id,
                parent: link.and_then(|(p, _)| ids.get(&p).copied()),
                name: link.map_or_else(|| self.label.clone(), |(_, n)| n.to_string()),
                allocated: s.allocated,
                files: s.files,
                flags: DirFlags {
                    has_git_file,
                    has_git_dir,
                    under_worktrees_dir: parent_name.is_some_and(|n| {
                        n.eq_ignore_ascii_case(".worktrees") || n.eq_ignore_ascii_case("worktrees")
                    }),
                    has_project_marker,
                },
            });
        }
        out
    }

    /// Full path of a placed record.
    fn path_of(&self, r: u64) -> String {
        let mut names = Vec::new();
        let mut cur = r;
        while cur != ROOT_REF {
            let Some((p, n)) = self.nodes.link(cur) else {
                break;
            };
            names.push(n);
            if names.len() > self.nodes.len() {
                break;
            }
            cur = p;
        }
        names
            .iter()
            .rev()
            .fold(self.label.clone(), |acc, n| join(&acc, n))
    }

    /// The largest non-empty files placed in the visible tree.
    ///
    /// Selected through an `n`-entry heap, so a volume's millions of files
    /// are never collected: largest first, ties by lower record number.
    fn top_files(&self, infos: &HashMap<u64, DirInfo>, n: usize) -> Vec<FileEntry> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        // Min-heap on (size, Reverse(ref)): its top is the entry to drop.
        let mut heap: BinaryHeap<Reverse<(u64, Reverse<u64>)>> = BinaryHeap::new();
        let candidates = self.nodes.iter().filter(|(r, node)| {
            *r >= FIRST_USER_REF
                && !node.is_dir()
                && node.footprint > 0
                && self
                    .nodes
                    .node_link(node)
                    .is_some_and(|(_, n)| !n.is_empty())
                && self.file_class(node, infos).0 == Class::Normal
        });
        for (r, node) in candidates {
            heap.push(Reverse((node.footprint, Reverse(r))));
            if heap.len() > n {
                heap.pop();
            }
        }
        let mut files: Vec<(u64, u64)> = heap
            .into_iter()
            .map(|Reverse((size, Reverse(r)))| (size, r))
            .collect();
        files.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        files
            .into_iter()
            .map(|(allocated, r)| FileEntry {
                path: self.path_of(r),
                allocated,
                modified_unix: self.nodes.get(r).and_then(Node::modified_unix).unwrap_or(0),
            })
            .collect()
    }
}

/// Totals outside the visible tree.
#[derive(Default)]
struct Accounts {
    metadata: u64,
    other_users: u64,
    unresolved: u64,
}

/// A directory's subtree bytes and file count.
#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    allocated: u64,
    files: u64,
}

/// Visible directories kept by depth / floor, capped at `max_entries`
/// largest first, returned parents first as `(ref, depth)`.
///
/// A parent's subtree is never smaller than a child's and is shallower, so
/// every kept directory's ancestors are kept too (ties keep the shallower).
fn prune(
    infos: &HashMap<u64, DirInfo>,
    sums: &HashMap<u64, Sum>,
    opts: &BuildOpts,
) -> Vec<(u64, u32)> {
    let size = |r: u64| sums.get(&r).map_or(0, |s| s.allocated);
    let mut cands: Vec<(u64, u32)> = infos
        .iter()
        .filter(|(r, i)| {
            i.class == Class::Normal
                && (i.depth <= u32::from(opts.always_depth) || size(**r) >= opts.floor_bytes)
        })
        .map(|(r, i)| (*r, i.depth))
        .collect();
    cands.sort_unstable_by(|a, b| {
        size(b.0)
            .cmp(&size(a.0))
            .then(a.1.cmp(&b.1))
            .then(a.0.cmp(&b.0))
    });
    cands.truncate(opts.max_entries.max(1));
    cands.sort_unstable_by(|a, b| {
        a.1.cmp(&b.1)
            .then(size(b.0).cmp(&size(a.0)))
            .then(a.0.cmp(&b.0))
    });
    cands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mft::{AttrFlags, DataSize, FileName, Namespace};

    fn rec(ref_no: u64, parent: u64, name: &str, is_dir: bool, alloc: u64) -> FileRecord {
        FileRecord {
            ref_no,
            seq: 1,
            in_use: true,
            is_dir,
            base_ref: None,
            base_seq: None,
            names: vec![FileName {
                parent_ref: parent,
                name: name.to_string(),
                namespace: Namespace::Win32,
            }],
            data: (!is_dir).then_some(DataSize {
                allocated: alloc,
                real: alloc,
                resident: false,
                sparse: false,
                compressed: false,
            }),
            other_allocated: 0,
            has_attribute_list: false,
            flags: AttrFlags::default(),
            modified_unix: Some(1_700_000_000),
        }
    }

    fn dir(r: u64, p: u64, n: &str) -> FileRecord {
        rec(r, p, n, true, 0)
    }

    fn file(r: u64, p: u64, n: &str, a: u64) -> FileRecord {
        rec(r, p, n, false, a)
    }

    fn root() -> FileRecord {
        dir(ROOT_REF, ROOT_REF, ".")
    }

    fn keep_all() -> BuildOpts {
        BuildOpts {
            floor_bytes: 0,
            always_depth: 255,
            ..BuildOpts::default()
        }
    }

    fn build_at(label: &str, recs: Vec<FileRecord>, opts: &BuildOpts) -> VolumeTree {
        let mut b = TreeBuilder::new(label);
        for r in recs {
            b.add(r);
        }
        b.finish(opts)
    }

    fn build(recs: Vec<FileRecord>, opts: &BuildOpts) -> VolumeTree {
        build_at(r"C:\", recs, opts)
    }

    fn get<'a>(t: &'a VolumeTree, path: &str) -> Option<&'a DirEntry> {
        let paths = t.paths();
        let i = paths.iter().position(|p| p.eq_ignore_ascii_case(path))?;
        t.dirs.get(i)
    }

    fn size(t: &VolumeTree, path: &str) -> u64 {
        get(t, path)
            .unwrap_or_else(|| panic!("{path} kept"))
            .allocated
    }

    #[test]
    fn sums_subtree_allocated() {
        let mut a = dir(30, ROOT_REF, "A");
        a.other_allocated = 10; // its $INDEX_ALLOCATION
        let t = build(
            vec![
                root(),
                a,
                dir(31, 30, "B"),
                file(40, 31, "f1", 100),
                file(41, 30, "f2", 50),
                file(42, ROOT_REF, "top.bin", 7),
            ],
            &keep_all(),
        );
        assert_eq!(size(&t, r"C:\A\B"), 100);
        assert_eq!(size(&t, r"C:\A"), 160);
        assert_eq!(size(&t, r"C:\"), 167);
        assert_eq!(get(&t, r"C:\A").expect("A").files, 2);
        assert_eq!(get(&t, r"C:\").expect("root").files, 3);
        assert_eq!(t.dirs[0].parent, None);
        assert_eq!(t.dirs[0].name, r"C:\");
        assert!(t.dirs.iter().enumerate().all(|(i, d)| d.id as usize == i));
        assert_eq!(t.total_allocated, 167);
    }

    #[test]
    fn folder_mount_paths_render_under_mount() {
        let t = build_at(
            r"C:\dev\",
            vec![root(), dir(30, ROOT_REF, "proj"), file(40, 30, "big", 9)],
            &keep_all(),
        );
        assert_eq!(t.dirs[0].name, r"C:\dev\");
        assert_eq!(size(&t, r"C:\dev\proj"), 9);
        assert_eq!(t.top_files[0].path, r"C:\dev\proj\big");
    }

    #[test]
    fn hard_link_counted_once() {
        let mut f = file(40, 30, "linked", 1000);
        f.names.push(FileName {
            parent_ref: 31,
            name: "linked".into(),
            namespace: Namespace::Posix,
        });
        let t = build(
            vec![root(), dir(30, ROOT_REF, "A"), dir(31, ROOT_REF, "B"), f],
            &keep_all(),
        );
        assert_eq!(size(&t, r"C:\A"), 1000, "first Win32 name's parent wins");
        assert_eq!(size(&t, r"C:\B"), 0);
        assert_eq!(size(&t, r"C:\"), 1000);
        assert_eq!(t.top_files.len(), 1);
    }

    #[test]
    fn badclus_goes_to_metadata() {
        let mut badclus = file(8, ROOT_REF, "$BadClus", 0);
        badclus.other_allocated = 4096; // named sparse $Bad: ≈ 0 real clusters
        let mut root = root();
        root.other_allocated = 64; // root's own index
        let t = build(
            vec![
                root,
                badclus,
                file(0, ROOT_REF, "$MFT", 1 << 20),
                dir(11, ROOT_REF, "$Extend"),
                file(40, 11, "$UsnJrnl", 1000),
                file(41, ROOT_REF, "$Secure-like", 5),
                dir(42, ROOT_REF, "$Recycle.Bin"),
                file(43, 42, "deleted.bin", 300),
                file(44, ROOT_REF, "real.txt", 3),
            ],
            &keep_all(),
        );
        assert_eq!(
            t.metadata_bytes,
            4096 + 64 + (1 << 20) + 1000,
            "records 0-23 and everything under them ($Extend)"
        );
        assert_eq!(
            size(&t, r"C:\"),
            8,
            "root-level $ user folders are ordinary folders; metafiles never summed"
        );
        assert!(get(&t, r"C:\$Extend").is_none());
        assert!(get(&t, r"C:\$Recycle.Bin").is_some(), "an ordinary folder");
        assert_eq!(
            t.other_users_bytes, 300,
            "a loose bin file is not the owner's"
        );
        assert!(t.top_files.iter().all(|f| !f.path.contains("$UsnJrnl")));
        assert!(t.top_files.iter().any(|f| f.path == r"C:\$Secure-like"));
        assert_eq!(t.total_allocated, t.metadata_bytes + 8 + 300);
    }

    #[test]
    fn orphan_parent_goes_to_unresolved() {
        let t = build(
            vec![
                root(),
                file(40, 999, "lost.bin", 70),
                dir(50, 51, "loopA"),
                dir(51, 50, "loopB"),
                file(52, 50, "in-loop", 20),
                file(53, 40, "child-of-file", 5),
                file(41, ROOT_REF, "ok", 1),
            ],
            &keep_all(),
        );
        assert_eq!(t.unresolved_bytes, 95);
        assert_eq!(size(&t, r"C:\"), 1);
        assert_eq!(t.dirs.len(), 1, "cyclic dirs are not kept");
        assert_eq!(t.total_allocated, 96);
    }

    #[test]
    fn extension_footprint_merges_into_base() {
        let mut base = file(40, 30, "big.vhdx", 0);
        base.seq = 7;
        base.data = None; // the $DATA lives in the extension
        base.has_attribute_list = true;
        let mut ext = file(41, 0, "", 5000);
        ext.names.clear();
        ext.other_allocated = 100;
        ext.base_ref = Some(40);
        ext.base_seq = Some(7);
        // Extension first: order must not matter.
        let t = build(
            vec![ext, root(), dir(30, ROOT_REF, "vm"), base],
            &keep_all(),
        );
        assert_eq!(size(&t, r"C:\vm"), 5100);
        assert_eq!(get(&t, r"C:\vm").expect("vm").files, 1, "base counted once");
        assert_eq!(t.top_files[0].allocated, 5100);
        assert_eq!(t.unresolved_bytes, 0);
    }

    #[test]
    fn stale_extension_goes_to_unresolved() {
        let mut base = file(40, 30, "reused.bin", 10);
        base.seq = 8;
        let mut stale = file(41, 0, "", 5000);
        stale.names.clear();
        stale.base_ref = Some(40);
        stale.base_seq = Some(7);
        let mut homeless = file(42, 0, "", 30);
        homeless.names.clear();
        homeless.base_ref = Some(77);
        homeless.base_seq = Some(1);
        let t = build(
            vec![root(), dir(30, ROOT_REF, "d"), base, stale, homeless],
            &keep_all(),
        );
        assert_eq!(size(&t, r"C:\d"), 10);
        assert_eq!(t.unresolved_bytes, 5030);
    }

    fn profiles() -> Vec<FileRecord> {
        vec![
            root(),
            dir(30, ROOT_REF, "Users"),
            dir(31, 30, "bob"),
            dir(32, 31, "Secret Plans"),
            file(40, 32, "bob-diary.docx", 1000),
            file(41, 31, "bob.dat", 500),
            dir(33, 30, "Public"),
            file(42, 33, "shared.txt", 10),
            dir(34, 30, "Me"),
            file(43, 34, "mine.txt", 20),
        ]
    }

    #[test]
    fn other_profiles_aggregated_on_any_volume() {
        let opts = BuildOpts {
            owner_profile: Some(r"D:\Users\me".into()),
            ..keep_all()
        };
        let t = build(profiles(), &opts);
        assert_eq!(t.other_users_bytes, 1520, "bob and C:\\Users\\Me");
        assert_eq!(
            size(&t, r"C:\Users"),
            10,
            "other users are their own bucket"
        );
        assert_eq!(size(&t, r"C:\"), 10);
        assert_eq!(t.total_allocated, 1530);
        assert!(get(&t, r"C:\Users\Public").is_some());
        for gone in ["bob", "Secret Plans", "Me"] {
            assert!(t.dirs.iter().all(|d| d.name != gone), "{gone} hidden");
        }
        assert!(
            t.top_files
                .iter()
                .all(|f| !f.path.contains("bob") && !f.path.contains("mine")),
            "{:?}",
            t.top_files
        );
    }

    #[test]
    fn owner_profile_kept() {
        let opts = BuildOpts {
            owner_profile: Some(r"c:\users\ME\".into()),
            ..keep_all()
        };
        let t = build(profiles(), &opts);
        assert_eq!(size(&t, r"C:\Users\Me"), 20);
        assert_eq!(t.other_users_bytes, 1500);
        assert!(
            t.top_files
                .iter()
                .any(|f| f.path == r"C:\Users\Me\mine.txt")
        );
    }

    #[test]
    fn windows_old_profiles_aggregated() {
        let opts = BuildOpts {
            owner_profile: Some(r"C:\Users\me".into()),
            ..keep_all()
        };
        let t = build(
            vec![
                root(),
                dir(30, ROOT_REF, "Windows.old"),
                dir(31, 30, "Users"),
                dir(32, 31, "bob"),
                dir(33, 32, "Videos"),
                file(40, 33, "bob-holiday.mp4", 9000),
                dir(34, 31, "Public"),
                file(41, 34, "pub.txt", 1),
                dir(35, 30, "Windows"),
                file(42, 35, "old.dll", 50),
            ],
            &opts,
        );
        assert_eq!(t.other_users_bytes, 9000);
        assert!(t.dirs.iter().all(|d| d.name != "bob" && d.name != "Videos"));
        assert!(t.top_files.iter().all(|f| !f.path.contains("bob")));
        assert_eq!(size(&t, r"C:\Windows.old"), 51);
        assert!(get(&t, r"C:\Windows.old\Users\Public").is_some());
    }

    #[test]
    fn recycle_bin_other_sids_aggregated() {
        let recs = vec![
            root(),
            dir(30, ROOT_REF, "$Recycle.Bin"),
            dir(31, 30, "S-1-5-21-1-2-3-1000"),
            file(40, 31, "$RMINE.docx", 100),
            dir(32, 30, "S-1-5-21-1-2-3-1001"),
            file(41, 32, "$RBOB.docx", 700),
            dir(33, 30, "S-1-5-18"),
            file(42, 33, "$RSYS.bin", 5),
            dir(34, 30, "S-1-12-1-11-22-33-44"),
            dir(35, 34, "$RENTRA"),
            file(43, 35, "entra-diary.docx", 2000),
            file(44, 30, "desktop.ini", 1),
        ];
        let mine = BuildOpts {
            owner_sid: Some("S-1-5-21-1-2-3-1000".into()),
            ..keep_all()
        };
        let t = build(recs.clone(), &mine);
        assert_eq!(
            t.other_users_bytes,
            700 + 5 + 2000 + 1,
            "everything but the owner's bin"
        );
        assert_eq!(size(&t, r"C:\$Recycle.Bin"), 100);
        assert!(
            t.dirs
                .iter()
                .all(|d| d.name != "$RENTRA" && !d.name.starts_with("S-1-12"))
        );
        assert!(
            t.top_files
                .iter()
                .all(|f| !f.path.contains("entra") && !f.path.contains("desktop"))
        );
        assert!(get(&t, r"C:\$Recycle.Bin\S-1-5-21-1-2-3-1000").is_some());
        assert!(t.dirs.iter().all(|d| d.name != "S-1-5-21-1-2-3-1001"));
        assert!(t.top_files.iter().all(|f| !f.path.contains("BOB")));

        let unknown = build(recs, &keep_all());
        assert_eq!(unknown.other_users_bytes, 2806, "no owner SID: fail closed");
        assert_eq!(size(&unknown, r"C:\$Recycle.Bin"), 0);
    }

    #[test]
    fn project_marker_flag_set_on_parent() {
        let t = build(
            vec![
                root(),
                dir(30, ROOT_REF, "dev"),
                dir(31, 30, "rusty"),
                file(40, 31, "Cargo.toml", 1),
                dir(32, 31, "target"),
                dir(33, 30, "dotnet"),
                file(41, 33, "App.SLN", 1),
                dir(34, 30, "notes"),
                file(42, 34, "build.txt", 1),
            ],
            &keep_all(),
        );
        let flags = |p: &str| get(&t, p).expect(p).flags;
        assert!(flags(r"C:\dev\rusty").has_project_marker);
        assert!(!flags(r"C:\dev\rusty\target").has_project_marker);
        assert!(flags(r"C:\dev\dotnet").has_project_marker);
        assert!(!flags(r"C:\dev\notes").has_project_marker);
    }

    fn deep() -> Vec<FileRecord> {
        vec![
            root(),
            dir(30, ROOT_REF, "a"),
            dir(31, 30, "b"),
            dir(32, 31, "small"),
            file(40, 32, "s", 10),
            dir(33, 31, "big"),
            file(41, 33, "g", 1000),
            dir(34, ROOT_REF, "tiny"),
            file(42, 34, "t", 1),
        ]
    }

    #[test]
    fn prune_keeps_depth_and_floor_and_cap() {
        let opts = BuildOpts {
            floor_bytes: 100,
            always_depth: 2,
            ..BuildOpts::default()
        };
        let t = build(deep(), &opts);
        assert!(get(&t, r"C:\tiny").is_some(), "depth 1 always kept");
        assert!(get(&t, r"C:\a\b").is_some(), "depth 2 always kept");
        assert!(get(&t, r"C:\a\b\big").is_some(), "over the floor");
        assert!(get(&t, r"C:\a\b\small").is_none(), "deep and small");

        let capped = build(
            deep(),
            &BuildOpts {
                max_entries: 3,
                ..opts
            },
        );
        let names: Vec<&str> = capped.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, [r"C:\", "a", "b"], "largest first; parents first");
    }

    #[test]
    fn pruned_bytes_stay_in_parent() {
        let opts = BuildOpts {
            floor_bytes: 100,
            always_depth: 2,
            ..BuildOpts::default()
        };
        let t = build(deep(), &opts);
        let b = get(&t, r"C:\a\b").expect("b");
        assert_eq!(b.allocated, 1010);
        let kept_children: u64 = t
            .dirs
            .iter()
            .filter(|d| d.parent == Some(b.id))
            .map(|d| d.allocated)
            .sum();
        assert_eq!(b.allocated - kept_children, 10, "pruned 'small' remains");
        assert_eq!(b.files, 2);
    }

    #[test]
    fn top_files_excludes_other_users() {
        let mut recs = profiles();
        let mut old = file(44, ROOT_REF, "old.iso", 700);
        old.modified_unix = Some(1_600_000_000);
        recs.push(old);
        recs.push(file(45, ROOT_REF, "empty", 0));
        let opts = BuildOpts {
            owner_profile: Some(r"C:\Users\Me".into()),
            top_files: 2,
            ..keep_all()
        };
        let t = build(recs, &opts);
        assert_eq!(
            t.top_files,
            vec![
                FileEntry {
                    path: r"C:\old.iso".into(),
                    allocated: 700,
                    modified_unix: 1_600_000_000
                },
                FileEntry {
                    path: r"C:\Users\Me\mine.txt".into(),
                    allocated: 20,
                    modified_unix: 1_700_000_000
                },
            ],
            "bob's 1000-byte file is larger but hidden"
        );
    }

    #[test]
    fn budget_overruns_are_reported_not_fatal() {
        let mut b = TreeBuilder::new(r"C:\");
        b.set_budget(8, usize::MAX);
        b.add(root());
        b.add(dir(30, ROOT_REF, "short"));
        assert!(!b.over_budget());
        b.add(dir(31, ROOT_REF, "far-too-long"));
        assert!(b.over_budget(), "name arena cap");
        let mut b = TreeBuilder::new(r"C:\");
        b.set_budget(usize::MAX, 1);
        let mut ext = file(40, ROOT_REF, "x", 10);
        ext.base_ref = Some(41);
        ext.base_seq = Some(1);
        b.add(ext);
        assert!(b.over_budget(), "extension cap");
        let mut b = TreeBuilder::new(r"C:\");
        b.set_file_name_floor(1 << 20);
        b.try_reserve(1000).unwrap();
        b.add(root());
        assert!(!b.over_budget());
    }

    #[test]
    fn bad_cluster_bytes_are_record_8_kept_inside_metadata() {
        // `$BadClus` with one real bad run (3 clusters), keyed by record
        // number, whatever the name.
        let t = build(
            vec![
                root(),
                file(8, ROOT_REF, "renamed-anyway", 3 * 4096),
                file(9, ROOT_REF, "$Secure", 100),
            ],
            &keep_all(),
        );
        assert_eq!(t.bad_cluster_bytes, 3 * 4096);
        assert_eq!(t.metadata_bytes, 3 * 4096 + 100, "still in metadata");
        let none = build(vec![root()], &keep_all());
        assert_eq!(none.bad_cluster_bytes, 0);
    }

    #[test]
    fn old_snapshot_without_bad_cluster_bytes_loads_as_zero() {
        let t: VolumeTree = serde_json::from_str(
            r#"{"dirs":[],"topFiles":[],"metadataBytes":1,"otherUsersBytes":0,"unresolvedBytes":0,"totalAllocated":1}"#,
        )
        .unwrap();
        assert_eq!(t.bad_cluster_bytes, 0);
        let mut t2 = t.clone();
        t2.bad_cluster_bytes = 7;
        let back: VolumeTree = serde_json::from_str(&serde_json::to_string(&t2).unwrap()).unwrap();
        assert_eq!(back.bad_cluster_bytes, 7);
    }

    #[test]
    fn ntfs_metafiles_never_appear_in_dirs_or_top_files() {
        let mut recs = vec![root()];
        for r in 0..FIRST_USER_REF {
            if r != ROOT_REF {
                recs.push(file(r, ROOT_REF, &format!("$meta{r}"), 1 << 30));
            }
        }
        // `$Extend` (record 11) is a directory; its children are metafiles too.
        recs.push(dir(11, ROOT_REF, "$Extend"));
        recs.push(dir(40, 11, "$RmMetadata"));
        recs.push(file(41, 11, "$UsnJrnl", 1 << 31));
        recs.push(file(42, 40, "$Txf", 1 << 29));
        recs.push(dir(30, ROOT_REF, "Users"));
        recs.push(file(43, 30, "real.bin", 4096));
        let t = build(recs, &keep_all());
        let paths = t.paths();
        assert_eq!(paths, vec![r"C:\".to_string(), r"C:\Users".to_string()]);
        let top: Vec<&str> = t.top_files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(top, vec![r"C:\Users\real.bin"]);
        assert!(t.metadata_bytes >= (1 << 31) + (1 << 29));
    }

    #[test]
    fn file_name_floor_keeps_sums_and_flags_but_drops_small_names() {
        let mut b = TreeBuilder::new(r"C:\");
        b.set_file_name_floor(1000);
        let mut listed = file(43, 30, "fragmented", 10);
        listed.has_attribute_list = true;
        for r in [
            root(),
            dir(30, ROOT_REF, "proj"),
            file(40, 30, ".git", 10),
            file(41, 30, "Cargo.toml", 10),
            file(42, 30, "big", 5000),
            listed,
        ] {
            b.add(r);
        }
        let t = b.finish(&keep_all());
        let proj = get(&t, r"C:\proj").expect("proj");
        assert!(proj.flags.has_git_file && proj.flags.has_project_marker);
        assert_eq!((proj.allocated, proj.files), (5030, 4));
        let top: Vec<&str> = t.top_files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(top, vec![r"C:\proj\big", r"C:\proj\fragmented"]);
    }

    #[test]
    fn git_file_flag_marks_worktree() {
        let t = build(
            vec![
                root(),
                dir(30, ROOT_REF, "dev"),
                dir(31, 30, ".worktrees"),
                dir(32, 31, "feat"),
                file(40, 32, ".git", 0),
                dir(33, 32, "target"),
                dir(34, 31, "old"),
                dir(35, 30, "repo"),
                dir(36, 35, ".git"),
            ],
            &keep_all(),
        );
        let flags = |p: &str| get(&t, p).expect(p).flags;
        assert_eq!(
            flags(r"C:\dev\.worktrees\feat"),
            DirFlags {
                has_git_file: true,
                has_git_dir: false,
                under_worktrees_dir: true,
                has_project_marker: false
            }
        );
        assert!(flags(r"C:\dev\.worktrees\old").under_worktrees_dir);
        assert!(!flags(r"C:\dev\.worktrees\old").has_git_file);
        assert!(flags(r"C:\dev\.worktrees\feat\target").is_empty());
        assert!(flags(r"C:\dev\repo").has_git_dir);
        assert!(flags(r"C:\dev\.worktrees").is_empty());
    }

    fn tree_json(dirs: &str) -> String {
        format!(
            r#"{{"dirs":{dirs},"topFiles":[],"metadataBytes":0,"otherUsersBytes":0,"unresolvedBytes":0,"totalAllocated":0}}"#
        )
    }

    #[test]
    fn ids_not_serialized_and_rebuilt_on_load() {
        let t = build(
            vec![root(), dir(30, ROOT_REF, "a"), dir(31, 30, "b")],
            &keep_all(),
        );
        let json = serde_json::to_string(&t).expect("ser");
        assert!(!json.contains("\"id\""), "{json}");
        let back: VolumeTree = serde_json::from_str(&json).expect("de");
        assert_eq!(back, t);
        assert_eq!(back.dirs[2].id, 2);
    }

    #[test]
    fn bad_parent_indices_rejected() {
        let d = |name: &str, parent: &str| {
            format!(r#"{{"name":"{name}"{parent},"allocated":0,"files":0}}"#)
        };
        for (dirs, why) in [
            (
                format!("[{}]", d("r", r#","parent":0"#)),
                "root with a parent",
            ),
            (format!("[{},{}]", d("r", ""), d("a", "")), "second root"),
            (
                format!("[{},{}]", d("r", ""), d("a", r#","parent":1"#)),
                "self parent",
            ),
            (
                format!(
                    "[{},{},{}]",
                    d("r", ""),
                    d("a", r#","parent":2"#),
                    d("b", r#","parent":0"#)
                ),
                "forward parent",
            ),
        ] {
            assert!(
                serde_json::from_str::<VolumeTree>(&tree_json(&dirs)).is_err(),
                "{why}"
            );
        }
        let ok = format!("[{},{}]", d("r", ""), d("a", r#","parent":0"#));
        assert!(serde_json::from_str::<VolumeTree>(&tree_json(&ok)).is_ok());
        assert!(serde_json::from_str::<VolumeTree>(&tree_json("[]")).is_ok());
    }

    #[test]
    fn dir_flags_serialize_as_bits() {
        let f = DirFlags {
            has_git_file: true,
            has_git_dir: false,
            under_worktrees_dir: true,
            has_project_marker: true,
        };
        let s = serde_json::to_string(&f).expect("ser");
        assert_eq!(s, "13");
        assert_eq!(serde_json::from_str::<DirFlags>(&s).expect("de"), f);
    }
}
