//! Compact per-record storage for [`super::TreeBuilder`].
//!
//! A volume has millions of records (2.6 M on a 500 GB system drive), so
//! each one is kept as a 24-byte [`Node`] in a vector indexed by MFT
//! number, with every name appended to one UTF-8 arena. Peak memory is
//! then about 24 bytes plus the name per record, instead of a hash map
//! entry and a heap string each.
//!
//! Measured 2026-11-17 on a 550 GB system drive (3.72 M MFT slots), with
//! the helper's 1 MiB file-name floor: the whole helper peaked at a
//! 168.6–169.9 MB working set over three runs, about 89 MB of it this
//! slot array. Accepted
//! against a 250 MB ceiling (the original target was 150 MB).

/// Highest MFT index stored (2^28 records is a 256 GiB MFT): a record
/// beyond it is not placed, and its bytes count as unresolved.
pub(super) const MAX_REF: u64 = (1 << 28) - 1;

/// Longest name stored, in UTF-8 bytes (an NTFS name is at most 255
/// UTF-16 units, so at most 765 bytes).
const NAME_MAX: usize = (1 << NAME_BITS) - 1;
const NAME_BITS: u16 = 10;
const PRESENT: u16 = 1 << NAME_BITS;
const IS_DIR: u16 = 2 << NAME_BITS;
const LINKED: u16 = 4 << NAME_BITS;

/// One base record, trimmed to what aggregation needs.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Node {
    /// On-disk footprint (unnamed `$DATA` plus other non-resident
    /// attributes, extensions merged in).
    pub footprint: u64,
    parent: u32,
    name_off: u32,
    /// Modification time, Unix seconds clamped to `u32` (0 = unknown).
    modified: u32,
    /// Name length (low [`NAME_BITS`] bits) and the flag bits above.
    meta: u16,
    /// Sequence number (checked against extensions' base references).
    pub seq: u16,
}

const _: () = assert!(size_of::<Node>() == 24);

impl Node {
    /// A directory record.
    pub fn is_dir(&self) -> bool {
        self.meta & IS_DIR != 0
    }

    /// `$STANDARD_INFORMATION` modification time, Unix seconds (`None`
    /// when unknown or before 1970).
    pub fn modified_unix(&self) -> Option<i64> {
        (self.modified != 0).then_some(i64::from(self.modified))
    }

    fn present(&self) -> bool {
        self.meta & PRESENT != 0
    }

    fn name_len(&self) -> usize {
        usize::from(self.meta & NAME_MAX as u16)
    }
}

/// Records by MFT index, names in one arena.
#[derive(Debug)]
pub(super) struct NodeStore {
    nodes: Vec<Node>,
    names: String,
    count: usize,
    /// Most arena bytes allowed; a name past it is not stored.
    name_cap: usize,
    /// A name was refused for [`NodeStore::name_cap`].
    names_exceeded: bool,
}

impl Default for NodeStore {
    fn default() -> Self {
        NodeStore {
            nodes: Vec::new(),
            names: String::new(),
            count: 0,
            name_cap: u32::MAX as usize,
            names_exceeded: false,
        }
    }
}

impl NodeStore {
    /// Reserve room for records `0..records` and `name_bytes` of names
    /// (capped at the arena limit), failing instead of aborting when the
    /// memory is not there.
    pub fn try_reserve(
        &mut self,
        records: usize,
        name_bytes: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        let records = records.min(MAX_REF as usize + 1);
        self.nodes
            .try_reserve_exact(records.saturating_sub(self.nodes.len()))?;
        self.names.try_reserve(name_bytes.min(self.name_cap))
    }

    /// Store at most `bytes` of names (default: the 4 GiB the arena can
    /// index); see [`NodeStore::names_exceeded`].
    pub fn set_name_cap(&mut self, bytes: usize) {
        self.name_cap = bytes.min(u32::MAX as usize);
    }

    /// Some name was not stored because the arena reached its cap.
    pub fn names_exceeded(&self) -> bool {
        self.names_exceeded
    }

    /// Store record `r` (replacing an earlier one at `r`). `false` when `r`
    /// is beyond [`MAX_REF`] and nothing was stored.
    pub fn insert(
        &mut self,
        r: u64,
        seq: u16,
        is_dir: bool,
        link: Option<(u64, &str)>,
        footprint: u64,
        modified_unix: Option<i64>,
    ) -> bool {
        if r > MAX_REF {
            return false;
        }
        let i = r as usize;
        if i >= self.nodes.len() {
            self.nodes.resize(i + 1, Node::default());
        }
        if !self.nodes[i].present() {
            self.count += 1;
        }
        let modified = modified_unix.map_or(0, |t| t.clamp(0, i64::from(u32::MAX)) as u32);
        self.nodes[i] = Node {
            footprint,
            modified,
            seq,
            meta: PRESENT | if is_dir { IS_DIR } else { 0 },
            ..Node::default()
        };
        if let Some(link) = link {
            self.set_link(r, link);
        }
        true
    }

