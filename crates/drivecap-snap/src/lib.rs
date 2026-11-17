//! # drivecap-snap — pure snapshot core for Drivecap's "investigate" feature.
//!
//! Everything here is pure: it takes bytes and values in and returns values
//! out, with no Win32 and no I/O, so it is fully unit-testable. The elevated
//! helper in `drivecap-cli` reads raw volume bytes and feeds them in; the
//! tray app and the investigate window consume the results.
//!
//! ## Module map
//!
//! - [`mft`] — NTFS MFT `FILE` record parsing: update-sequence fixups,
//!   `$STANDARD_INFORMATION`, `$FILE_NAME`, unnamed `$DATA` sizes,
//!   `$ATTRIBUTE_LIST` detection and data-run (runlist) decoding.

pub mod mft;
