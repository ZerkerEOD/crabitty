//! The services page (`docs/specs/supporter-services.md` 9.5, 9.6, 9.8,
//! 15; WP-GUI6; desktop only): one address field per service (relay, sync,
//! hosted channel), and a status line per service from `ServiceStatus`:
//! the grant's expiry and the service's last reason, verbatim and
//! sanitised. No amount, plan or level is ever shown (the services send
//! none). A toolkit-independent [`Page`] (vocabulary in `pairing_ui`).
//!
//! An address may carry a credential: it is typed into a hidden field,
//! held as a [`SecretString`], sent once with `ServiceSet` and forgotten;
//! the page shows only the daemon's redacted form.
//!
//! The per-host toggles of spec 15 ("Use the hosted channel for this
//! host", "Use this device's notification rules on this host") are not on
//! this page: the specification names no setting or request that stores
//! them yet (reported by WP-GUI6).

use super::pairing_ui::{
    Answer, Button, Confirm, Item, ItemId, Page, PageView, Request, RequestKind, SecretString,
    Service, ServiceState, ServiceStatus, Tone, clean, failure_text, within,
};

const URL: u32 = 1000;
const SAVE: u32 = 2000;
const CLEAR: u32 = 3000;

/// The longest service address (`ServiceSet.url`, 6.4).
pub const URL_MAX: usize = 2048;

fn index(s: Service) -> usize {
    match s {
        Service::Relay => 0,
        Service::Sync => 1,
        Service::Tunnel => 2,
    }
}

#[derive(Debug, Default)]
struct Slot {
    status: Option<Result<ServiceStatus, String>>,
    typed: SecretString,
    busy: bool,
    error: Option<String>,
}

/// The services page of one daemon.
#[derive(Debug)]
pub struct ServicesPage {
    host: String,
    slots: [Slot; 3],
    ask_clear: Option<Service>,
}

impl ServicesPage {
    /// The page for `host`'s daemon.
    #[must_use]
    pub fn new(host: &str) -> Self {
        Self {
            host: clean(host, 255),
            slots: Default::default(),
            ask_clear: None,
        }
    }

    /// The status line of `s` (9.6, 9.8).
    #[must_use]
    pub fn status_line(s: &ServiceStatus, now_ms: u64) -> String {
        let reason = s
            .reason
            .as_deref()
            .map(|r| clean(r, 512))
            .filter(|r| !r.is_empty());
        let mut line = match s.state {
            ServiceState::Unconfigured => "Not configured".to_owned(),
            ServiceState::NoGrant => "Configured; waiting for a grant".to_owned(),
            ServiceState::Ready => "Ready".to_owned(),
            ServiceState::Renewing => "Renewing the grant".to_owned(),
            ServiceState::Failed => "The last request failed".to_owned(),
            ServiceState::Ending => "The service ended access for this host".to_owned(),
        };
        if let Some(exp) = s.grant_exp_ms {
            if exp > now_ms {
                line.push_str(&format!(" \u{b7} grant expires {}", within(now_ms, exp)));
            } else {
                line.push_str(" \u{b7} grant expired");
            }
        }
        if let Some(r) = reason {
            line.push_str(&format!(" \u{b7} the service said: \u{201c}{r}\u{201d}"));
        }
        line
    }
}

impl Page for ServicesPage {
    fn start(&mut self, _now_ms: u64) -> Vec<Request> {
        Service::ALL
            .iter()
            .map(|s| {
                self.slots[index(*s)].busy = true;
                Request::ServiceStatus(*s)
            })
            .collect()
    }

