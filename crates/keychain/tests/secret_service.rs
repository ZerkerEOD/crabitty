//! The Secret Service client against a fake service on a private bus
//! (never the user's session bus or keyring).

#![cfg(all(target_os = "linux", feature = "fake-service"))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crabitty_keychain::fake::{Fake, FakeItem, PrivateBus};
use crabitty_keychain::secret_service::SecretService;
use crabitty_keychain::{Keychain, KeychainError, schema};

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kc-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

const A: &str = "io.example.App.plugin.dev.example.a";
const B: &str = "io.example.App.plugin.dev.example.b";

#[test]
fn values_round_trip_per_service() {
    let d = dir("rt");
    let bus = PrivateBus::start(&d).unwrap();
    let fake = Fake::start(&bus.address, Vec::new()).unwrap();
    let kc = SecretService::at(&bus.address);

    assert_eq!(kc.get(A, "token"), Ok(None));
    kc.set(A, "token", "s3cret").unwrap();
    kc.set(A, "other", "x").unwrap();
    kc.set(B, "token", "b-value").unwrap();
    assert_eq!(kc.get(A, "token"), Ok(Some("s3cret".into())));
    // Replacing keeps one item.
    kc.set(A, "token", "new").unwrap();
    assert_eq!(kc.get(A, "token"), Ok(Some("new".into())));
    assert_eq!(fake.items().len(), 3);
    // Each plugin sees only its own service.
    assert_eq!(kc.get(B, "token"), Ok(Some("b-value".into())));
    assert_eq!(kc.get(B, "other"), Ok(None));
    // The attributes the items carry.
    let item = fake
        .items()
        .into_iter()
        .find(|i| {
            i.attributes.get("account").map(String::as_str) == Some("token")
                && i.attributes.get("service").map(String::as_str) == Some(A)
        })
        .unwrap();
    assert_eq!(item.attributes.get("xdg:schema"), Some(&schema()));
    assert_eq!(item.value, b"new");
    // The session is plain, and its input was a string wrapped once (the
    // fake refuses anything else, as GNOME Keyring does).
    assert!(fake.calls().iter().any(|c| c == "OpenSession plain"));
    assert!(
        !fake
            .calls()
            .iter()
            .any(|c| c == "OpenSession input refused")
    );

    kc.delete(A, "other").unwrap();
    kc.delete(A, "never-set").unwrap();
    assert_eq!(kc.get(A, "other"), Ok(None));
    // Purge removes one service's entries only.
    kc.set(A, "third", "y").unwrap();
    assert_eq!(kc.purge(A), Ok(2));
    assert_eq!(kc.get(A, "token"), Ok(None));
    assert_eq!(kc.get(B, "token"), Ok(Some("b-value".into())));
    assert_eq!(fake.items().len(), 1);
    // Malformed services never reach the bus.
    assert!(matches!(
        kc.purge("io.example/x"),
        Err(KeychainError::Invalid(_))
    ));
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn locked_items_are_unlocked_through_the_prompt() {
    let d = dir("lock");
    let bus = PrivateBus::start(&d).unwrap();
    let mut attrs = HashMap::new();
    attrs.insert("xdg:schema".to_owned(), schema());
    attrs.insert("service".to_owned(), A.to_owned());
    attrs.insert("account".to_owned(), "token".to_owned());
    let fake = Fake::start(
        &bus.address,
        vec![FakeItem {
            path: String::new(),
            attributes: attrs,
            value: b"locked value".to_vec(),
            locked: true,
        }],
    )
    .unwrap();
    let kc = SecretService::at(&bus.address);
    // Dismissed: the value stays out of reach.
    fake.dismiss_prompts.store(true, Ordering::SeqCst);
    assert_eq!(kc.get(A, "token"), Err(KeychainError::Cancelled));
    // Accepted: unlocked and read.
    fake.dismiss_prompts.store(false, Ordering::SeqCst);
    assert_eq!(kc.get(A, "token"), Ok(Some("locked value".into())));
    assert!(fake.calls().iter().any(|c| c.starts_with("Prompt ")));
    drop(fake);
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn no_service_is_a_clear_refusal() {
    let d = dir("none");
    let bus = PrivateBus::start(&d).unwrap();
    let kc = SecretService::at(&bus.address);
    let e = kc.get(A, "token").unwrap_err();
    assert!(matches!(e, KeychainError::Unavailable(_)), "{e:?}");
    assert!(e.to_string().contains("no keychain is available"), "{e}");
    assert!(matches!(
        kc.set(A, "token", "v"),
        Err(KeychainError::Unavailable(_))
    ));
    // No bus at all.
    let kc = SecretService::at("unix:path=/nonexistent/bus");
    assert!(matches!(
        kc.get(A, "token"),
        Err(KeychainError::Unavailable(_))
    ));
    drop(bus);
    let _ = std::fs::remove_dir_all(&d);
}
