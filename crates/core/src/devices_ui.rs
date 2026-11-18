//! The devices page (`docs/specs/supporter-services.md` 4.2 to 4.4, 7.7,
//! 15; WP-GUI6): a daemon's registry with name, platform, role, added and
//! last seen; rename, change role, revoke (after a confirmation that names
//! the device), and the daemon key rotation's state with its steps.
//! A toolkit-independent [`Page`] (vocabulary in `pairing_ui`).
//!
//! The device key rotation of 7.7 (`devices rotate-key`) is not offered
//! here: the desktop's device key lives in its local daemon, which the
//! command line drives.

use super::pairing_ui::{
    Answer, Button, Confirm, DeviceRole, DeviceRow, Item, ItemId, KeyId, Page, PageView, Request,
    RequestKind, RotationState, RotationStep, SecretString, Tone, ago, clean, failure_text, within,
};

const RENAME: u32 = 1000;
const ROLE: u32 = 2000;
const REVOKE: u32 = 3000;
const NAME: u32 = 4000;
const SAVE: u32 = 5000;
const KEEP: u32 = 6000;
const REFRESH: ItemId = ItemId(1);
const BEGIN: ItemId = ItemId(2);
const SWITCH: ItemId = ItemId(3);
const FORCE: ItemId = ItemId(4);

/// The longest device name (`DeviceSet`, 6.4).
pub const NAME_MAX: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Revoke(KeyId),
    Force,
}

/// The devices page of one daemon.
#[derive(Debug)]
pub struct DevicesPage {
    host: String,
    rows: Option<Vec<DeviceRow>>,
    rotation: Option<RotationState>,
    fingerprint: Option<String>,
    renaming: Option<(KeyId, String)>,
    ask: Option<Ask>,
    busy: bool,
    error: Option<String>,
}

impl DevicesPage {
    /// The page for `host`'s daemon.
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: clean(host, 255),
            rows: None,
            rotation: None,
            fingerprint: None,
            renaming: None,
            ask: None,
            busy: false,
            error: None,
        }
    }

    fn row(&self, index: usize) -> Option<&DeviceRow> {
        self.rows.as_ref().and_then(|r| r.get(index))
    }

    fn name_of(&self, key: &KeyId) -> String {
        self.rows
            .iter()
            .flatten()
            .find(|r| &r.key_id == key)
            .map_or_else(|| "this device".to_owned(), |r| clean(&r.name, NAME_MAX))
    }

    fn detail(r: &DeviceRow, now_ms: u64) -> String {
        let mut d = vec![
            r.platform.label().to_owned(),
            r.role.label().to_owned(),
            format!("added {}", ago(now_ms, r.added_ms)),
        ];
        d.push(match r.last_seen_ms {
            Some(t) => format!("last seen {}", ago(now_ms, t)),
            None => "never seen".to_owned(),
        });
        if let Some(e) = r.expires_ms {
            d.push(if e > now_ms {
                format!("expires {}", within(now_ms, e))
            } else {
                "expired".to_owned()
            });
        }
        if r.push {
            d.push("push notifications".to_owned());
        }
        d.join(" \u{b7} ")
    }

    fn rotation_items(&self, items: &mut Vec<Item>, now_ms: u64) {
        items.push(Item::Heading("Host key".to_owned()));
        if let Some(fp) = &self.fingerprint {
            items.push(Item::Mono(fp.clone()));
        }
        let Some(r) = &self.rotation else {
            return;
        };
        match &r.next {
            None => {
                items.push(Item::Text(
                    "No key rotation is running. A rotation announces a new key to every \
                     device as it connects; the host switches once all of them acknowledged \
                     it, or after 30 days."
                        .to_owned(),
                ));
                items.push(Item::Buttons(vec![
                    Button::new(BEGIN, "Start key rotation", Tone::Normal).enabled(!self.busy),
                ]));
            }
            Some(next) => {
                let when = r
                    .announced_ms
                    .map(|t| format!(" (announced {})", ago(now_ms, t)))
                    .unwrap_or_default();
                items.push(Item::Text(format!(
                    "New key{when}: {} of {} devices acknowledged it.{}",
                    r.acked,
                    r.devices,
                    if r.due {
                        " The host may switch now."
                    } else {
                        ""
                    }
                )));
                items.push(Item::Mono(next.clone()));
                items.push(Item::Buttons(vec![
                    Button::new(SWITCH, "Switch now", Tone::Suggested).enabled(r.due && !self.busy),
                    Button::new(FORCE, "Switch without waiting\u{2026}", Tone::Destructive)
                        .enabled(!r.due && !self.busy),
                    Button::new(REFRESH, "Refresh", Tone::Normal),
                ]));
            }
        }
    }
}

