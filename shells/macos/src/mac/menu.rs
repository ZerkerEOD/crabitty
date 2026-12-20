//! The menu bar and context menus as `NSMenu`s, from the model in
//! `crate::menu`.

use std::cell::RefCell;

use crabitty_core::MenuItem;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, class, msg_send, sel};
use objc2_foundation::{NSPoint, NSString};

use super::sys::ns_string;
use crate::menu::{Command, Entry, Menu};

thread_local! {
    /// The core action of each menu bar item, by tag.
    static ACTIONS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

/// The core action of the menu bar item with `tag`.
pub(crate) fn action_of(tag: isize) -> Option<&'static str> {
    ACTIONS.with(|a| {
        usize::try_from(tag)
            .ok()
            .and_then(|i| a.borrow().get(i).copied())
    })
}

fn new_menu(title: &str) -> Retained<AnyObject> {
    // SAFETY: NSMenu.h `-initWithTitle:` takes an NSString and returns the
    // menu (`init` family).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSMenu), alloc];
        msg_send![alloc, initWithTitle: &*ns_string(title)]
    }
}

fn new_item(title: &str, action: Option<Sel>, key: &str) -> Retained<AnyObject> {
    // SAFETY: NSMenuItem.h `-initWithTitle:action:keyEquivalent:` takes an
    // NSString, a SEL (NULL for none) and an NSString and returns the item
    // (`init` family).
    unsafe {
        let alloc: Allocated<AnyObject> = msg_send![class!(NSMenuItem), alloc];
        msg_send![
            alloc,
            initWithTitle: &*ns_string(title),
            action: action,
            keyEquivalent: &*ns_string(key)
        ]
    }
}

fn separator() -> Retained<AnyObject> {
    // SAFETY: NSMenuItem.h `+separatorItem` returns an item.
    unsafe { msg_send![class!(NSMenuItem), separatorItem] }
}

fn add(menu: &AnyObject, item: &AnyObject) {
    // SAFETY: NSMenu.h `-addItem:` takes an NSMenuItem.
    unsafe {
        let _: () = msg_send![menu, addItem: item];
    }
}

/// The menu bar for `menus`; its terminal items target `delegate`'s
/// `runMenuItem:`.
pub(crate) fn menu_bar(
    _mtm: MainThreadMarker,
    menus: &[Menu],
    delegate: &AnyObject,
    app: &AnyObject,
) -> Retained<AnyObject> {
    let bar = new_menu("");
    let mut actions = Vec::new();
    for m in menus {
        let top = new_item(&m.title, None, "");
        let sub = new_menu(&m.title);
        for e in &m.entries {
            match e {
                Entry::Separator => add(&sub, &separator()),
                Entry::Item(i) => {
                    let (selector, target) = match i.command {
                        Command::Action(id) => {
                            actions.push(id);
                            (sel!(runMenuItem:), Some(delegate))
                        }
                        Command::AppKit(name) => (
                            Sel::register(&std::ffi::CString::new(name).unwrap_or_default()),
                            None,
                        ),
                    };
                    let item = new_item(&i.title, Some(selector), &i.key);
                    // SAFETY: NSMenuItem.h: `keyEquivalentModifierMask` is
                    // NSEventModifierFlags (NSUInteger), `target` a weak
                    // `id` (the delegate lives for the process; nil sends
                    // along the responder chain), `tag` NSInteger.
                    unsafe {
                        let _: () =
                            msg_send![&*item, setKeyEquivalentModifierMask: i.mods as usize];
                        let _: () = msg_send![&*item, setTarget: target];
                        if matches!(i.command, Command::Action(_)) {
                            let tag = isize::try_from(actions.len() - 1).unwrap_or(-1);
                            let _: () = msg_send![&*item, setTag: tag];
                        }
                    }
                    add(&sub, &item);
                }
            }
        }
        // SAFETY: NSMenuItem.h `submenu` is an NSMenu property;
        // NSApplication.h `windowsMenu` an NSMenu property (AppKit lists
        // the windows in it) and `helpMenu` an NSMenu property (AppKit
        // adds its search field to it).
        unsafe {
            let _: () = msg_send![&*top, setSubmenu: &*sub];
            if m.windows {
                let _: () = msg_send![app, setWindowsMenu: &*sub];
            }
            if m.help {
                let _: () = msg_send![app, setHelpMenu: &*sub];
            }
        }
        add(&bar, &top);
    }
    ACTIONS.with(|a| *a.borrow_mut() = actions);
    bar
}

