//! The sync page (`docs/specs/supporter-services.md` 11, 15; WP-GUI6):
//! enable, status, "sync now", rotate the key, and the recovery code shown
//! once. A toolkit-independent [`Page`] (vocabulary in `pairing_ui`).
//!
//! The recovery code opens every synced file (it is `K_sync` in another
//! form, 11.3): the page asks before fetching it, shows it until the user
//! closes it, then forgets it and does not offer it again in this window.
//!
//! "Invite a device" asks the local daemon for a re-join link (11.3,
//! `SyncInvite`: the daemon seals the key and puts it in the sync
//! service's mailbox) and shows it as a QR symbol and as text once; it is
//! forgotten when the user closes it or the window. Each press makes a
//! new link (valid 10 minutes).

use super::pairing_ui::{
    Answer, Button, Confirm, Item, ItemId, Page, PageView, QrModules, Request, RequestKind,
    SecretString, SyncStatus, Tone, ago, clean, failure_text,
};

const TOGGLE: ItemId = ItemId(1);
const NOW: ItemId = ItemId(2);
const ROTATE: ItemId = ItemId(3);
const RECOVERY: ItemId = ItemId(4);
const COPY: ItemId = ItemId(5);
const HIDE: ItemId = ItemId(6);
const INVITE: ItemId = ItemId(7);
const INVITE_COPY: ItemId = ItemId(8);
const INVITE_HIDE: ItemId = ItemId(9);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Rotate,
    Recovery,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Code {
    #[default]
    Never,
    Fetching,
    Showing(SecretString),
    Shown,
}

/// A re-join link while the page shows it.
#[derive(Debug, Default, PartialEq, Eq)]
enum Invite {
    #[default]
    None,
    Fetching,
    Showing(SecretString, Option<QrModules>),
}

/// The sync page of this desktop's local daemon.
#[derive(Debug, Default)]
pub struct SyncPage {
    status: Option<SyncStatus>,
    busy: bool,
    ask: Option<Ask>,
    code: Code,
    invite: Invite,
    error: Option<String>,
    note: Option<String>,
}

impl SyncPage {
    /// The page.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn status_line(s: &SyncStatus, now_ms: u64) -> String {
        let mut parts = Vec::new();
        if let Some(e) = s.epoch {
            parts.push(format!("key version {e}"));
        } else {
            parts.push("no sync key yet".to_owned());
        }
        parts.push(format!(
            "{} file{}",
            s.blobs,
            if s.blobs == 1 { "" } else { "s" }
        ));
        parts.push(match s.last_sync_ms {
            Some(t) => format!("last synced {}", ago(now_ms, t)),
            None => "never synced".to_owned(),
        });
        if s.conflicts > 0 {
            parts.push(format!(
                "{} conflict cop{} written",
                s.conflicts,
                if s.conflicts == 1 { "y" } else { "ies" }
            ));
        }
        parts.join(" \u{b7} ")
    }
}

impl Page for SyncPage {
    fn start(&mut self, _now_ms: u64) -> Vec<Request> {
        self.busy = true;
        vec![Request::SyncStatus]
    }

