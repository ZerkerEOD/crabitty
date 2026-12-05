//! Windows: writes and embeds the resources of an executable, for the
//! build scripts of the programs that ship:
//!
//! - the application manifest (resource `1`, type `RT_MANIFEST` 24),
//!   generated from the brand crate. Settings and their Microsoft Learn
//!   sources ("Application manifests", read 2026-11-16):
//!   `dpiAwareness` `PerMonitorV2` (Windows 10 1703+) with `dpiAware`
//!   `true/pm` for older systems; `activeCodePage` `UTF-8` (Windows 10
//!   1903+); `longPathAware` `true` (Windows 10 1607+, with the system
//!   policy); `heapType` `SegmentHeap` (Windows 10 2004+); `supportedOS`
//!   Windows 10 and 11 (one GUID); Common Controls 6; and
//!   `requestedExecutionLevel` `asInvoker`;
//! - the icon (resource `1`, type `RT_GROUP_ICON`), the committed
//!   `packaging/windows/app.ico` (made by `scripts/windows/make-ico.sh`).
//!   Explorer shows the icon group with the lowest id, and a window class
//!   loads it with `LoadIconW(instance, 1)`;
//! - the version information (`VERSIONINFO`, "VERSIONINFO resource" on
//!   Microsoft Learn): the four-part number of the package version (the
//!   version a person sees, 0.0.0 today), the product name and the
//!   company name from the brand crate, the program's own description
//!   (which Task Manager shows as the process name) and the name it is
//!   installed under, and the build id.
//!
//! Each program gets a script of its own, linked to that program only
//! (`embed_resource::compile_for`), so that a package with several
//! programs gives each its own description and file name.
//!
//! Nothing happens for other targets. On a non-Windows host (`just
//! check-windows`) the resource compiler may be missing; the resources are
//! then skipped with a warning, since nothing is linked there. On a
//! Windows host a failure stops the build.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The brand crate, so that a build script names its programs by the
/// brand's constants without a build-dependency of its own.
pub use crabitty_brand as brand;

/// The committed icon, so that a change of it rebuilds the programs.
const ICON: &[u8] = include_bytes!("../../../packaging/windows/app.ico");

/// One program of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    bin: String,
    file_name: String,
    description: String,
}

impl Program {
    /// The program Cargo builds as `bin` (its `[[bin]]` name), installed
    /// as `<bin>.exe`. `what` says what it is, after the product name
    /// ("session daemon" gives "<product> session daemon"); empty for the
    /// main program, which is described by the product name alone.
    pub fn new(bin: &str, what: &str) -> Self {
        Self {
            bin: bin.to_owned(),
            file_name: format!("{bin}.exe"),
            description: description(what),
        }
    }

    /// Installed under another file name than `<bin>.exe` (the console
    /// build of the launcher is installed as `<launcher>.com`).
    pub fn installed_as(mut self, file_name: &str) -> Self {
        self.file_name = file_name.to_owned();
        self
    }

    /// The `[[bin]]` name.
    pub fn bin(&self) -> &str {
        &self.bin
    }

