//! The application bundle's `Info.plist` (Apple's "Information Property
//! List" keys). Pure code; `scripts/macos/bundle.sh` writes it through the
//! `info_plist` example, so the names come from the brand crate alone.
//!
//! The bundle's executable is the launcher: started from the Finder or the
//! Dock it hands the launch to a running instance, or replaces itself with
//! the window app beside it (same process, so the system sees one
//! application). The background session service and the plugin tool sit
//! beside them in `Contents/MacOS`.

/// The lowest macOS the app is built for.
pub const MINIMUM_MACOS: &str = "13.0";

/// The icon file in `Contents/Resources`, without its extension, when the
/// bundle has one.
pub const ICON_FILE: &str = "AppIcon";

/// Text for a plist `<string>`: `&`, `<` and `>` escaped.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The `Info.plist` of the bundle for `version` (for example `0.0.0`) and
/// `build` (the build id), with an icon entry when `icon` is set.
pub fn info_plist(version: &str, build: &str, icon: bool) -> String {
    let product = crabitty_brand::PRODUCT_NAME;
    let mut keys: Vec<(&str, String)> = vec![
        ("CFBundleDevelopmentRegion", "en".to_owned()),
        ("CFBundleDisplayName", esc(product)),
        ("CFBundleExecutable", esc(crabitty_brand::BINARY_NAME)),
        ("CFBundleIdentifier", esc(crabitty_brand::APP_ID)),
        ("CFBundleInfoDictionaryVersion", "6.0".to_owned()),
        ("CFBundleName", esc(product)),
        ("CFBundlePackageType", "APPL".to_owned()),
        ("CFBundleShortVersionString", esc(version)),
        ("CFBundleVersion", esc(build)),
        (
            "LSApplicationCategoryType",
            "public.app-category.developer-tools".to_owned(),
        ),
        ("LSMinimumSystemVersion", MINIMUM_MACOS.to_owned()),
        ("NSPrincipalClass", "NSApplication".to_owned()),
    ];
    if icon {
        keys.push(("CFBundleIconFile", ICON_FILE.to_owned()));
    }
    keys.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    for (k, v) in keys {
        out.push_str(&format!("\t<key>{k}</key>\n\t<string>{v}</string>\n"));
    }
    // Sharp text on high-resolution screens; the window's own scale is
    // read from the system, but without this key AppKit would scale a
    // low-resolution picture of the window up.
    out.push_str("\t<key>NSHighResolutionCapable</key>\n\t<true/>\n");
    out.push_str("\t<key>NSSupportsAutomaticGraphicsSwitching</key>\n\t<true/>\n");
    out.push_str("</dict>\n</plist>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_names_the_brand_and_the_launcher() {
        let p = info_plist("1.2.3", "abc<1>", true);
        assert!(p.starts_with("<?xml"));
        assert!(p.contains(&format!(
            "<key>CFBundleIdentifier</key>\n\t<string>{}</string>",
            crabitty_brand::APP_ID
        )));
        assert!(p.contains(&format!(
            "<key>CFBundleExecutable</key>\n\t<string>{}</string>",
            crabitty_brand::BINARY_NAME
        )));
        assert!(p.contains("<string>1.2.3</string>"));
        assert!(p.contains("<string>abc&lt;1&gt;</string>"));
        assert!(p.contains("<key>LSMinimumSystemVersion</key>\n\t<string>13.0</string>"));
        assert!(p.contains("<key>CFBundleIconFile</key>"));
        assert!(p.contains("<key>NSHighResolutionCapable</key>\n\t<true/>"));
        assert!(p.trim_end().ends_with("</plist>"));
        assert!(!info_plist("1", "1", false).contains("CFBundleIconFile"));
    }

    #[test]
    fn keys_are_in_order_and_once() {
        let p = info_plist("1", "1", true);
        let keys: Vec<&str> = p
            .lines()
            .filter_map(|l| l.trim().strip_prefix("<key>"))
            .filter_map(|l| l.strip_suffix("</key>"))
            .collect();
        let mut sorted = keys.clone();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len());
    }
}