impl Page for DevicesPage {
    fn start(&mut self, _now_ms: u64) -> Vec<Request> {
        self.busy = true;
        vec![
            Request::ListDevices,
            Request::Rotation(RotationStep::Status),
            Request::Fingerprint,
        ]
    }

    fn view(&self, now_ms: u64) -> PageView {
        let mut items = vec![Item::Heading(format!("Devices of {}", self.host))];
        if let Some(e) = &self.error {
            items.push(Item::Error(e.clone()));
        }
        match &self.rows {
            None => items.push(Item::Text("Reading the device list\u{2026}".to_owned())),
            Some(rows) if rows.is_empty() => {
                items.push(Item::Text("No device is paired with this host.".to_owned()));
            }
            Some(rows) => {
                for (i, r) in rows.iter().enumerate() {
                    let mut title = clean(&r.name, NAME_MAX);
                    if r.this_device {
                        title.push_str(" (this device)");
                    }
                    let controls = match &self.renaming {
                        Some((k, name)) if *k == r.key_id => vec![
                            Item::Field {
                                id: ItemId::row(NAME, i),
                                label: "Name".to_owned(),
                                value: SecretString::new(name.clone()),
                                secret: false,
                            },
                            Item::Buttons(vec![
                                Button::new(ItemId::row(SAVE, i), "Save", Tone::Suggested)
                                    .enabled(!name.trim().is_empty() && !self.busy),
                                Button::new(ItemId::row(KEEP, i), "Cancel", Tone::Normal),
                            ]),
                        ],
                        _ => vec![
                            Item::Choice {
                                id: ItemId::row(ROLE, i),
                                label: "Role".to_owned(),
                                options: DeviceRole::ALL
                                    .iter()
                                    .map(|r| r.label().to_owned())
                                    .collect(),
                                selected: r.role.index(),
                            },
                            Item::Buttons(vec![
                                Button::new(ItemId::row(RENAME, i), "Rename", Tone::Normal)
                                    .enabled(!self.busy),
                                Button::new(
                                    ItemId::row(REVOKE, i),
                                    "Revoke\u{2026}",
                                    Tone::Destructive,
                                )
                                .enabled(!self.busy),
                            ]),
                        ],
                    };
                    items.push(Item::Row {
                        title,
                        detail: Self::detail(r, now_ms),
                        controls,
                    });
                }
            }
        }
        self.rotation_items(&mut items, now_ms);
        let confirm = self.ask.map(|a| match a {
            Ask::Revoke(k) => Confirm {
                text: format!(
                    "Revoke {}? It is disconnected at once and must pair again to come back.",
                    self.name_of(&k)
                ),
                accept: "Revoke".to_owned(),
                destructive: true,
            },
            Ask::Force => {
                let (acked, devices) = self
                    .rotation
                    .as_ref()
                    .map_or((0, 0), |r| (r.acked, r.devices));
                Confirm {
                    text: format!(
                        "Switch the host key now? {} of {devices} devices acknowledged the new \
                         key; the others fail with \u{201c}daemon key changed\u{201d} and must \
                         pair again.",
                        acked
                    ),
                    accept: "Switch anyway".to_owned(),
                    destructive: true,
                }
            }
        });
        PageView {
            title: format!("Devices \u{2014} {}", self.host),
            items,
            confirm,
        }
    }

    fn edit(&mut self, id: ItemId, value: &str) {
        let (family, i) = id.split();
        if family != NAME {
            return;
        }
        let key = self.row(i).map(|r| r.key_id);
        if let (Some(key), Some((k, name))) = (key, &mut self.renaming)
            && *k == key
        {
            *name = clean(value, NAME_MAX);
        }
    }

    fn choose(&mut self, id: ItemId, index: usize) -> Vec<Request> {
        let (family, i) = id.split();
        if family != ROLE || self.busy {
            return Vec::new();
        }
        let (Some(row), Some(role)) = (self.row(i), DeviceRole::ALL.get(index)) else {
            return Vec::new();
        };
        if row.role == *role {
            return Vec::new();
        }
        let key_id = row.key_id;
        self.busy = true;
        vec![Request::SetRole {
            key_id,
            role: *role,
        }]
    }

