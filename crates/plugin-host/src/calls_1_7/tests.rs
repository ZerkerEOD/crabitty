//! Tests of the API 1.7 host call (`ui2.set-status-icon`) on a context
//! over `NoPanes`, reading what reaches the host thread's end of its
//! channel: the call as a component makes it (the `Host` trait the linker
//! serves) and as a service makes it ([`dispatch`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

use crabitty_plugin_api::{Manifest, TrustLevel};
use crabitty_plugin_package::store::Layout;
use crabitty_plugin_rpc::api::WitError;

use super::*;
use crate::bindings::plugin::crabitty::plugin::ui2::Host as _;
use crate::bridge::HostMode;
use crate::caps::GrantSet;
use crate::env::{HostEnv, HostServices, PluginShared, RequestQueue};
use crate::pluginlog::PluginLog;
use crate::runtime::Limits;

const ME: &str = "dev.example.icons";

/// A folder of its own for each context.
fn base() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("plugin-calls-1-7-{}-{n}", std::process::id()))
}

/// A context of [`ME`] with `caps`, the status item `count` declared, in
/// `mode`, with the host thread's end of its channel.
fn ctx_with(caps: &[&str], mode: HostMode) -> (PluginCtx, Receiver<HostMsg>) {
    let list: Vec<String> = caps.iter().map(|c| format!("\"{c}\"")).collect();
    let text = format!(
        "manifest = 1\nid = \"{ME}\"\nname = \"I\"\nversion = \"1.0.0\"\n\
         api = \"1.0.0-draft.1\"\nkind = \"component\"\ncapabilities = [{}]\n\
         [entry]\ncomponent = \"x.wasm\"\n[[status]]\nid = \"count\"\ntitle = \"Count\"\n",
        list.join(",")
    );
    let m = Arc::new(Manifest::parse(text.as_bytes()).unwrap());
    let b = base();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut env = HostEnv::new(
        Arc::new(RequestQueue::default()),
        Arc::new(crabitty_core::plugins::NoPanes),
        HostServices::default(),
        tx,
        Layout {
            data: b.join("data"),
            state: b.join("state"),
            cache: b.join("cache"),
            config: b.join("config"),
            bundled: None,
        },
    );
    env.mode = mode;
    let grants = Arc::new(GrantSet::compute(&m, TrustLevel::Bundled, &m.capabilities));
    let c = PluginCtx::new(Arc::new(PluginShared::new(
        m,
        TrustLevel::Bundled,
        grants,
        Arc::new(PluginLog::default()),
        Limits::default(),
        1,
        Arc::new(env),
    )));
    (c, rx)
}

fn ctx() -> (PluginCtx, Receiver<HostMsg>) {
    ctx_with(&["ui.status"], HostMode::Gui)
}

/// The one icon message the call sent: item, window, look.
fn sent(rx: &Receiver<HostMsg>) -> (String, Option<u64>, Option<StatusLook>) {
    match rx.try_recv() {
        Ok(HostMsg::StatusIcon {
            plugin,
            generation,
            item,
            window,
            look,
        }) => {
            assert_eq!((plugin.as_str(), generation), (ME, 1));
            (item, window, look)
        }
        other => panic!("no icon message: {other:?}"),
    }
}

/// Broken, an icon would reach the host thread as another icon, the short
/// text would pass uncleaned or uncut, an empty short text would count as
/// text, or `none` would not take the icon away.
#[test]
fn the_choice_reaches_the_host_thread_cleaned() {
    let (mut c, rx) = ctx();
    c.set_status_icon(
        "count".into(),
        None,
        Some(ui2::StatusIcon::Robot),
        Some("15".into()),
    )
    .unwrap();
    assert_eq!(
        sent(&rx),
        (
            "count".to_owned(),
            None,
            Some(StatusLook {
                icon: CoreIcon::Robot,
                short: Some("15".into()),
            })
        )
    );
    // One line, without bidirectional controls, at most 12 characters.
    c.set_status_icon(
        "count".into(),
        Some(4),
        Some(ui2::StatusIcon::Alert),
        Some("a\nb\u{202e}cdefghijklmnopq".into()),
    )
    .unwrap();
    let (_, window, look) = sent(&rx);
    assert_eq!(window, Some(4));
    let short = look.unwrap().short.unwrap();
    assert_eq!(short.chars().count(), limits::STATUS_SHORT, "{short:?}");
    assert!(short.starts_with("a bcd"), "{short:?}");
    assert!(!short.contains('\n') && !short.contains('\u{202e}'));
    // Empty or blank: no text beside the icon.
    for blank in ["", "   ", "\u{200b}"] {
        c.set_status_icon(
            "count".into(),
            None,
            Some(ui2::StatusIcon::Check),
            Some(blank.into()),
        )
        .unwrap();
        assert_eq!(sent(&rx).2.unwrap().short, None, "{blank:?}");
    }
    // `none` takes the icon away, whatever the short text says.
    c.set_status_icon("count".into(), None, None, Some("x".into()))
        .unwrap();
    assert_eq!(sent(&rx).2, None);
}

