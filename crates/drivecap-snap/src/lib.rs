//! # drivecap-snap — pure snapshot core for Drivecap's "investigate" feature.
//!
//! Everything here is pure: it takes bytes and values in and returns values
//! out, with no Win32 and no I/O (except [`store::FsStore`]'s std file I/O),
//! so it is fully unit-testable. The elevated
//! helper in `drivecap-cli` reads raw volume bytes and feeds them in; the
//! tray app and the investigate window consume the results.
//!
//! ## Module map
//!
//! - [`mft`] — NTFS MFT `FILE` record parsing: update-sequence fixups,
//!   `$STANDARD_INFORMATION`, `$FILE_NAME`, unnamed `$DATA` sizes,
//!   `$ATTRIBUTE_LIST` detection and data-run (runlist) decoding.
//! - [`tree`] — aggregation of records into a pruned per-folder size tree
//!   plus a largest-files list.
//! - [`privacy`] — which folders are another account's profile.
//! - [`snapshot`] — the snapshot JSON format.
//! - [`store`] — snapshot storage ([`store::SnapStore`]) and retention.
//! - [`compare`] — baseline choice, per-folder changes, sparkline series.
//! - [`classify`] — cleanup categories and safety tags.

pub mod classify;
pub mod compare;
pub mod mft;
pub mod privacy;
pub mod snapshot;
pub mod store;
pub mod tree;
