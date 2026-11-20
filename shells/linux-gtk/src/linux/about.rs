//! The About window (daily-driver spec 17; ADR 0001 decision 8).
//!
//! A plain `GtkWindow` (not `GtkAboutDialog`, whose logo is an icon-theme
//! lookup), built when About is opened and never before: product name and
//! version, the credit line, the licence and links to the licence and the
//! repository (opened only on click, through `UriLauncher`; `https` only,
//! the link policy's "open at once" case). Crimson on black regardless of
//! the terminal theme.
//!
//! The avatar animation (`assets/about/avatar.gif`, spec 17) is shown
//! only when the build found the asset (`build.rs` sets `about_avatar`
//! and the bytes are embedded with `include_bytes!`, so its pages are not
//! touched until About opens); it is decoded with GdkPixbuf's animation
//! loader, the platform decoder, and shown as a 128 px circle. The asset
//! is not in the repository until the owner approves its licence; builds
//! without it show no picture.

use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{gio, glib};

use super::window::Shell;

/// The palette of spec 17.
const CSS: &str = "
window.about-window { background: #000000; color: #ededed; }
window.about-window .about-title { color: #b3001b; font-size: 20pt; font-weight: bold; }
window.about-window .about-avatar { border-radius: 9999px; }
window.about-window button.link, window.about-window button.link label { color: #ededed; }
";

/// Logical size of the avatar (spec 17).
const AVATAR_PX: i32 = 128;

#[cfg(about_avatar)]
static AVATAR: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/about/avatar.gif"
));

/// The repository's address (workspace manifest).
fn repository() -> &'static str {
    env!("CARGO_PKG_REPOSITORY")
}

/// Whether About may open `uri` without asking: `https` only.
pub(crate) fn link_allowed(uri: &str) -> bool {
    uri.starts_with("https://") && !uri.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The text lines of the window, in order (for the test and the window).
pub(crate) fn lines() -> Vec<String> {
    vec![
        crabitty_brand::PRODUCT_NAME.to_owned(),
        format!("Version {}", env!("CARGO_PKG_VERSION")),
        crabitty_brand::CREDIT_LINE.to_owned(),
        "Licensed under the Apache License 2.0".to_owned(),
    ]
}

fn link(label: &str, uri: String, parent: &gtk4::Window) -> gtk4::Button {
    let b = gtk4::Button::with_label(label);
    b.add_css_class("link");
    b.add_css_class("flat");
    b.set_tooltip_text(Some(&uri));
    let parent = parent.downgrade();
    b.connect_clicked(move |_| {
        if !link_allowed(&uri) {
            return;
        }
        let parent = parent.upgrade();
        gtk4::UriLauncher::new(&uri).launch(parent.as_ref(), None::<&gio::Cancellable>, |res| {
            if let Err(e) = res {
                eprintln!("{}: cannot open the link: {e}", crabitty_brand::BINARY_NAME);
            }
        });
    });
    b
}

/// Builds the window (not shown).
pub(crate) fn build(from: &Rc<Shell>) -> gtk4::Window {
    // The style sheet once per process, when About first opens.
    thread_local! {
        static STYLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if !STYLED.with(|s| s.replace(true)) {
        let provider = gtk4::CssProvider::new();
        provider.load_from_string(CSS);
        gtk4::style_context_add_provider_for_display(
            &WidgetExt::display(&from.window),
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    let window = gtk4::Window::builder()
        .title(format!("About {}", crabitty_brand::PRODUCT_NAME))
        .transient_for(&from.window)
        .resizable(false)
        .modal(false)
        .build();
    window.add_css_class("about-window");
    let column = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    column.set_margin_top(24);
    column.set_margin_bottom(24);
    column.set_margin_start(32);
    column.set_margin_end(32);
    if let Some(picture) = avatar() {
        column.append(&picture);
    }
    let lines = lines();
    for (i, text) in lines.iter().enumerate() {
        let l = gtk4::Label::new(Some(text));
        l.set_selectable(false);
        if i == 0 {
            l.add_css_class("about-title");
        }
        column.append(&l);
    }
    let links = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    links.set_halign(gtk4::Align::Center);
    links.append(&link(
        "Licence",
        format!("{}/blob/main/LICENSE", repository()),
        &window,
    ));
    links.append(&link(
        "Theme credits",
        format!("{}/blob/main/THIRD-PARTY-THEMES.md", repository()),
        &window,
    ));
    links.append(&link("Source code", repository().to_owned(), &window));
    column.append(&links);
    window.set_child(Some(&column));
    let w = window.downgrade();
    let esc = gtk4::EventControllerKey::new();
    esc.connect_key_pressed(move |_, key, _, _| {
        if key == gtk4::gdk::Key::Escape
            && let Some(w) = w.upgrade()
        {
            w.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(esc);
    window
}

/// The avatar, when the build embedded it.
#[cfg(about_avatar)]
fn avatar() -> Option<gtk4::Widget> {
    use gtk4::gdk_pixbuf;
    let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from_static(AVATAR));
    let anim = gdk_pixbuf::PixbufAnimation::from_stream(&stream, None::<&gio::Cancellable>).ok()?;
    let picture = gtk4::Picture::new();
    picture.set_can_shrink(true);
    picture.set_content_fit(gtk4::ContentFit::Cover);
    // A picture asks for its image's own size (512 px). It is laid over
    // an empty box of the wanted size, which alone is measured.
    let size = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    size.set_size_request(AVATAR_PX, AVATAR_PX);
    let frame = gtk4::Overlay::new();
    frame.set_child(Some(&size));
    frame.add_overlay(&picture);
    frame.set_overflow(gtk4::Overflow::Hidden);
    frame.add_css_class("about-avatar");
    frame.set_halign(gtk4::Align::Center);
    let iter = anim.iter(None);
    let p = picture.downgrade();
    fn step(p: glib::WeakRef<gtk4::Picture>, iter: gdk_pixbuf::PixbufAnimationIter) {
        let Some(picture) = p.upgrade() else { return };
        picture.set_paintable(Some(&gtk4::gdk::Texture::for_pixbuf(&iter.pixbuf())));
        let delay = iter.delay_time();
        if let Some(ms) = delay.filter(|d| !d.is_zero()) {
            glib::timeout_add_local_once(ms, move || {
                iter.advance(std::time::SystemTime::now());
                step(p, iter);
            });
        }
    }
    step(p, iter);
    Some(frame.upcast())
}

#[cfg(not(about_avatar))]
fn avatar() -> Option<gtk4::Widget> {
    let _ = AVATAR_PX;
    None
}

/// Whether this build carries the avatar animation.
pub(crate) fn has_avatar() -> bool {
    cfg!(about_avatar)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content() {
        let l = lines();
        assert_eq!(l[0], crabitty_brand::PRODUCT_NAME);
        assert_eq!(l[1], format!("Version {}", env!("CARGO_PKG_VERSION")));
        assert_eq!(l[2], crabitty_brand::CREDIT_LINE);
        assert!(l[3].contains("Apache"));
    }

    #[test]
    fn only_https_links_open() {
        assert!(link_allowed(&format!("{}/blob/main/LICENSE", repository())));
        assert!(link_allowed(&format!(
            "{}/blob/main/THIRD-PARTY-THEMES.md",
            repository()
        )));
        assert!(!link_allowed("http://example.com"));
        assert!(!link_allowed("file:///etc/passwd"));
        assert!(!link_allowed("https://a b"));
    }
}
