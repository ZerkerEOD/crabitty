//! Windows build steps for the executable (renderer spec section 10.2,
//! ADR 0110). Nothing happens for other targets.
//!
//! 1. The application manifest, generated from the brand crate (ADR 0119)
//!    and embedded as resource `1` of type `RT_MANIFEST` (24) with
//!    `embed-resource`. Settings and their Microsoft Learn sources
//!    ("Application manifests", read 2026-11-16):
//!    - `dpiAwareness` `PerMonitorV2` (Windows 10 1703+), with `dpiAware`
//!      `true/pm` for older systems that ignore `dpiAwareness`;
//!    - `activeCodePage` `UTF-8` (Windows 10 1903+; "Use UTF-8 code pages
//!      in Windows apps");
//!    - `longPathAware` `true` (Windows 10 1607+, with the system policy);
//!    - `heapType` `SegmentHeap` (Windows 10 2004+);
//!    - `supportedOS` Windows 10 and 11 (both use the same GUID);
//!    - Common Controls 6 (`Microsoft.Windows.Common-Controls` 6.0.0.0;
//!      themed dialogs and the task dialog API);
//!    - `requestedExecutionLevel` `asInvoker`.
//! 2. Release builds (of the main executable only) use the GUI subsystem (no console window flashes when
//!    started from Explorer; spec 10.2, on the owner's Windows checklist), set through
//!    the linker so `main.rs` stays platform-neutral:
//!    `/SUBSYSTEM:WINDOWS` with the console entry point `mainCRTStartup`
//!    (Rust's `main` is unchanged). `--version`, `--help` and argument
//!    errors then go through `AttachConsole(ATTACH_PARENT_PROCESS)`:
//!    `main` calls `crabitty_shell_windows::attach_parent_console` first.
//!    Debug builds keep the console subsystem (and so a console window
//!    when started from Explorer); the owner's checklist uses release.
//!
//! On a non-Windows host (`just check-windows`) the resource compiler may
//! be missing; the manifest is then skipped with a warning, since nothing
//! is linked there. On a Windows host a failure stops the build.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let version = env::var("CARGO_PKG_VERSION").expect("set by cargo");
    let manifest = out.join("app.manifest");
    fs::write(&manifest, manifest_xml(&version)).expect("write the manifest");
    let rc = out.join("app.rc");
    fs::write(&rc, rc_source(&manifest.to_string_lossy())).expect("write the resource script");

    let result = embed_resource::compile(&rc, embed_resource::NONE);
    if cfg!(windows) {
        if let Err(e) = result.manifest_required() {
            panic!("embedding the application manifest failed: {e}");
        }
    } else if let Err(e) = result.manifest_optional() {
        println!("cargo:warning=application manifest not embedded on this host: {e}");
    }

    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if msvc && env::var("PROFILE").as_deref() == Ok("release") {
        // The main executable only: the helper and the console build are
        // console programs.
        let main = crabitty_brand::BINARY_NAME;
        println!("cargo:rustc-link-arg-bin={main}=/SUBSYSTEM:WINDOWS");
        println!("cargo:rustc-link-arg-bin={main}=/ENTRY:mainCRTStartup");
    }
    println!("cargo:rerun-if-env-changed=PROFILE");
}

/// `major.minor.patch` to the four-part `assemblyIdentity` version.
fn four_part(version: &str) -> String {
    let mut parts: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    parts.resize(4, 0);
    parts
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

fn manifest_xml(version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="{name}" version="{version}"/>
  <description>{product}</description>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and Windows 11 -->
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#,
        name = xml_escape(crabitty_brand::APP_ID),
        product = xml_escape(crabitty_brand::PRODUCT_NAME),
        version = four_part(version),
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `1 24 "path"`: resource id 1 (`CREATEPROCESS_MANIFEST_RESOURCE_ID`),
/// type 24 (`RT_MANIFEST`); numbers, so no SDK header is included.
fn rc_source(manifest_path: &str) -> String {
    format!("1 24 \"{}\"\n", manifest_path.replace('\\', "\\\\"))
}
