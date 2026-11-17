//! Synthetic MFT `FILE` record builder for tests.
//!
//! Builds 1 KiB records with a 512-byte update-sequence stride, in either the
//! in-memory form (what [`super::parse_record`] expects, fixups already
//! applied) or the on-disk form (sector tails replaced by the update sequence
//! number, as read from the volume).

pub(crate) const RECORD_SIZE: usize = 1024;
pub(crate) const STRIDE: usize = 512;
const USA_OFFSET: usize = 48;
const USA_COUNT: usize = RECORD_SIZE / STRIDE + 1;
const FIRST_ATTR: usize = 56;
pub(crate) const USN: u16 = 0x0A0B;

/// Options for a non-resident attribute (`$DATA` unless `ty` says otherwise).
pub(crate) struct NonResident<'a> {
    pub ty: u32,
    pub name: &'a str,
    pub start_vcn: u64,
    pub allocated: u64,
    pub real: u64,
    pub flags: u16,
    pub total_allocated: Option<u64>,
    pub runlist: &'a [u8],
}

impl Default for NonResident<'_> {
    fn default() -> Self {
        NonResident {
            ty: 0x80,
            name: "",
            start_vcn: 0,
            allocated: 8192,
            real: 5000,
            flags: 0,
            total_allocated: None,
            runlist: &[0x11, 0x02, 0x10],
        }
    }
}

pub(crate) struct RecordBuilder {
    flags: u16,
    seq: u16,
    base_ref: u64,
    attrs: Vec<Vec<u8>>,
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn put(buf: &mut [u8], off: usize, bytes: &[u8]) {
    buf[off..off + bytes.len()].copy_from_slice(bytes);
}

fn resident_attr(ty: u32, name: &str, value: &[u8]) -> Vec<u8> {
    let name = utf16le(name);
    let value_off = align8(24 + name.len());
    let len = align8(value_off + value.len());
    let mut a = vec![0u8; len];
    put(&mut a, 0, &ty.to_le_bytes());
    put(&mut a, 4, &(len as u32).to_le_bytes());
    a[9] = (name.len() / 2) as u8;
    put(&mut a, 10, &24u16.to_le_bytes());
    put(&mut a, 16, &(value.len() as u32).to_le_bytes());
    put(&mut a, 20, &(value_off as u16).to_le_bytes());
    put(&mut a, 24, &name);
    put(&mut a, value_off, value);
    a
}

impl RecordBuilder {
    pub(crate) fn file() -> Self {
        RecordBuilder {
            flags: 0x0001,
            seq: 1,
            base_ref: 0,
            attrs: Vec::new(),
        }
    }

    pub(crate) fn dir() -> Self {
        RecordBuilder {
            flags: 0x0003,
            ..Self::file()
        }
    }

    pub(crate) fn not_in_use(mut self) -> Self {
        self.flags &= !0x0001;
        self
    }

    pub(crate) fn seq(mut self, seq: u16) -> Self {
        self.seq = seq;
        self
    }

    pub(crate) fn extension_of(mut self, base: u64, base_seq: u16) -> Self {
        self.base_ref = base | (u64::from(base_seq) << 48);
        self
    }

    pub(crate) fn std_info(mut self, modified_filetime: u64, file_attrs: u32) -> Self {
        let mut v = vec![0u8; 72];
        put(&mut v, 0, &(modified_filetime - 1).to_le_bytes()); // created
        put(&mut v, 8, &modified_filetime.to_le_bytes());
        put(&mut v, 16, &modified_filetime.to_le_bytes());
        put(&mut v, 24, &modified_filetime.to_le_bytes());
        put(&mut v, 32, &file_attrs.to_le_bytes());
        self.attrs.push(resident_attr(0x10, "", &v));
        self
    }