    /// The file name it is installed under (`OriginalFilename`).
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// `FileDescription`.
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// `<product> <what>`, or the product name alone.
fn description(what: &str) -> String {
    let what = what.trim();
    if what.is_empty() {
        crabitty_brand::PRODUCT_NAME.to_owned()
    } else {
        format!("{} {what}", crabitty_brand::PRODUCT_NAME)
    }
}

/// `CompanyName` of every program, and the installer's manufacturer:
/// the author's name and handle from the brand crate.
pub fn company_name() -> String {
    format!(
        "{} ({})",
        crabitty_brand::CREDIT_NAME,
        crabitty_brand::CREDIT_HANDLE
    )
}

/// `LegalCopyright` of every program.
pub fn copyright() -> String {
    format!(
        "Copyright {}. Licensed under the Apache License, Version 2.0.",
        company_name()
    )
}

/// Writes the resources of `programs` and links each to its program. Call
/// from a build script; does nothing unless the target is Windows.
pub fn embed(programs: &[Program]) {
    println!("cargo:rerun-if-env-changed=PROFILE");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo")).join("winres");
    fs::create_dir_all(&out).expect("create the resource folder");
    let version = env::var("CARGO_PKG_VERSION").expect("set by cargo");

    let manifest = out.join("app.manifest");
    fs::write(&manifest, manifest_xml(&version)).expect("write the manifest");
    let icon = out.join("app.ico");
    fs::write(&icon, ICON).expect("write the icon");

    for program in programs {
        let rc = out.join(format!("winres-{}.rc", program.bin));
        let text = rc_source(
            program,
            &version,
            crabitty_brand::BUILD_ID,
            &manifest,
            &icon,
        );
        fs::write(&rc, text).expect("write the resource script");
        let result = embed_resource::compile_for(&rc, [program.bin.as_str()], embed_resource::NONE);
        if cfg!(windows) {
            if let Err(e) = result.manifest_required() {
                panic!("embedding the resources of {} failed: {e}", program.bin);
            }
        } else if let Err(e) = result.manifest_optional() {
            println!(
                "cargo:warning=resources of {} not embedded on this host: {e}",
                program.bin
            );
        }
    }
}

/// `major.minor.patch` (with any pre-release or build part ignored) to
/// four numbers, the last 0.
pub fn four_part(version: &str) -> [u16; 4] {
    let mut parts = [0u16; 4];
    for (slot, p) in parts.iter_mut().zip(version.split(['.', '-', '+']).take(3)) {
        *slot = p.parse().unwrap_or(0);
    }
    parts
}

/// `major.minor.patch`: the version a person reads.
fn three_part(version: &str) -> String {
    let [a, b, c, _] = four_part(version);
    format!("{a}.{b}.{c}")
}

/// The application manifest.
pub fn manifest_xml(version: &str) -> String {
    let v = four_part(version);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="{name}" version="{a}.{b}.{c}.{d}"/>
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
        a = v[0],
        b = v[1],
        c = v[2],
        d = v[3],
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A string in a resource script: quotes doubled, backslashes doubled,
/// control characters dropped (the script is one line per value).
fn rc_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\"\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The resource script of one program. Numbers only (no SDK header is
/// included): `RT_MANIFEST` is 24; `FILEOS` `VOS_NT_WINDOWS32` is
/// 0x40004; `FILETYPE` `VFT_APP` is 1; the string table is US English
/// (0x0409) in Unicode (1200, `04b0`). The script is UTF-8, which
/// `#pragma code_page(65001)` tells the compiler.
pub fn rc_source(
    program: &Program,
    version: &str,
    build_id: &str,
    manifest: &Path,
    icon: &Path,
) -> String {
    let [a, b, c, d] = four_part(version);
    let shown = three_part(version);
    let internal = program
        .file_name
        .rsplit_once('.')
        .map_or(program.file_name.as_str(), |(stem, _)| stem);
    let values = [
        ("Comments", format!("build {build_id}")),
        ("CompanyName", company_name()),
        ("FileDescription", program.description.clone()),
        ("FileVersion", shown.clone()),
        ("InternalName", internal.to_owned()),
        ("LegalCopyright", copyright()),
        ("OriginalFilename", program.file_name.clone()),
        ("ProductName", crabitty_brand::PRODUCT_NAME.to_owned()),
        ("ProductVersion", shown),
    ];
    let mut s = String::new();
    s.push_str("#pragma code_page(65001)\n");
    s.push_str(&format!(
        "1 24 {}\n",
        rc_string(&manifest.to_string_lossy())
    ));
    s.push_str(&format!("1 ICON {}\n", rc_string(&icon.to_string_lossy())));
    s.push_str("1 VERSIONINFO\n");
    s.push_str(&format!("FILEVERSION {a},{b},{c},{d}\n"));
    s.push_str(&format!("PRODUCTVERSION {a},{b},{c},{d}\n"));
    s.push_str(
        "FILEFLAGSMASK 0x3F\nFILEFLAGS 0x0\nFILEOS 0x40004\nFILETYPE 0x1\nFILESUBTYPE 0x0\n",
    );
    s.push_str("BEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n    BLOCK \"040904b0\"\n    BEGIN\n");
    for (key, value) in values {
        s.push_str(&format!("      VALUE \"{key}\", {}\n", rc_string(&value)));
    }
    s.push_str("    END\n  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x409, 1200\n  END\nEND\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    // If the version parsing broke, the resource would carry a wrong or
    // missing number and the installer's file checks would compare
    // nonsense: these show the three parts kept and the fourth 0.
    #[test]
    fn versions_have_four_parts() {
        assert_eq!(four_part("0.0.0"), [0, 0, 0, 0]);
        assert_eq!(four_part("1.2.3"), [1, 2, 3, 0]);
        assert_eq!(four_part("1.2.3-rc.1"), [1, 2, 3, 0]);
        assert_eq!(four_part("4.5"), [4, 5, 0, 0]);
        assert_eq!(four_part("x.70000.2"), [0, 0, 2, 0]);
        assert_eq!(three_part("0.0.0+build"), "0.0.0");
    }

    // If quoting broke, a path with a backslash or a name with a quote
    // would end the string early and the resource compiler would fail or
    // read another file: these show both doubled and control characters
    // dropped.
    #[test]
    fn strings_are_quoted_for_the_resource_compiler() {
        assert_eq!(rc_string(r"C:\a\b.ico"), r#""C:\\a\\b.ico""#);
        assert_eq!(rc_string("say \"hi\""), r#""say ""hi""""#);
        assert_eq!(rc_string("a\nb\tc"), r#""abc""#);
    }

    // If a program lost its own name, description or the product name,
    // Explorer and Task Manager would show the wrong thing (or nothing):
    // this shows each value in the script of one program.
    #[test]
    fn the_script_names_the_program_and_the_product() {
        let p = Program::new("tool", "plugin tool").installed_as("tool.com");
        let s = rc_source(
            &p,
            "0.0.0",
            "abc123",
            Path::new(r"C:\out\app.manifest"),
            Path::new(r"C:\out\app.ico"),
        );
        let product = crabitty_brand::PRODUCT_NAME;
        assert!(s.starts_with("#pragma code_page(65001)\n"), "{s}");
        assert!(s.contains("1 24 \"C:\\\\out\\\\app.manifest\"\n"), "{s}");
        assert!(s.contains("1 ICON \"C:\\\\out\\\\app.ico\"\n"), "{s}");
        assert!(s.contains("FILEVERSION 0,0,0,0\n"), "{s}");
        assert!(
            s.contains(&format!("VALUE \"ProductName\", \"{product}\"")),
            "{s}"
        );
        assert!(
            s.contains(&format!(
                "VALUE \"FileDescription\", \"{product} plugin tool\""
            )),
            "{s}"
        );
        assert!(
            s.contains("VALUE \"OriginalFilename\", \"tool.com\""),
            "{s}"
        );
        assert!(s.contains("VALUE \"InternalName\", \"tool\""), "{s}");
        assert!(s.contains("VALUE \"ProductVersion\", \"0.0.0\""), "{s}");
        assert!(s.contains("VALUE \"Comments\", \"build abc123\""), "{s}");
        assert!(
            s.contains(&format!("VALUE \"CompanyName\", \"{}\"", company_name())),
            "{s}"
        );
        assert!(s.contains("VALUE \"Translation\", 0x409, 1200"), "{s}");
        // Every block that opens is closed.
        assert_eq!(
            s.matches("BEGIN").count(),
            s.matches("END\n").count(),
            "{s}"
        );
    }

    // If the main program's description gained a stray word, Task Manager
    // would show it: the main program is the product name alone.
    #[test]
    fn the_main_program_is_described_by_the_product_name() {
        let p = Program::new(crabitty_brand::BINARY_NAME, "");
        assert_eq!(p.description(), crabitty_brand::PRODUCT_NAME);
        assert_eq!(
            p.file_name(),
            format!("{}.exe", crabitty_brand::BINARY_NAME)
        );
        assert_eq!(p.bin(), crabitty_brand::BINARY_NAME);
    }

    // If the manifest lost a setting, the programs would start blurry on a
    // scaled screen, in the wrong code page or asking for elevation: this
    // shows the settings and the four-part version in it.
    #[test]
    fn the_manifest_keeps_its_settings() {
        let m = manifest_xml("1.2.3");
        assert!(m.contains("version=\"1.2.3.0\""), "{m}");
        for needle in [
            "PerMonitorV2",
            "<activeCodePage xmlns=\"http://schemas.microsoft.com/SMI/2019/WindowsSettings\">UTF-8",
            "<longPathAware",
            "SegmentHeap",
            "level=\"asInvoker\"",
            "Microsoft.Windows.Common-Controls",
        ] {
            assert!(m.contains(needle), "{needle} missing from {m}");
        }
        assert!(
            m.contains(&format!("name=\"{}\"", crabitty_brand::APP_ID)),
            "{m}"
        );
    }

    // If the committed icon were replaced by something that is not an icon
    // file, every program would carry a broken icon: this reads its header
    // (reserved 0, type 1) and its directory of sizes, which must reach
    // from 16 to 256 pixels (256 is stored as 0).
    #[test]
    fn the_icon_is_an_icon_with_small_and_large_sizes() {
        assert!(ICON.len() > 6, "icon file too short");
        assert_eq!(&ICON[0..4], &[0, 0, 1, 0], "not an icon file");
        let count = u16::from_le_bytes([ICON[4], ICON[5]]) as usize;
        assert!(ICON.len() >= 6 + count * 16, "icon directory cut short");
        let sizes: Vec<u32> = (0..count)
            .map(|i| match ICON[6 + i * 16] {
                0 => 256,
                w => u32::from(w),
            })
            .collect();
        for want in [16, 24, 32, 48, 256] {
            assert!(sizes.contains(&want), "no {want} px image in {sizes:?}");
        }
    }
}