    /// Give record `r` its parent and name. A parent beyond [`MAX_REF`]
    /// (never a stored record), an over-long name or a full arena leaves it
    /// without one, so it resolves as unplaced.
    pub fn set_link(&mut self, r: u64, (parent, name): (u64, &str)) {
        let off = self.names.len();
        let in_cap = off.saturating_add(name.len()) <= self.name_cap;
        self.names_exceeded |= !in_cap;
        let fits = parent <= MAX_REF && name.len() <= NAME_MAX && in_cap;
        let Some(n) = self.get_mut(r) else { return };
        let flags = n.meta & !(NAME_MAX as u16) & !LINKED;
        if !fits {
            n.meta = flags;
            return;
        }
        n.parent = parent as u32;
        n.name_off = off as u32;
        n.meta = flags | LINKED | name.len() as u16;
        self.names.push_str(name);
    }

    /// Record `r`, if stored.
    pub fn get(&self, r: u64) -> Option<&Node> {
        let n = self.nodes.get(usize::try_from(r).ok()?)?;
        n.present().then_some(n)
    }

    /// Record `r`, if stored, for update.
    pub fn get_mut(&mut self, r: u64) -> Option<&mut Node> {
        let n = self.nodes.get_mut(usize::try_from(r).ok()?)?;
        n.present().then_some(n)
    }

    /// Parent and name of a stored node.
    pub fn node_link(&self, n: &Node) -> Option<(u64, &str)> {
        if n.meta & LINKED == 0 {
            return None;
        }
        let start = n.name_off as usize;
        let name = self.names.get(start..start + n.name_len())?;
        Some((u64::from(n.parent), name))
    }

    /// Parent and name of record `r`.
    pub fn link(&self, r: u64) -> Option<(u64, &str)> {
        self.node_link(self.get(r)?)
    }

    /// Every stored record, by index.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &Node)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.present())
            .map(|(i, n)| (i as u64, n))
    }

    /// Number of stored records.
    pub fn len(&self) -> usize {
        self.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_links_and_replaces_by_index() {
        let mut s = NodeStore::default();
        assert!(s.insert(40, 1, false, Some((30, "a.txt")), 10, Some(5)));
        assert!(s.insert(30, 1, true, Some((5, "dir")), 0, None));
        assert_eq!(s.link(40), Some((30, "a.txt")));
        assert_eq!(s.link(30), Some((5, "dir")));
        assert!(s.get(30).unwrap().is_dir() && !s.get(40).unwrap().is_dir());
        assert_eq!(s.get(40).unwrap().modified_unix(), Some(5));
        assert_eq!(s.get(30).unwrap().modified_unix(), None);
        assert!(s.insert(40, 2, false, None, 20, None));
        assert_eq!(s.len(), 2);
        assert_eq!(s.link(40), None);
        assert_eq!(s.get(40).unwrap().seq, 2);
        assert_eq!(s.get(40).unwrap().footprint, 20);
        assert!(s.get(39).is_none() && s.get(1 << 40).is_none());
        assert_eq!(s.iter().map(|(r, _)| r).collect::<Vec<_>>(), vec![30, 40]);
    }

    #[test]
    fn out_of_range_refs_and_names_are_not_stored_or_linked() {
        let mut s = NodeStore::default();
        assert!(!s.insert(MAX_REF + 1, 1, false, None, 1, None));
        assert!(s.insert(7, 1, false, Some((MAX_REF + 1, "x")), 1, None));
        assert_eq!(s.link(7), None);
        let long = "n".repeat(NAME_MAX + 1);
        assert!(s.insert(8, 1, true, Some((5, &long)), 1, None));
        assert_eq!(s.link(8), None);
        assert!(s.get(8).unwrap().is_dir(), "flags survive a refused name");
        let longest = "é".repeat(255); // 510 bytes
        assert!(s.insert(9, 1, false, Some((5, &longest)), 1, None));
        assert_eq!(s.link(9), Some((5, longest.as_str())));
        assert_eq!(s.len(), 3);
    }

    #[test]
    fn times_outside_u32_clamp() {
        let mut s = NodeStore::default();
        s.insert(1, 1, false, None, 0, Some(-5));
        s.insert(2, 1, false, None, 0, Some(i64::MAX));
        assert_eq!(s.get(1).unwrap().modified_unix(), None);
        assert_eq!(s.get(2).unwrap().modified_unix(), Some(i64::from(u32::MAX)));
    }
}
