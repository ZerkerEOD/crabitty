//! The Phase 6 pages on a private X server against a `TestDaemon`
//! (`docs/specs/supporter-services.md` 7.8, 15, 27.3 GUI6): the "pair a
//! device" dialog asks the daemon for an invitation and draws its QR
//! symbol; a screenshot of the drawing (GTK's own renderer, the pixels the
//! window shows) is sampled module by module and read back with the QR
//! crate's own format-information and data reader, which must give the
//! invitation's URI. The devices, services and sync pages load their
//! state from the same daemon.
//!
//! The test re-runs itself under `scripts/xvfb-private.sh` (a private X
//! server and authority file, a nonexistent session bus, private `HOME`
//! and XDG directories); the daemon runs in the parent and is reached
//! through `<ENV_PREFIX>_SESSIOND_SOCKET`. Never the user's display, bus,
//! runtime directory or daemon; skipped with a message without Xvfb.

#![cfg(target_os = "linux")]

use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk4 as gtk;

use crabitty_config::Config;
use crabitty_gui::Connector;
use crabitty_gui::manage::{Context, Executor};
use crabitty_gui::models::pairing_ui::{self, Item, PageKind, PageView};
use crabitty_gui::pages::{PageWindow, find};
use crabitty_sessiond::testing::{TestDaemon, TestOptions};

const XVFB_PRIVATE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/xvfb-private.sh");
const CHILD: &str = "GUI6_PAGES_CHILD";
const LIMIT: Duration = Duration::from_secs(90);

fn have(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| Path::new(&d).join(tool).is_file()))
}

#[test]
fn pages_on_a_private_x_server() {
    if std::env::var_os(CHILD).is_some() {
        child();
        return;
    }
    if !have("Xvfb") || !have("xauth") {
        eprintln!("SKIPPED: Xvfb or xauth not installed; the pages display test needs them");
        return;
    }
    let td = TestDaemon::start_with(TestOptions {
        scripted: true,
        services: true,
        tls_listen: Some("127.0.0.1:0".parse().expect("address")),
        ..TestOptions::default()
    })
    .expect("test daemon");
    let dir = std::env::temp_dir().join(format!("gui6-pages-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .expect("scratch dir");
    let mut cmd = Command::new(XVFB_PRIVATE);
    cmd.args(["-s", "-screen 0 1280x800x24"])
        .arg(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "pages_on_a_private_x_server",
            "--nocapture",
            "--test-threads=1",
        ]);
    for k in [
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        "XAUTHORITY",
        "SSH_AUTH_SOCK",
        "GDK_BACKEND",
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
    ] {
        cmd.env_remove(k);
    }
    cmd.env(CHILD, "1")
        .env("GDK_BACKEND", "x11")
        .env("GTK_A11Y", "test")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/session-bus",
        )
        .env(crabitty_session_transport::Endpoint::env_var(), &td.socket);
    for (k, sub) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
    ] {
        let d = dir.join(sub);
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&d);
        cmd.env(k, d);
    }
    for (k, v) in crabitty_shell_gtk::smoke_gtk_env(false) {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("the display wrapper runs");
    let _ = std::fs::remove_dir_all(&dir);
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "the pages child failed:\n{log}");
    assert!(
        log.contains("GUI6 PAGES OK"),
        "the child did not finish:\n{log}"
    );
    for l in log.lines().filter(|l| l.starts_with("invite:")) {
        println!("{l}");
    }
}

// ---------------------------------------------------------------- child

fn connector() -> Arc<Connector> {
    assert!(
        std::env::var_os(crabitty_session_transport::Endpoint::env_var()).is_some(),
        "the daemon's socket"
    );
    let dirs = crabitty_config::dirs::AppDirs::from_env().expect("private dirs");
    let endpoint =
        crabitty_session_transport::Endpoint::from_env_or(&dirs).expect("endpoint from the env");
    Arc::new(Connector::new(&Config::default()).with_endpoint(endpoint))
}

fn window_for(kind: PageKind, c: &Arc<Connector>) -> (PageWindow, Box<dyn pairing_ui::Page>) {
    let c2 = c.clone();
    let exec = Executor::start(
        Box::new(move || c2.admin_connection(None)),
        Context::this_device(),
        None,
    );
    let page = pairing_ui::page(kind, "test host");
    // The second model is the caller's, to look up button ids by label.
    (
        PageWindow::new(page, exec),
        pairing_ui::page(kind, "test host"),
    )
}