/// Builds the menu bar again from `keybinds` (the configuration's
/// `[keybinds]`, as just read) and puts it in place, so that its shortcuts
/// are those of the key map in force. Called after every reload of the
/// configuration, from a fresh turn of the main queue (never while a menu
/// is open: AppKit tracks menus in a loop of its own).
pub(crate) fn rebuild(keybinds: &std::collections::BTreeMap<String, crabitty_config::ActionRef>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(delegate) = super::app::delegate() else {
        return;
    };
    let keymap = crabitty_core::keybind::Keymap::build(keybinds).0;
    let app = super::sys::app();
    let bar = menu_bar(mtm, &crate::menu::main_menu(&keymap), &delegate, &app);
    super::sys::set_main_menu(&app, &bar);
}

/// `validateMenuItem:` of the menu bar's target: a moving item
/// (`crate::menu::MOVE_ITEMS`) is greyed when the window with the keyboard
/// cannot run it, and its tooltip says why; every other item can be chosen.
pub(crate) fn validate(item: &AnyObject) -> bool {
    // SAFETY: NSMenuItem.h `tag` is NSInteger.
    let tag: isize = unsafe { msg_send![item, tag] };
    let Some(id) = action_of(tag) else {
        return true;
    };
    if !crate::menu::MOVE_ITEMS.contains(&id) {
        return true;
    }
    let why = super::window::key_move_facts().and_then(|f| crate::menu::move_refusal(id, f));
    let tip = why.map(ns_string);
    // SAFETY: NSMenuItem.h `toolTip` is a copied, nullable NSString
    // property.
    unsafe {
        let _: () = msg_send![item, setToolTip: tip.as_deref()];
    }
    why.is_none()
}

/// Shows a context menu of `items` at (`x`, `y`) points of `view`; the
/// chosen item's index comes back through the delegate's
/// `runContextItem:` (see `window::context_item`). Runs a modal tracking
/// loop.
pub(crate) fn pop_up(
    _mtm: MainThreadMarker,
    items: &[MenuItem],
    tips: &[Option<String>],
    view: &AnyObject,
    x: f64,
    y: f64,
) {
    let menu = new_menu("");
    let delegate = super::app::delegate();
    // SAFETY: NSMenu.h `autoenablesItems` is BOOL.
    unsafe {
        let _: () = msg_send![&*menu, setAutoenablesItems: false];
    }
    let mut index = 0isize;
    for (n, i) in items.iter().enumerate() {
        match i {
            MenuItem::Separator => add(&menu, &separator()),
            MenuItem::Action { label, enabled, .. } => {
                let item = new_item(label, Some(sel!(runContextItem:)), "");
                // Why a greyed item cannot be chosen.
                let tip = tips
                    .get(n)
                    .and_then(Option::as_deref)
                    .filter(|t| !*enabled && !t.trim().is_empty())
                    .map(ns_string);
                // SAFETY: as in `menu_bar`; `enabled` is BOOL; NSMenuItem.h
                // `toolTip` is a copied, nullable NSString property.
                unsafe {
                    let _: () = msg_send![&*item, setTarget: delegate.as_deref()];
                    let _: () = msg_send![&*item, setTag: index];
                    let _: () = msg_send![&*item, setEnabled: *enabled];
                    if let Some(t) = &tip {
                        let _: () = msg_send![&*item, setToolTip: &**t];
                    }
                }
                index += 1;
                add(&menu, &item);
            }
        }
    }
    // Under a test: the built menu is recorded and closed again when the
    // test asked for that (`mac::scripted`). Nothing of this happens in the
    // app.
    let watch = super::testing::active().then(|| {
        let (items, enabled): (Vec<String>, Vec<bool>) = shown_items(&menu).into_iter().unzip();
        let (index, close) = super::scripted::menu_opened(items, enabled);
        let timer = close.map(|shot| {
            let menu = menu.clone();
            let started = std::time::Instant::now();
            super::sys::repeat_in_modal_loops(move || {
                if shot
                    && !super::scripted::shot_released()
                    && started.elapsed() < super::scripted::SHOT_WAIT
                {
                    return true;
                }
                // SAFETY: NSMenu.h `-cancelTracking` takes nothing and
                // ends the menu's tracking loop with nothing chosen.
                unsafe {
                    let _: () = msg_send![&*menu, cancelTracking];
                }
                // From a timer, not an event: the menu's loop looks again
                // once an event arrives.
                super::sys::wake_loops();
                false
            })
        });
        (index, timer)
    });
    // SAFETY: NSMenu.h `-popUpMenuPositioningItem:atLocation:inView:` takes
    // an item (nil), NSPoint in the view's coordinates and the view, and
    // returns BOOL after the menu closes.
    unsafe {
        let _: bool = msg_send![
            &*menu,
            popUpMenuPositioningItem: Option::<&AnyObject>::None,
            atLocation: NSPoint::new(x, y),
            inView: view
        ];
    }
    if let Some((index, timer)) = watch {
        if let Some(t) = timer {
            super::sys::stop_timer(&t);
        }
        super::scripted::menu_closed(index);
    }
}