    fn view(&self, now_ms: u64) -> PageView {
        let mut items = vec![
            Item::Heading(format!("Services of {}", self.host)),
            Item::Text(
                "Each service's address comes from the service's own instructions. An address \
                 may include a credential: it goes to the host's key store and is never shown \
                 again."
                    .to_owned(),
            ),
        ];
        for s in Service::ALL {
            let i = index(s);
            let slot = &self.slots[i];
            items.push(Item::Heading(s.label().to_owned()));
            match &slot.status {
                None => items.push(Item::Text("Reading\u{2026}".to_owned())),
                Some(Ok(st)) => {
                    items.push(Item::Text(Self::status_line(st, now_ms)));
                    let url = clean(&st.url_redacted, URL_MAX);
                    if !url.is_empty() {
                        items.push(Item::Mono(url));
                    }
                }
                Some(Err(e)) => items.push(Item::Error(e.clone())),
            }
            if let Some(e) = &slot.error {
                items.push(Item::Error(e.clone()));
            }
            items.push(Item::Field {
                id: ItemId::row(URL, i),
                label: "New address".to_owned(),
                value: slot.typed.clone(),
                secret: true,
            });
            let configured =
                matches!(&slot.status, Some(Ok(st)) if st.state != ServiceState::Unconfigured);
            items.push(Item::Buttons(vec![
                Button::new(ItemId::row(SAVE, i), "Save", Tone::Suggested)
                    .enabled(!slot.busy && !slot.typed.is_blank()),
                Button::new(ItemId::row(CLEAR, i), "Remove\u{2026}", Tone::Destructive)
                    .enabled(!slot.busy && configured),
            ]));
        }
        let confirm = self.ask_clear.map(|s| Confirm {
            text: format!(
                "Remove the {} address and its credential from this host?",
                s.label().to_lowercase()
            ),
            accept: "Remove".to_owned(),
            destructive: true,
        });
        PageView {
            title: format!("Services \u{2014} {}", self.host),
            items,
            confirm,
        }
    }

    fn edit(&mut self, id: ItemId, value: &str) {
        let (family, i) = id.split();
        if family == URL
            && let Some(slot) = self.slots.get_mut(i)
        {
            slot.typed = SecretString::new(value.to_owned());
            slot.error = None;
        }
    }

    fn choose(&mut self, _id: ItemId, _index: usize) -> Vec<Request> {
        Vec::new()
    }