    fn activate(&mut self, id: ItemId, _now_ms: u64) -> Vec<Request> {
        match id {
            REFRESH => {
                return vec![
                    Request::ListDevices,
                    Request::Rotation(RotationStep::Status),
                ];
            }
            BEGIN if !self.busy => {
                self.busy = true;
                return vec![Request::Rotation(RotationStep::Begin)];
            }
            SWITCH if !self.busy && self.rotation.as_ref().is_some_and(|r| r.due) => {
                self.busy = true;
                return vec![Request::Rotation(RotationStep::Switch { force: false })];
            }
            FORCE if !self.busy && self.rotation.as_ref().is_some_and(|r| r.next.is_some()) => {
                self.ask = Some(Ask::Force);
            }
            _ => {}
        }
        let (family, i) = id.split();
        let Some(row) = self.row(i).cloned() else {
            return Vec::new();
        };
        match family {
            RENAME if !self.busy => {
                self.renaming = Some((row.key_id, clean(&row.name, NAME_MAX)));
            }
            KEEP => self.renaming = None,
            SAVE if !self.busy => {
                if let Some((k, name)) = self.renaming.take()
                    && k == row.key_id
                    && !name.trim().is_empty()
                {
                    self.busy = true;
                    return vec![Request::RenameDevice {
                        key_id: k,
                        name: name.trim().to_owned(),
                    }];
                }
            }
            REVOKE if !self.busy => self.ask = Some(Ask::Revoke(row.key_id)),
            _ => {}
        }
        Vec::new()
    }

    fn confirm(&mut self, accepted: bool, _now_ms: u64) -> Vec<Request> {
        let Some(ask) = self.ask.take() else {
            return Vec::new();
        };
        if !accepted || self.busy {
            return Vec::new();
        }
        self.busy = true;
        match ask {
            Ask::Revoke(key_id) => vec![Request::Revoke { key_id }],
            Ask::Force => vec![Request::Rotation(RotationStep::Switch { force: true })],
        }
    }

