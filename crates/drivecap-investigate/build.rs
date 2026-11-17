//! Windows resources for `drivecap-investigate.exe`: its own version info
//! and icon, plus the same PerMonitorV2 DPI manifest as `drivecap.exe`.
//! `drivecap-cli`'s resource links into `drivecap.exe` only (see its
//! build.rs), so the two never collide.

fn main() {
    #[cfg(windows)]
    {
        const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">True/PM</dpiAware>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 / 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>"#;

        let mut res = winres::WindowsResource::new();
        res.set("FileDescription", "Drivecap — Where did the space go?")
            .set("ProductName", "Drivecap")
            .set("CompanyName", "Drivecap")
            .set("LegalCopyright", "Copyright (c) 2026")
            .set("OriginalFilename", "drivecap-investigate.exe")
            .set("FileVersion", env!("CARGO_PKG_VERSION"))
            .set("ProductVersion", env!("CARGO_PKG_VERSION"))
            .set_manifest(MANIFEST)
            .set_icon("../drivecap-cli/assets/drivecap.ico");
        if let Err(e) = res.compile() {
            panic!("winres: resource compile failed (manifest + version info + icon): {e}");
        }
    }
}