    fn activate(&mut self, id: ItemId, _now_ms: u64) -> Vec<Request> {
        let (family, i) = id.split();
        let Some(service) = Service::ALL.get(i).copied() else {
            return Vec::new();
        };
        let slot = &mut self.slots[i];
        if slot.busy {
            return Vec::new();
        }
        match family {
            SAVE if !slot.typed.is_blank() => {
                let url = SecretString::new(slot.typed.expose().trim().to_owned());
                slot.typed = SecretString::default();
                if url.expose().len() > URL_MAX || url.expose().contains(char::is_whitespace) {
                    slot.error = Some("That is not a service address.".to_owned());
                    return Vec::new();
                }
                slot.busy = true;
                vec![Request::ServiceSet { service, url }]
            }
            CLEAR => {
                self.ask_clear = Some(service);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirm(&mut self, accepted: bool, _now_ms: u64) -> Vec<Request> {
        match self.ask_clear.take() {
            Some(s) if accepted && !self.slots[index(s)].busy => {
                self.slots[index(s)].busy = true;
                vec![Request::ServiceClear(s)]
            }
            _ => Vec::new(),
        }
    }

    fn answer(&mut self, a: Answer, _now_ms: u64) -> Vec<Request> {
        match a {
            Answer::Service(s, st) => {
                let slot = &mut self.slots[index(s)];
                slot.busy = false;
                slot.status = Some(Ok(st));
            }
            Answer::Done(RequestKind::ServiceSet(s) | RequestKind::ServiceClear(s)) => {
                self.slots[index(s)].error = None;
                return vec![Request::ServiceStatus(s)];
            }
            Answer::Failed(RequestKind::ServiceStatus(s), f) => {
                let slot = &mut self.slots[index(s)];
                slot.busy = false;
                slot.status = Some(Err(failure_text(&f)));
            }
            Answer::Failed(RequestKind::ServiceSet(s) | RequestKind::ServiceClear(s), f) => {
                let slot = &mut self.slots[index(s)];
                slot.busy = false;
                slot.error = Some(failure_text(&f));
            }
            _ => {}
        }
        Vec::new()
    }

    fn tick(&mut self, _now_ms: u64) -> Vec<Request> {
        Vec::new()
    }

    fn close(&mut self) -> Vec<Request> {
        for s in &mut self.slots {
            s.typed = SecretString::default();
        }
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

    fn status(state: ServiceState) -> ServiceStatus {
        ServiceStatus {
            url_redacted: "https://sync.example.test/<redacted>".into(),
            grant_exp_ms: Some(2 * 86_400_000),
            state,
            reason: Some("lapsed\u{1b}[2J".into()),
        }
    }

    #[test]
    fn status_lines_show_expiry_and_reason_sanitised() {
        let l = ServicesPage::status_line(&status(ServiceState::Ending), 86_400_000);
        assert_eq!(
            l,
            "The service ended access for this host \u{b7} grant expires in 1 d \u{b7} the \
             service said: \u{201c}lapsed[2J\u{201d}"
        );
        let mut s = status(ServiceState::Ready);
        s.reason = None;
        assert_eq!(
            ServicesPage::status_line(&s, 3 * 86_400_000),
            "Ready \u{b7} grant expired"
        );
    }

    #[test]
    fn save_sends_the_typed_address_once_and_forgets_it() {
        let mut p = ServicesPage::new("desk");
        assert_eq!(p.start(0).len(), 3);
        for s in Service::ALL {
            p.answer(Answer::Service(s, status(ServiceState::Unconfigured)), 0);
        }
        p.edit(ItemId::row(URL, 1), " https://u:secret@sync.example.test/ ");
        let shown = format!("{:?}", p.view(0));
        assert!(!shown.contains("secret@"), "{shown}");
        let r = p.activate(ItemId::row(SAVE, 1), 0);
        let [Request::ServiceSet { service, url }] = r.as_slice() else {
            panic!("{r:?}");
        };
        assert_eq!(*service, Service::Sync);
        assert_eq!(url.expose(), "https://u:secret@sync.example.test/");
        assert!(p.slots[1].typed.is_blank());
        assert!(p.activate(ItemId::row(SAVE, 1), 0).is_empty(), "busy");
        assert_eq!(
            p.answer(Answer::Done(RequestKind::ServiceSet(Service::Sync)), 0),
            vec![Request::ServiceStatus(Service::Sync)]
        );
    }

    #[test]
    fn remove_asks_and_failures_show() {
        let mut p = ServicesPage::new("desk");
        p.start(0);
        p.answer(
            Answer::Service(Service::Relay, status(ServiceState::Ready)),
            0,
        );
        p.activate(ItemId::row(CLEAR, 0), 0);
        assert!(p.view(0).confirm.is_some());
        assert_eq!(
            p.confirm(true, 0),
            vec![Request::ServiceClear(Service::Relay)]
        );
        p.answer(
            Answer::Failed(
                RequestKind::ServiceClear(Service::Relay),
                Failure {
                    code: FailCode::Forbidden,
                    text: "local or SSH only".into(),
                },
            ),
            0,
        );
        assert!(p.view(0).items.iter().any(
            |i| matches!(i, Item::Error(e) if e == "Not allowed for this connection: local or SSH only")
        ));
    }

    #[test]
    fn no_amount_or_plan_wording() {
        let mut p = ServicesPage::new("desk");
        p.start(0);
        for s in Service::ALL {
            p.answer(Answer::Service(s, status(ServiceState::NoGrant)), 0);
        }
        let text = format!("{:?}", p.view(0)).to_lowercase();
        for w in ["price", "tier", "plan", "purchase", "level", "subscri"] {
            assert!(!text.contains(w), "{w}");
        }
    }
}