/// Broken, an undeclared item, a plugin without `ui.status` or the
/// session daemon would get an icon choice through.
#[test]
fn the_rules_of_set_status_apply() {
    let (mut c, rx) = ctx();
    assert!(matches!(
        c.set_status_icon("nope".into(), None, Some(ui2::StatusIcon::Bell), None),
        Err(Error::Invalid(m)) if m.contains("not declared")
    ));
    let (mut c2, rx2) = ctx_with(&[], HostMode::Gui);
    assert!(matches!(
        c2.set_status_icon("count".into(), None, Some(ui2::StatusIcon::Bell), None),
        Err(Error::Denied(_))
    ));
    let (mut c3, rx3) = ctx_with(&["ui.status"], HostMode::Headless);
    assert!(matches!(
        c3.set_status_icon("count".into(), None, Some(ui2::StatusIcon::Bell), None),
        Err(Error::Unsupported(_))
    ));
    for r in [&rx, &rx2, &rx3] {
        assert!(r.try_recv().is_err(), "a refused call sent something");
    }
}

/// Broken, a case of the channel's list would map to another icon of the
/// WIT's or the core's list (they are matched by name).
#[test]
fn every_icon_keeps_its_name_from_the_channel_to_the_core() {
    for i in rs::StatusIcon::ALL {
        let w = wit_icon(i);
        let core = core_icon(w);
        assert_eq!(
            format!("{core:?}").to_lowercase(),
            i.as_str(),
            "{i:?} became {core:?}"
        );
    }
}

/// Broken, a service could not reach the call, a malformed argument or an
/// icon the host does not know would be run anyway (a guessed icon), or a
/// name of another step would be served here.
#[test]
fn service_dispatch_serves_the_call_and_refuses_unknown_icons() {
    let (mut c, rx) = ctx();
    let args: rs::SetStatusIconArgs = ("count".into(), Some(2), Some(rs::StatusIcon::Record), None);
    let Some(Response::Returned(b)) =
        dispatch(&mut c, rs::names::SET_STATUS_ICON, &args.to_bytes())
    else {
        panic!("not served")
    };
    assert_eq!(rs::SetStatusIconResult::from_bytes(&b), Ok(Ok(())));
    assert_eq!(
        sent(&rx),
        (
            "count".to_owned(),
            Some(2),
            Some(StatusLook {
                icon: CoreIcon::Record,
                short: None,
            })
        )
    );
    // The host's refusal travels as the WIT error.
    let args: rs::SetStatusIconArgs = ("nope".into(), None, Some(rs::StatusIcon::Check), None);
    let Some(Response::Returned(b)) =
        dispatch(&mut c, rs::names::SET_STATUS_ICON, &args.to_bytes())
    else {
        panic!("not served")
    };
    assert!(matches!(
        rs::SetStatusIconResult::from_bytes(&b),
        Ok(Err(WitError::Invalid(_)))
    ));
    // Icon index 11 is past the list: refused, nothing kept.
    let unknown = [5, b'c', b'o', b'u', b'n', b't', 0, 1, 11, 0];
    assert!(matches!(
        dispatch(&mut c, rs::names::SET_STATUS_ICON, &unknown),
        Some(Response::Failed(m)) if m.starts_with("ui2.set-status-icon")
    ));
    assert!(matches!(
        dispatch(&mut c, rs::names::SET_STATUS_ICON, &[0xff]),
        Some(Response::Failed(_))
    ));
    assert!(rx.try_recv().is_err(), "a refused call sent something");
    assert!(dispatch(&mut c, "ui.set-status", &[]).is_none());
    for n in rs::names::HOST {
        assert_eq!(*n, rs::names::SET_STATUS_ICON, "{n} not tested");
    }
}

/// Broken, a service's call would not reach the 1.7 dispatcher through
/// the service host calls (the chain of every step's dispatcher).
#[test]
fn the_service_chain_reaches_the_1_7_call() {
    let (c, rx) = ctx();
    let calls = crate::service_calls::ServiceHostCalls::new(c.shared.clone());
    use crate::service::HostCalls as _;
    let args: rs::SetStatusIconArgs = (
        "count".into(),
        None,
        Some(rs::StatusIcon::Shield),
        Some("not signed".into()),
    );
    let Some(Response::Returned(b)) = calls.call(ME, rs::names::SET_STATUS_ICON, &args.to_bytes())
    else {
        panic!("not served")
    };
    assert_eq!(rs::SetStatusIconResult::from_bytes(&b), Ok(Ok(())));
    assert_eq!(
        sent(&rx).2,
        Some(StatusLook {
            icon: CoreIcon::Shield,
            short: Some("not signed".into()),
        })
    );
}