/// The items of a built menu as it holds them: each title ("-" for a
/// separator) and whether it can be chosen.
pub(crate) fn shown_items(menu: &AnyObject) -> Vec<(String, bool)> {
    // SAFETY: NSMenu.h `numberOfItems` is NSInteger and `-itemAtIndex:`
    // returns the NSMenuItem; NSMenuItem.h `separatorItem` (getter
    // `isSeparatorItem`) and `enabled` (getter `isEnabled`) are BOOL and
    // `title` an NSString.
    unsafe {
        let n: isize = msg_send![menu, numberOfItems];
        (0..n.max(0))
            .map(|i| {
                let item: Retained<AnyObject> = msg_send![menu, itemAtIndex: i];
                let sep: bool = msg_send![&*item, isSeparatorItem];
                let enabled: bool = msg_send![&*item, isEnabled];
                if sep {
                    ("-".to_owned(), false)
                } else {
                    let t: Retained<NSString> = msg_send![&*item, title];
                    (t.to_string(), enabled)
                }
            })
            .collect()
    }
}

/// One item of a menu as shown: its title, whether it can be chosen, its
/// tooltip.
pub type ItemState = (String, bool, String);

/// The menu bar after AppKit validated its items, as a person opening each
/// menu sees it: each menu's title and its items' titles, whether each can
/// be chosen, and each one's tooltip (tests).
pub(crate) fn shown_bar_states() -> Vec<(String, Vec<ItemState>)> {
    // SAFETY: as in `shown_bar`; NSMenu.h `-update` takes nothing and
    // validates the items of a menu that enables them itself (the menu
    // bar's do); NSMenuItem.h `toolTip` is a nullable NSString.
    unsafe {
        let bar: Option<Retained<AnyObject>> = msg_send![&*super::sys::app(), mainMenu];
        let Some(bar) = bar else {
            return Vec::new();
        };
        let n: isize = msg_send![&*bar, numberOfItems];
        (0..n.max(0))
            .filter_map(|i| {
                let top: Retained<AnyObject> = msg_send![&*bar, itemAtIndex: i];
                let sub: Option<Retained<AnyObject>> = msg_send![&*top, submenu];
                let sub = sub?;
                let _: () = msg_send![&*sub, update];
                let t: Retained<NSString> = msg_send![&*sub, title];
                let count: isize = msg_send![&*sub, numberOfItems];
                let items = (0..count.max(0))
                    .map(|j| {
                        let item: Retained<AnyObject> = msg_send![&*sub, itemAtIndex: j];
                        let sep: bool = msg_send![&*item, isSeparatorItem];
                        if sep {
                            return ("-".to_owned(), false, String::new());
                        }
                        let title: Retained<NSString> = msg_send![&*item, title];
                        let enabled: bool = msg_send![&*item, isEnabled];
                        let tip: Option<Retained<NSString>> = msg_send![&*item, toolTip];
                        (
                            title.to_string(),
                            enabled,
                            tip.map(|t| t.to_string()).unwrap_or_default(),
                        )
                    })
                    .collect();
                Some((t.to_string(), items))
            })
            .collect()
    }
}

/// The menu bar as AppKit holds it now: each menu's title and the titles
/// of its items (`shown_items`).
pub(crate) fn shown_bar() -> Vec<(String, Vec<String>)> {
    // SAFETY: NSApplication.h `mainMenu` is a nullable NSMenu; NSMenuItem.h
    // `submenu` a nullable NSMenu and `title` an NSString; NSMenu as in
    // `shown_items`.
    unsafe {
        let bar: Option<Retained<AnyObject>> = msg_send![&*super::sys::app(), mainMenu];
        let Some(bar) = bar else {
            return Vec::new();
        };
        let n: isize = msg_send![&*bar, numberOfItems];
        (0..n.max(0))
            .map(|i| {
                let top: Retained<AnyObject> = msg_send![&*bar, itemAtIndex: i];
                let sub: Option<Retained<AnyObject>> = msg_send![&*top, submenu];
                let title = match &sub {
                    Some(m) => {
                        let t: Retained<NSString> = msg_send![&**m, title];
                        t.to_string()
                    }
                    None => String::new(),
                };
                let items = sub
                    .as_deref()
                    .map(|m| shown_items(m).into_iter().map(|(t, _)| t).collect())
                    .unwrap_or_default();
                (title, items)
            })
            .collect()
    }
}
