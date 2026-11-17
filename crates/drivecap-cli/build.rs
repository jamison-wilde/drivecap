//! Windows resources for `drivecap.exe` only: PerMonitorV2 DPI manifest,
//! version info and icon.
//!
//! winres prints its link directives (`rustc-link-lib=resource`) for the
//! whole package, so the lib would carry them into every exe that links
//! it: `drivecap-investigate.exe` has its own resource, and two VERSION
//! resources fail the link (CVT1100). So the resource is compiled in a
//! child run of this build script, whose directives are discarded, and
//! linked into the `drivecap` bin target alone.

fn main() {
    #[cfg(windows)]
    {
        const CHILD: &str = "DRIVECAP_WINRES_CHILD";
        if std::env::var_os(CHILD).is_some() {
            compile_resource();
            return;
        }
        let me = std::env::current_exe().expect("build script path");
        let out = std::process::Command::new(me)
            .env(CHILD, "1")
            .output()
            .expect("run the resource compile step");
        if !out.status.success() {
            panic!(
                "winres: resource compile failed (manifest + version info + icon):\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let res = dir.join("drivecap.res");
        std::fs::copy(dir.join("resource.lib"), &res).expect("compiled resource present");
        println!("cargo:rustc-link-arg-bin=drivecap={}", res.display());
    }
}

/// Compile the resource into `OUT_DIR\resource.lib` (a .res file).
#[cfg(windows)]
fn compile_resource() {
    // Application manifest declaring per-monitor-v2 DPI awareness.
    // Windows parses this BEFORE the process runs any user code, so
    // the card's layout math sees real pixel units from instant
    // zero — no risk of a user32 call (clap, windows-rs init, etc.)
    // locking the DPI context before we can set it at runtime.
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
    res.set("FileDescription", "Drivecap")
        .set("ProductName", "Drivecap")
        .set("CompanyName", "Drivecap")
        .set("LegalCopyright", "Copyright (c) 2026")
        .set("OriginalFilename", "drivecap.exe")
        .set("FileVersion", env!("CARGO_PKG_VERSION"))
        .set("ProductVersion", env!("CARGO_PKG_VERSION"))
        .set_manifest(MANIFEST)
        // Regenerate with `node scripts/app-icon.mjs`.
        .set_icon("assets/drivecap.ico");
    // A silent failure would ship an exe without the DPI manifest
    // (blurry, mis-sized card), version info or icon; fail the build instead.
    if let Err(e) = res.compile() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