    fn view(&self, now_ms: u64) -> PageView {
        let mut items = vec![Item::Heading("Settings sync".to_owned())];
        if let Some(e) = &self.error {
            items.push(Item::Error(e.clone()));
        }
        if let Some(n) = &self.note {
            items.push(Item::Text(n.clone()));
        }
        let Some(s) = &self.status else {
            items.push(Item::Text("Reading\u{2026}".to_owned()));
            return PageView {
                title: "Settings sync".to_owned(),
                items,
                confirm: None,
            };
        };
        items.push(Item::Text(if s.enabled {
            "Sync is on: settings and themes are encrypted on this computer before they are \
             uploaded."
                .to_owned()
        } else {
            "Sync is off.".to_owned()
        }));
        items.push(Item::Text(Self::status_line(s, now_ms)));
        if let Some(e) = s.error.as_deref().map(|e| clean(e, 1024)) {
            items.push(Item::Error(format!("Last error: {e}")));
        }
        items.push(Item::Buttons(vec![
            Button::new(
                TOGGLE,
                if s.enabled { "Turn off" } else { "Turn on" },
                Tone::Normal,
            )
            .enabled(!self.busy),
            Button::new(NOW, "Sync now", Tone::Suggested).enabled(!self.busy && s.enabled),
            Button::new(ROTATE, "Rotate key\u{2026}", Tone::Destructive)
                .enabled(!self.busy && s.epoch.is_some()),
        ]));
        items.push(Item::Heading("Invite a device".to_owned()));
        match &self.invite {
            Invite::None => {
                items.push(Item::Text(
                    "Another computer that already uses this sync service joins with a link \
                     made here. The link opens your synced settings for 10 minutes and is \
                     shown once."
                        .to_owned(),
                ));
                items.push(Item::Buttons(vec![
                    Button::new(INVITE, "Invite a device\u{2026}", Tone::Normal)
                        .enabled(!self.busy && s.enabled && s.epoch.is_some()),
                ]));
            }
            Invite::Fetching => items.push(Item::Text("Making a link\u{2026}".to_owned())),
            Invite::Showing(uri, qr) => {
                items.push(Item::Text(
                    "Scan the code or paste the link on the other device (its sync page, or \
                     `sync join` on its command line). It works once, for 10 minutes, and is \
                     not shown again."
                        .to_owned(),
                ));
                if let Some(q) = qr {
                    items.push(Item::Qr(q.clone()));
                }
                items.push(Item::Reveal {
                    id: INVITE_COPY,
                    label: "Join link".to_owned(),
                    value: uri.clone(),
                });
                items.push(Item::Buttons(vec![Button::new(
                    INVITE_HIDE,
                    "Done",
                    Tone::Suggested,
                )]));
            }
        }
        items.push(Item::Heading("Recovery code".to_owned()));
        match &self.code {
            Code::Never => {
                items.push(Item::Text(
                    "The recovery code restores sync when no other device is left. It is \
                     shown once."
                        .to_owned(),
                ));
                items.push(Item::Buttons(vec![
                    Button::new(RECOVERY, "Show recovery code\u{2026}", Tone::Normal)
                        .enabled(!self.busy && s.epoch.is_some()),
                ]));
            }
            Code::Fetching => items.push(Item::Text("Fetching\u{2026}".to_owned())),
            Code::Showing(c) => {
                items.push(Item::Text(
                    "Write it down and keep it somewhere safe: it opens every synced file. \
                     It is not shown again in this window."
                        .to_owned(),
                ));
                items.push(Item::Reveal {
                    id: COPY,
                    label: "Recovery code".to_owned(),
                    value: c.clone(),
                });
                items.push(Item::Buttons(vec![Button::new(
                    HIDE,
                    "I have kept it",
                    Tone::Suggested,
                )]));
            }
            Code::Shown => items.push(Item::Text(
                "The recovery code was shown in this window.".to_owned(),
            )),
        }
        let confirm = self.ask.map(|a| match a {
            Ask::Rotate => Confirm {
                text: "Rotate the sync key? Every file is encrypted again under a new key, and \
                       every other device must join again with a new code."
                    .to_owned(),
                accept: "Rotate".to_owned(),
                destructive: true,
            },
            Ask::Recovery => Confirm {
                text: "Show the recovery code? Anyone who sees it can read every synced file. \
                       Make sure nobody is watching the screen."
                    .to_owned(),
                accept: "Show".to_owned(),
                destructive: false,
            },
        });
        PageView {
            title: "Settings sync".to_owned(),
            items,
            confirm,
        }
    }

    fn edit(&mut self, _id: ItemId, _value: &str) {}

    fn choose(&mut self, _id: ItemId, _index: usize) -> Vec<Request> {
        Vec::new()
    }