    fn answer(&mut self, a: Answer, _now_ms: u64) -> Vec<Request> {
        match a {
            Answer::Devices(rows) => {
                self.busy = false;
                if let Some((k, _)) = &self.renaming
                    && !rows.iter().any(|r| &r.key_id == k)
                {
                    self.renaming = None;
                }
                self.rows = Some(rows);
            }
            Answer::Rotation(r) => {
                self.busy = false;
                self.fingerprint = Some(clean(&r.current, 64));
                self.rotation = Some(r);
            }
            Answer::Fingerprint(fp) => {
                if self.fingerprint.is_none() {
                    self.fingerprint = Some(clean(&fp, 64));
                }
            }
            Answer::Done(
                RequestKind::SetRole | RequestKind::RenameDevice | RequestKind::Revoke,
            ) => {
                self.error = None;
                return vec![
                    Request::ListDevices,
                    Request::Rotation(RotationStep::Status),
                ];
            }
            Answer::Failed(RequestKind::Rotation, f) => {
                self.busy = false;
                // A peer that may not rotate (not admin, over the network)
                // sees no rotation section rather than an error.
                if self.rotation.is_some() {
                    self.error = Some(failure_text(&f));
                }
            }
            Answer::Failed(RequestKind::Fingerprint, _) => {}
            Answer::Failed(_, f) => {
                self.busy = false;
                self.error = Some(failure_text(&f));
                if self.rows.is_none() {
                    self.rows = Some(Vec::new());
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
        Vec::new()
    }

    fn done(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::pairing_ui::{FailCode, Failure, Platform};
    use super::*;

    fn row(id: u8, name: &str, role: DeviceRole) -> DeviceRow {
        DeviceRow {
            key_id: [id; 16],
            name: name.into(),
            platform: Platform::Android,
            role,
            added_ms: 0,
            expires_ms: None,
            last_seen_ms: Some(3_600_000),
            push: true,
            this_device: id == 1,
        }
    }

    fn loaded() -> DevicesPage {
        let mut p = DevicesPage::new("server");
        assert_eq!(p.start(0).len(), 3);
        p.answer(
            Answer::Devices(vec![
                row(1, "laptop", DeviceRole::Admin),
                row(2, "phone", DeviceRole::ReadWrite),
            ]),
            0,
        );
        p.answer(
            Answer::Rotation(RotationState {
                current: "SHA256:cur".into(),
                next: None,
                announced_ms: None,
                acked: 0,
                devices: 2,
                due: false,
            }),
            0,
        );
        p
    }

    #[test]
    fn rows_show_the_registry() {
        let p = loaded();
        let v = p.view(7_200_000);
        let rows: Vec<_> = v
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Row { title, detail, .. } => Some((title.clone(), detail.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(rows[0].0, "laptop (this device)");
        assert_eq!(
            rows[1].1,
            "Android \u{b7} Read-write \u{b7} added 2 h ago \u{b7} last seen 1 h ago \u{b7} push notifications"
        );
        assert!(v.items.contains(&Item::Mono("SHA256:cur".into())));
    }

    #[test]
    fn role_change_and_rename_send_device_set() {
        let mut p = loaded();
        assert!(p.choose(ItemId::row(ROLE, 1), 1).is_empty(), "same role");
        assert_eq!(
            p.choose(ItemId::row(ROLE, 1), 0),
            vec![Request::SetRole {
                key_id: [2; 16],
                role: DeviceRole::ReadOnly
            }]
        );
        assert!(
            p.choose(ItemId::row(ROLE, 0), 0).is_empty(),
            "one at a time"
        );
        assert_eq!(
            p.answer(Answer::Done(RequestKind::SetRole), 0),
            vec![
                Request::ListDevices,
                Request::Rotation(RotationStep::Status)
            ]
        );
        p.answer(
            Answer::Devices(vec![row(2, "phone", DeviceRole::ReadOnly)]),
            0,
        );
        p.activate(ItemId::row(RENAME, 0), 0);
        p.edit(ItemId::row(NAME, 0), "  tablet\u{7}  ");
        assert_eq!(
            p.activate(ItemId::row(SAVE, 0), 0),
            vec![Request::RenameDevice {
                key_id: [2; 16],
                name: "tablet".into()
            }]
        );
    }

    #[test]
    fn revoke_asks_first_naming_the_device() {
        let mut p = loaded();
        assert!(p.activate(ItemId::row(REVOKE, 1), 0).is_empty());
        let c = p.view(0).confirm.expect("a confirmation");
        assert!(c.text.starts_with("Revoke phone?") && c.destructive);
        assert!(p.confirm(false, 0).is_empty());
        assert!(p.view(0).confirm.is_none());
        p.activate(ItemId::row(REVOKE, 1), 0);
        assert_eq!(
            p.confirm(true, 0),
            vec![Request::Revoke { key_id: [2; 16] }]
        );
    }

    #[test]
    fn rotation_steps() {
        let mut p = loaded();
        assert_eq!(
            p.activate(BEGIN, 0),
            vec![Request::Rotation(RotationStep::Begin)]
        );
        p.answer(
            Answer::Rotation(RotationState {
                current: "SHA256:cur".into(),
                next: Some("SHA256:next".into()),
                announced_ms: Some(0),
                acked: 1,
                devices: 2,
                due: false,
            }),
            0,
        );
        let v = p.view(60_000);
        assert!(
            v.items
                .iter()
                .any(|i| matches!(i, Item::Text(t) if t.contains("1 of 2 devices")))
        );
        assert!(p.activate(SWITCH, 0).is_empty(), "not due yet");
        assert!(p.activate(FORCE, 0).is_empty());
        let c = p.view(0).confirm.expect("asks before forcing");
        assert!(c.text.contains("1 of 2"));
        assert_eq!(
            p.confirm(true, 0),
            vec![Request::Rotation(RotationStep::Switch { force: true })]
        );
    }

    #[test]
    fn failures_show_and_unlock() {
        let mut p = DevicesPage::new("h");
        p.start(0);
        p.answer(
            Answer::Failed(
                RequestKind::ListDevices,
                Failure {
                    code: FailCode::Forbidden,
                    text: String::new(),
                },
            ),
            0,
        );
        p.answer(
            Answer::Failed(
                RequestKind::Rotation,
                Failure {
                    code: FailCode::Forbidden,
                    text: String::new(),
                },
            ),
            0,
        );
        let v = p.view(0);
        assert!(
            v.items
                .iter()
                .any(|i| matches!(i, Item::Error(e) if e.starts_with("Not allowed")))
        );
        assert!(!v.items.iter().any(|i| matches!(i, Item::Buttons(_))));
    }
}
