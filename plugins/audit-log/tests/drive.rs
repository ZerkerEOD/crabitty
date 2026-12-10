//! A search driven to a deadline without a plugin host: the loop ends when
//! every source answered, or at the deadline with what came.

mod common;

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crabitty_plugin_audit_log::drive::{self, Driver};
use crabitty_plugin_audit_log::proto::{self, HelloInfo, Reply, Request};
use crabitty_plugin_audit_log::query::{Filter, Hits, Row, RowKind};
use crabitty_plugin_audit_log::remote::{QueryApi, Reach};
use crabitty_plugin_audit_log::scope::Scope;
use crabitty_plugin_audit_log::service::Host;
use crabitty_plugin_rpc::api::WitError;
use crabitty_plugin_rpc::remote::{ChannelEvent, ChannelOpened, ClientRole, names};
use crabitty_plugin_rpc::value::{Bytes, Value};

/// A caller's own host adapter: quiet contacts open at once; a host that
/// answers says hello and gives one row to every search.
struct Fake {
    answers: bool,
    events: VecDeque<ChannelEvent>,
    polls: usize,
}

impl Host for Fake {
    fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        Ok(match name {
            "channels4.open-host-quiet" => {
                self.events.push_back(ChannelEvent::Opened(ChannelOpened {
                    chan: 5,
                    client: 0,
                    role: ClientRole::ReadWrite,
                    name: "audit".into(),
                }));
                Ok::<u64, WitError>(5).to_bytes()
            }
            n if n == names::CHANNELS_SEND => {
                let (c, Bytes(b)) = <(u64, Bytes)>::from_bytes(args).unwrap();
                if self.answers {
                    let (rid, req) = proto::decode_request(&b).unwrap();
                    let reply = match req {
                        Request::Hello(_) => Reply::Hello(HelloInfo {
                            proto: 1,
                            plugin_version: "0.3.0".into(),
                            public_key: Some(crabitty_plugin_audit_log::chain::hex(&[1; 32])),
                            ..HelloInfo::default()
                        }),
                        Request::Search { .. } => Reply::Hits(Hits {
                            rows: vec![row()],
                            next: None,
                            done: true,
                            note: None,
                        }),
                        other => panic!("not asked here: {other:?}"),
                    };
                    self.events
                        .push_back(ChannelEvent::Data(c, proto::encode_reply(rid, &reply)));
                }
                Ok::<(), WitError>(()).to_bytes()
            }
            _ => Ok::<(), WitError>(()).to_bytes(),
        })
    }
}

impl Driver for Fake {
    fn poll(&mut self, wait: Duration) -> Vec<ChannelEvent> {
        self.polls += 1;
        if self.events.is_empty() {
            std::thread::sleep(wait);
        }
        self.events.drain(..).collect()
    }
}

fn row() -> Row {
    Row {
        id: "local|log2|0|1".into(),
        kind: RowKind::Command,
        at: 10,
        ended: Some(11),
        exit: Some(0),
        run: String::new(),
        pane: 1,
        cmd: 1,
        state: None,
        command: Some("uptime".into()),
        cwd: None,
        host: None,
        user: None,
        session_name: None,
        window_title: None,
        tab_title: None,
        elevated: None,
        elevated_by: None,
        out: None,
        text: None,
        excerpt: None,
        parent: None,
        via: None,
    }
}

fn scope() -> Scope {
    Scope {
        remote: vec!["h1".into()],
        ..Scope::default()
    }
}

#[test]
fn a_search_is_driven_until_every_source_answered() {
    // Broken, the loop returns before the host's rows came, or never ends.
    let dir = common::temp_dir("drive-done");
    let mut api = QueryApi::new(&dir);
    api.set_rest_ms(0);
    let mut d = Fake {
        answers: true,
        events: VecDeque::new(),
        polls: 0,
    };
    let page = drive::search_until(
        &mut api,
        &mut d,
        &scope(),
        &Filter::default(),
        Instant::now() + Duration::from_secs(30),
    );
    assert!(!page.pending, "{page:?}");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].0, "host:h1");
    assert_eq!(page.reach, vec![("h1".to_owned(), Reach::Ready(1))]);
    assert_eq!(page.summary.as_deref(), Some("1 computer searched."));
}

#[test]
fn a_host_that_never_answers_ends_at_the_deadline() {
    // Broken, a silent host holds the caller past its deadline, or the
    // page does not say it is still waiting.
    let dir = common::temp_dir("drive-deadline");
    let mut api = QueryApi::new(&dir);
    api.set_rest_ms(0);
    let mut d = Fake {
        answers: false,
        events: VecDeque::new(),
        polls: 0,
    };
    let start = Instant::now();
    let page = drive::search_until(
        &mut api,
        &mut d,
        &scope(),
        &Filter::default(),
        start + Duration::from_millis(300),
    );
    let took = start.elapsed();
    assert!(page.pending);
    assert_eq!(page.reach, vec![("h1".to_owned(), Reach::Connecting)]);
    assert!(took >= Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(d.polls >= 1);
}