    fn activate(&mut self, id: ItemId, _now_ms: u64) -> Vec<Request> {
        let Some(s) = &self.status else {
            return Vec::new();
        };
        if self.busy && id != HIDE && id != INVITE_HIDE {
            return Vec::new();
        }
        match id {
            TOGGLE => {
                self.busy = true;
                self.note = None;
                vec![Request::SyncEnable(!s.enabled)]
            }
            NOW if s.enabled => {
                self.busy = true;
                self.note = None;
                vec![Request::SyncNow]
            }
            ROTATE if s.epoch.is_some() => {
                self.ask = Some(Ask::Rotate);
                Vec::new()
            }
            RECOVERY if self.code == Code::Never && s.epoch.is_some() => {
                self.ask = Some(Ask::Recovery);
                Vec::new()
            }
            HIDE if matches!(self.code, Code::Showing(_)) => {
                self.code = Code::Shown;
                Vec::new()
            }
            INVITE if self.invite == Invite::None && s.enabled && s.epoch.is_some() => {
                self.busy = true;
                self.invite = Invite::Fetching;
                self.note = None;
                vec![Request::SyncInvite]
            }
            INVITE_HIDE if matches!(self.invite, Invite::Showing(..)) => {
                self.invite = Invite::None;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirm(&mut self, accepted: bool, _now_ms: u64) -> Vec<Request> {
        match self.ask.take() {
            Some(_) if !accepted || self.busy => Vec::new(),
            Some(Ask::Rotate) => {
                self.busy = true;
                vec![Request::SyncRotate]
            }
            Some(Ask::Recovery) => {
                self.busy = true;
                self.code = Code::Fetching;
                vec![Request::SyncRecovery]
            }
            None => Vec::new(),
        }
    }

    fn answer(&mut self, a: Answer, _now_ms: u64) -> Vec<Request> {
        match a {
            Answer::Sync(s) => {
                self.busy = false;
                self.status = Some(s);
            }
            Answer::SyncInvite { uri, qr } => {
                self.busy = false;
                if self.invite == Invite::Fetching {
                    self.invite = Invite::Showing(uri, qr);
                }
            }
            Answer::RecoveryCode(c) => {
                self.busy = false;
                if self.code == Code::Fetching {
                    self.code = Code::Showing(c);
                }
            }
            Answer::Done(
                k @ (RequestKind::SyncEnable | RequestKind::SyncNow | RequestKind::SyncRotate),
            ) => {
                self.error = None;
                self.note = Some(
                    match k {
                        RequestKind::SyncEnable => "Saved in the settings.",
                        RequestKind::SyncNow => "Syncing now.",
                        _ => {
                            "The key was rotated. Join the other devices again from their sync \
                             pages or with the command line."
                        }
                    }
                    .to_owned(),
                );
                return vec![Request::SyncStatus];
            }
            Answer::Failed(k, f) => {
                self.busy = false;
                if k == RequestKind::SyncRecovery {
                    self.code = Code::Never;
                }
                if k == RequestKind::SyncInvite {
                    self.invite = Invite::None;
                }
                self.error = Some(failure_text(&f));
                if self.status.is_none() {
                    self.status = Some(SyncStatus::default());
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn tick(&mut self, _now_ms: u64) -> Vec<Request> {
        Vec::new()
    }

    fn close(&mut self) -> Vec<Request> {
        if matches!(self.code, Code::Showing(_)) {
            self.code = Code::Shown;
        }
        self.invite = Invite::None;
        Vec::new()
    }

    fn done(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::pairing_ui::{FailCode, Failure};
    use super::*;

    fn on() -> SyncStatus {
        SyncStatus {
            enabled: true,
            epoch: Some(2),
            blobs: 5,
            last_sync_ms: Some(0),
            conflicts: 1,
            error: None,
        }
    }

    #[test]
    fn status_and_actions() {
        let mut p = SyncPage::new();
        assert_eq!(p.start(0), vec![Request::SyncStatus]);
        p.answer(Answer::Sync(on()), 0);
        let v = p.view(120_000);
        assert!(v.items.contains(&Item::Text(
            "key version 2 \u{b7} 5 files \u{b7} last synced 2 min ago \u{b7} 1 conflict copy written"
                .into()
        )));
        assert_eq!(p.activate(NOW, 0), vec![Request::SyncNow]);
        assert!(p.activate(TOGGLE, 0).is_empty(), "busy");
        assert_eq!(
            p.answer(Answer::Done(RequestKind::SyncNow), 0),
            vec![Request::SyncStatus]
        );
        p.answer(Answer::Sync(on()), 0);
        assert_eq!(p.activate(TOGGLE, 0), vec![Request::SyncEnable(false)]);
    }

    #[test]
    fn rotation_asks_first() {
        let mut p = SyncPage::new();
        p.start(0);
        p.answer(Answer::Sync(on()), 0);
        assert!(p.activate(ROTATE, 0).is_empty());
        assert!(p.view(0).confirm.is_some_and(|c| c.destructive));
        assert!(p.confirm(false, 0).is_empty());
        p.activate(ROTATE, 0);
        assert_eq!(p.confirm(true, 0), vec![Request::SyncRotate]);
    }

    #[test]
    fn recovery_code_is_shown_once() {
        let mut p = SyncPage::new();
        p.start(0);
        p.answer(Answer::Sync(on()), 0);
        p.activate(RECOVERY, 0);
        assert_eq!(p.confirm(true, 0), vec![Request::SyncRecovery]);
        p.answer(
            Answer::RecoveryCode(SecretString::new("ABCDE-FGHJK".into())),
            0,
        );
        let v = p.view(0);
        assert!(
            v.items.iter().any(
                |i| matches!(i, Item::Reveal { value, .. } if value.expose() == "ABCDE-FGHJK")
            )
        );
        assert!(!format!("{v:?}").contains("ABCDE"));
        p.activate(HIDE, 0);
        let v = p.view(0);
        assert!(!v.items.iter().any(|i| matches!(i, Item::Reveal { .. })));
        assert!(p.activate(RECOVERY, 0).is_empty());
        assert!(p.view(0).confirm.is_none(), "not offered again");
    }

    #[test]
    fn invite_shows_the_link_as_qr_and_text_once() {
        let mut p = SyncPage::new();
        p.start(0);
        p.answer(Answer::Sync(on()), 0);
        assert_eq!(p.activate(INVITE, 0), vec![Request::SyncInvite]);
        assert!(p.activate(INVITE, 0).is_empty(), "one at a time");
        let qr = QrModules::new(21, vec![false; 21 * 21]);
        p.answer(
            Answer::SyncInvite {
                uri: SecretString::new("join-link-text".into()),
                qr: qr.clone(),
            },
            0,
        );
        let v = p.view(0);
        assert!(v.items.iter().any(|i| matches!(i, Item::Qr(_))));
        assert!(v.items.iter().any(
            |i| matches!(i, Item::Reveal { value, .. } if value.expose() == "join-link-text")
        ));
        assert!(!format!("{v:?}").contains("join-link"));
        p.activate(INVITE_HIDE, 0);
        let v = p.view(0);
        assert!(
            !v.items
                .iter()
                .any(|i| matches!(i, Item::Reveal { .. } | Item::Qr(_)))
        );
        // A new link can be made; closing the window forgets a shown one.
        assert_eq!(p.activate(INVITE, 0), vec![Request::SyncInvite]);
        p.answer(
            Answer::SyncInvite {
                uri: SecretString::new("second".into()),
                qr: None,
            },
            0,
        );
        p.close();
        assert!(
            !p.view(0)
                .items
                .iter()
                .any(|i| matches!(i, Item::Reveal { .. }))
        );
        // Off: no invitation.
        let mut q = SyncPage::new();
        q.start(0);
        q.answer(
            Answer::Sync(SyncStatus {
                enabled: false,
                ..on()
            }),
            0,
        );
        assert!(q.activate(INVITE, 0).is_empty());
    }

    #[test]
    fn refused_recovery_can_be_asked_again() {
        let mut p = SyncPage::new();
        p.start(0);
        p.answer(Answer::Sync(on()), 0);
        p.activate(RECOVERY, 0);
        p.confirm(true, 0);
        p.answer(
            Answer::Failed(
                RequestKind::SyncRecovery,
                Failure {
                    code: FailCode::Forbidden,
                    text: String::new(),
                },
            ),
            0,
        );
        assert!(p.view(0).items.iter().any(|i| matches!(i, Item::Error(_))));
        p.activate(RECOVERY, 0);
        assert!(p.view(0).confirm.is_some());
    }
}