    /// `namespace`: 0 POSIX, 1 Win32, 2 DOS, 3 Win32 & DOS. The parent
    /// reference gets a sequence number in its top 16 bits, which the parser
    /// must mask off.
    pub(crate) fn file_name(mut self, parent: u64, name: &str, namespace: u8) -> Self {
        let n = utf16le(name);
        let mut v = vec![0u8; 66 + n.len()];
        put(&mut v, 0, &(parent | (7u64 << 48)).to_le_bytes());
        v[64] = (n.len() / 2) as u8;
        v[65] = namespace;
        put(&mut v, 66, &n);
        self.attrs.push(resident_attr(0x30, "", &v));
        self
    }

    pub(crate) fn resident_data(mut self, name: &str, len: usize) -> Self {
        self.attrs
            .push(resident_attr(0x80, name, &vec![0x5Au8; len]));
        self
    }

    pub(crate) fn nonresident_data(mut self, o: NonResident<'_>) -> Self {
        let name = utf16le(o.name);
        let header = if o.total_allocated.is_some() { 72 } else { 64 };
        let run_off = align8(header + name.len());
        let len = align8(run_off + o.runlist.len() + 1);
        let mut a = vec![0u8; len];
        put(&mut a, 0, &o.ty.to_le_bytes());
        put(&mut a, 4, &(len as u32).to_le_bytes());
        a[8] = 1;
        a[9] = (name.len() / 2) as u8;
        put(&mut a, 10, &(header as u16).to_le_bytes());
        put(&mut a, 12, &o.flags.to_le_bytes());
        put(&mut a, 16, &o.start_vcn.to_le_bytes());
        put(&mut a, 24, &(o.start_vcn + 1).to_le_bytes());
        put(&mut a, 32, &(run_off as u16).to_le_bytes());
        put(&mut a, 40, &o.allocated.to_le_bytes());
        put(&mut a, 48, &o.real.to_le_bytes());
        put(&mut a, 56, &o.real.to_le_bytes());
        if let Some(t) = o.total_allocated {
            put(&mut a, 64, &t.to_le_bytes());
        }
        put(&mut a, header, &name);
        put(&mut a, run_off, o.runlist);
        self.attrs.push(a);
        self
    }

    pub(crate) fn attribute_list(mut self) -> Self {
        self.attrs.push(resident_attr(0x20, "", &[0u8; 32]));
        self
    }

    /// In-memory form: fixups already applied.
    pub(crate) fn build(&self) -> Vec<u8> {
        let mut r = vec![0u8; RECORD_SIZE];
        put(&mut r, 0, b"FILE");
        put(&mut r, 4, &(USA_OFFSET as u16).to_le_bytes());
        put(&mut r, 6, &(USA_COUNT as u16).to_le_bytes());
        put(&mut r, 16, &self.seq.to_le_bytes());
        put(&mut r, 18, &1u16.to_le_bytes());
        put(&mut r, 20, &(FIRST_ATTR as u16).to_le_bytes());
        put(&mut r, 22, &self.flags.to_le_bytes());
        put(&mut r, 28, &(RECORD_SIZE as u32).to_le_bytes());
        put(&mut r, 32, &self.base_ref.to_le_bytes());
        let mut a = FIRST_ATTR;
        for attr in &self.attrs {
            put(&mut r, a, attr);
            a += attr.len();
        }
        put(&mut r, a, &0xFFFF_FFFFu32.to_le_bytes());
        put(&mut r, 24, &((a + 8) as u32).to_le_bytes());
        // Update sequence array: the USN, then each sector's original tail.
        put(&mut r, USA_OFFSET, &USN.to_le_bytes());
        for i in 1..USA_COUNT {
            let tail = i * STRIDE - 2;
            let orig = [r[tail], r[tail + 1]];
            put(&mut r, USA_OFFSET + 2 * i, &orig);
        }
        r
    }

    /// On-disk form: every sector's last two bytes replaced by the USN.
    pub(crate) fn build_on_disk(&self) -> Vec<u8> {
        let mut r = self.build();
        for i in 1..USA_COUNT {
            put(&mut r, i * STRIDE - 2, &USN.to_le_bytes());
        }
        r
    }
}