fn spin_until(what: &str, w: &PageWindow, f: impl Fn(&PageView) -> bool) -> PageView {
    let ctx = gtk::glib::MainContext::default();
    let end = Instant::now() + LIMIT;
    loop {
        while ctx.iteration(false) {}
        w.pump();
        let v = w.view();
        if f(&v) {
            return v;
        }
        assert!(Instant::now() < end, "{what}: {v:#?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn button_id(v: &PageView, label: &str) -> pairing_ui::ItemId {
    v.items
        .iter()
        .find_map(|i| match i {
            Item::Buttons(bs) => bs.iter().find(|b| b.label == label).map(|b| b.id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no button {label:?} in {v:#?}"))
}

fn texts(v: &PageView) -> Vec<String> {
    v.items
        .iter()
        .filter_map(|i| match i {
            Item::Text(t) | Item::Error(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// The QR drawing's pixels as GTK renders it: `(width, height, luma)`.
fn screenshot(area: &gtk::Widget) -> (usize, usize, Vec<u8>) {
    let (w, h) = (area.width(), area.height());
    assert!(w > 0 && h > 0, "the QR area is allocated");
    let paintable = gtk::WidgetPaintable::new(Some(area));
    let snap = gtk::Snapshot::new();
    paintable.snapshot(&snap, f64::from(w), f64::from(h));
    let node = snap.to_node().expect("the QR area drew something");
    let renderer = area
        .native()
        .and_then(|n| n.renderer())
        .expect("a realized window renderer");
    let tex = renderer.render_texture(&node, None);
    let (tw, th) = (tex.width() as usize, tex.height() as usize);
    let stride = tw * 4;
    let mut px = vec![0u8; stride * th];
    tex.download(&mut px, stride);
    // Premultiplied BGRA or RGBA: for black and white any channel order
    // gives the same mean.
    let luma = px
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| ((u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2])) / 3) as u8)
        .collect();
    (tw, th, luma)
}

/// Finds the symbol in the screenshot (the dark bounding box), checks the
/// quiet zone, samples each module's centre, and reads it back with the QR
/// crate's own reader.
fn decode(w: usize, h: usize, luma: &[u8]) -> (crabitty_qr::read::Format, Vec<u8>) {
    let dark = |x: usize, y: usize| luma[y * w + x] < 128;
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if dark(x, y) {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    assert!(x0 < x1 && y0 < y1, "no dark pixel in the screenshot");
    let side_px = x1 + 1 - x0;
    assert_eq!(side_px, y1 + 1 - y0, "the symbol is square");
    let (size, m) = (1..=25usize)
        .map(|v| 17 + 4 * v)
        .find(|s| side_px % s == 0)
        .map(|s| (s, side_px / s))
        .expect("a whole number of pixels per module");
    assert!(x0 >= 4 * m && y0 >= 4 * m, "a quiet zone of four modules");
    assert!(
        w - 1 - x1 >= 4 * m && h - 1 - y1 >= 4 * m,
        "a quiet zone of four modules"
    );
    let mut q = crabitty_qr::QrMatrix::new(size);
    for my in 0..size {
        for mx in 0..size {
            q.set(mx, my, dark(x0 + mx * m + m / 2, y0 + my * m + m / 2));
        }
    }
    let f = crabitty_qr::read::format(&q).expect("format information decodes");
    let data = crabitty_qr::read::data(&q).expect("the symbol reads back");
    (f, data)
}

fn child() {
    gtk::init().expect("GTK on the private display");
    let c = connector();

    // Pair a device: the invitation, its QR symbol on screen.
    let (w, model) = window_for(PageKind::PairDevice, &c);
    let show = button_id(&model.view(0), "Show invitation");
    w.activate(show);
    let v = spin_until("the invitation's QR", &w, |v| {
        v.items.iter().any(|i| matches!(i, Item::Qr(_)))
            || v.items.iter().any(|i| matches!(i, Item::Error(_)))
    });
    let uri = v
        .items
        .iter()
        .find_map(|i| match i {
            Item::Reveal { label, value, .. } if label == "Pairing link" => {
                Some(value.expose().to_owned())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no invitation: {v:#?}"));
    assert!(uri.starts_with(crabitty_brand::PAIR_URI_SCHEME));
    let ctx = gtk::glib::MainContext::default();
    let end = Instant::now() + LIMIT;
    let area = loop {
        while ctx.iteration(false) {}
        if let Some(a) = find(w.window().upcast_ref(), "qr")
            && a.is_drawable()
            && a.width() > 0
        {
            break a;
        }
        assert!(Instant::now() < end, "the QR area is never drawn");
        std::thread::sleep(Duration::from_millis(20));
    };
    let (sw, sh, luma) = screenshot(&area);
    let (format, data) = decode(sw, sh, &luma);
    assert_eq!(format.level, 0b00, "error-correction level M");
    assert_eq!(
        String::from_utf8(data).expect("UTF-8"),
        uri,
        "the URI reads back"
    );
    assert!(
        texts(&v).iter().any(|t| t.starts_with("Expires in")),
        "a countdown"
    );
    w.window().close();
    println!("invite: {}x{} px, mask {}", sw, sh, format.mask);

    // The devices page: the registry (empty) and the host key.
    let (w, _) = window_for(PageKind::Devices, &c);
    let v = spin_until("the device list", &w, |v| {
        !texts(v).iter().any(|t| t.starts_with("Reading"))
    });
    assert!(
        texts(&v).contains(&"No device is paired with this host.".to_owned()),
        "{v:#?}"
    );
    assert!(
        v.items
            .iter()
            .any(|i| matches!(i, Item::Mono(f) if f.starts_with("SHA256:"))),
        "the host's fingerprint: {v:#?}"
    );
    w.window().close();

    // The services page: three status lines, no credential shown.
    let (w, _) = window_for(PageKind::Services, &c);
    let v = spin_until("the services' states", &w, |v| {
        !texts(v).iter().any(|t| t.starts_with("Reading"))
    });
    assert_eq!(
        v.items
            .iter()
            .filter(|i| matches!(i, Item::Field { secret: true, .. }))
            .count(),
        3
    );
    w.window().close();

    // The sync page: the daemon's sync state.
    let (w, _) = window_for(PageKind::Sync, &c);
    let v = spin_until("the sync state", &w, |v| {
        !texts(v).iter().any(|t| t.starts_with("Reading"))
    });
    assert!(v.items.len() > 1, "{v:#?}");
    w.window().close();

    while ctx.iteration(false) {}
    println!("GUI6 PAGES OK");
}
