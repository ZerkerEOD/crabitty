//! WinRT toasts (daily-driver spec 11.4). Content and tags come from
//! `crate::toast`. Failures are returned, never shown: the caller falls
//! back to `FlashWindowEx` (spec 11.4: quiet failure).

use std::collections::VecDeque;
use std::sync::Arc;

use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    ToastActivatedEventArgs, ToastNotification, ToastNotificationManager,
    ToastNotificationPriority, ToastNotifier,
};
use windows::core::{HSTRING, IInspectable, Interface};

/// The notifier for our AUMID and the toasts shown (kept so their
/// `Activated` handlers stay registered; at most `crate::toast::REMEMBERED`).
pub(crate) struct Toasts {
    notifier: ToastNotifier,
    shown: VecDeque<ToastNotification>,
}

impl std::fmt::Debug for Toasts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Toasts")
            .field("shown", &self.shown.len())
            .finish()
    }
}

impl Toasts {
    /// `ToastNotificationManager::CreateToastNotifierWithId(aumid)`.
    pub(crate) fn new(aumid: &str) -> windows::core::Result<Self> {
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid))?;
        Ok(Self {
            notifier,
            shown: VecDeque::new(),
        })
    }

    /// Shows a toast, delivered as `delivery` says. `on_click` receives the activation arguments (the
    /// toast's `launch` value) on a WinRT thread; it must only queue and
    /// post to the UI thread.
    pub(crate) fn show(
        &mut self,
        xml: &str,
        tag: &str,
        group: &str,
        delivery: crate::toast::Delivery,
        on_click: Arc<dyn Fn(String) + Send + Sync>,
    ) -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        toast.SetTag(&HSTRING::from(tag))?;
        toast.SetGroup(&HSTRING::from(group))?;
        // Best effort: an older system without these interfaces still
        // shows the toast normally.
        if delivery.quiet {
            let _ = toast.SetSuppressPopup(true);
        }
        if delivery.high_priority {
            let _ = toast.SetPriority(ToastNotificationPriority::High);
        }
        let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
            if let Ok(a) = args.ok()
                && let Ok(e) = a.cast::<ToastActivatedEventArgs>()
                && let Ok(s) = e.Arguments()
            {
                on_click(s.to_string_lossy());
            }
            Ok(())
        });
        toast.Activated(&handler)?;
        self.notifier.Show(&toast)?;
        self.shown.push_back(toast);
        while self.shown.len() > crate::toast::REMEMBERED {
            self.shown.pop_front();
        }
        Ok(())
    }
}
