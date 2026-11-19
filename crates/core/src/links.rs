//! Hyperlinks: OSC 8 links and URLs detected in plain text, hover and the
//! open policy (`docs/specs/daily-driver.md` section 14.2; owner spec 7:
//! "Sanitise OSC 8 link schemes").
//!
//! Opening is always the shell's (`Host::open_uri`, `Host::reveal_path`),
//! after the core decided with [`decide`] (or [`decide_on`]) whether to
//! open at once, ask, or refuse. Nothing here touches a file or starts a
//! process. Rules:
//! - OSC 8 targets already passed vt-core's checks (length, printable
//!   ASCII, scheme allow-list).
//! - Detected URLs: `http`, `https`, `mailto`, `ftp` and `file` only,
//!   scanned on hover within one logical line, at most 2048 bytes,
//!   trailing `.,;:!?` and an unbalanced closing bracket excluded.
//! - Opened: `http`, `https` and `mailto` (spec 14.2: the shells open
//!   those only); `file:` targets are revealed in the file manager, never
//!   executed, and refused unless their host is empty, `localhost` or this
//!   machine's name; every other scheme (`ftp` included) is refused.
//! - `links.confirm = "non_web"`: `http` and `https` open at once,
//!   everything else asks; `always` asks; `never` does not ask.
//! - Whatever `links.confirm` says, it asks when the visible text names a
//!   different host than the target (anti-spoofing), when an `http(s)`
//!   target carries user information (`https://bank.example@evil.example/`)
//!   or a host that is not plain ASCII or is punycode (`xn--`), our rules.
//!
//! - Plugin schemes (plugins spec 4.2, `onUri:<scheme>`): a scheme an
//!   enabled plugin registered ([`set_plugin_schemes`], from the
//!   contributions) is also detected as `<scheme>://...` and, once allowed
//!   by the same rules (`non_web` asks), opened by handing the URI to that
//!   plugin, never to the desktop. The built-in schemes above cannot be
//!   taken over. OSC 8 links with a plugin scheme attach in panes created
//!   after the plugin index was read ([`crate::apply::engine_config`]).
//!
//! - Session links (remote-sessions spec 10.1): `<BINARY_NAME>://session/<alias>`
//!   ([`SESSION_SCHEME`]) is detected and taken from OSC 8 like a plugin
//!   scheme, but never handed to a plugin or the desktop: its alias must
//!   pass the SSH alias whitelist ([`session_link_alias`]), and a click
//!   always asks, whatever `links.confirm` says, naming the host, because
//!   opening one makes the window run `ssh` to that host to list its
//!   sessions. On "yes" the window shows the session picker for the host
//!   (`TerminalWindow::open_session_link`); attaching is a further pick.
//!
//! How the window uses it (package W): on pointer motion call [`link_at`]
//! with the viewport rows and keep the result in a [`LinkHover`]; while
//! [`modifier_held`] the hovered link's [`HoveredLink::runs`] are drawn as
//! `HighlightKind::LinkHover` and [`pointer_shape`] picks the pointer. On a
//! click call [`decide_on`] with the hovered link's target and visible
//! text: `Open` → `Host::open_uri`; `Reveal` → `Host::reveal_path`; `Ask`
//! → `Host::confirm` with the text, and on "yes" act on [`resolve`];
//! `Refuse` → a banner with the reason.

use std::ops::Range;
use std::path::PathBuf;

use crabitty_config::model::{LinkConfirm, LinkModifier};
use crabitty_vt_core::Terminal;
use crabitty_vt_core::grid::{HyperlinkId, RowRef};
use crabitty_vt_core::input::Modifiers;

use crate::host::PointerShape;

/// Longest detected URL in bytes (spec 14.2); a longer one is not
/// detected at all (a cut URL would open the wrong address).
pub const URL_MAX_BYTES: usize = 2048;

/// Characters of a target shown in a confirmation (our choice; longer ones
/// are cut in the middle so both ends stay visible).
pub const CONFIRM_TARGET_MAX_CHARS: usize = 2048;

/// Characters of the visible text shown in a confirmation (our choice).
pub const CONFIRM_TEXT_MAX_CHARS: usize = 256;

/// Detected schemes with the separator that must follow them (spec 14.2).
const DETECT: [(&str, &str); 5] = [
    ("https", "://"),
    ("http", "://"),
    ("ftp", "://"),
    ("file", "://"),
    ("mailto", ":"),
];

/// Schemes the core handles itself; a plugin cannot register them (nor
/// [`SESSION_SCHEME`]).
pub const BUILT_IN_SCHEMES: [&str; 5] = ["http", "https", "mailto", "file", "ftp"];

/// The scheme of session links, `<BINARY_NAME>://session/<alias>`
/// (remote-sessions spec 10.1).
pub const SESSION_SCHEME: &str = crabitty_brand::BINARY_NAME;

/// The SSH alias of a `<BINARY_NAME>://session/<alias>` link (spec 10.1),
/// checked with the alias rule of spec 7.2 ([`alias_ok`]).
pub fn session_link_alias(uri: &str) -> Option<String> {
    let rest = uri
        .get(..SESSION_SCHEME.len())
        .filter(|s| s.eq_ignore_ascii_case(SESSION_SCHEME))
        .and_then(|_| uri[SESSION_SCHEME.len()..].strip_prefix("://session/"))?;
    let alias = rest.strip_suffix('/').unwrap_or(rest);
    alias_ok(alias).then(|| alias.to_owned())
}

/// The alias rule of remote-sessions spec 7.2 (a whitelist): 1 to 255
/// bytes of `[user@]host`, each part an ASCII letter or digit followed by
/// letters, digits, `.`, `_` or `-`; or a bracketed IPv6 literal host.
pub fn alias_ok(a: &str) -> bool {
    if a.is_empty() || a.len() > 255 {
        return false;
    }
    let part = |p: &str| {
        let mut c = p.chars();
        c.next().is_some_and(|f| f.is_ascii_alphanumeric())
            && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    };
    let (user, host) = match a.split_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, a),
    };
    if user.is_some_and(|u| !part(u)) {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.parse::<std::net::Ipv6Addr>().is_ok();
    }
    part(host)
}

/// Whether `uri` is a session link ([`session_link_alias`] accepts it).
pub fn is_session_link(uri: &str) -> bool {
    session_link_alias(uri).is_some()
}

static PLUGIN_SCHEMES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// The schemes enabled plugins registered (`onUri:<scheme>`), lowercase,
/// without the built-in ones. Process-wide: set from the contributions.
pub fn set_plugin_schemes(mut schemes: Vec<String>) {
    for s in &mut schemes {
        s.make_ascii_lowercase();
    }
    schemes.retain(|s| {
        !BUILT_IN_SCHEMES.contains(&s.as_str()) && s != SESSION_SCHEME && valid_scheme(s)
    });
    schemes.sort();
    schemes.dedup();
    if let Ok(mut g) = PLUGIN_SCHEMES.write() {
        *g = schemes;
    }
}

/// See [`set_plugin_schemes`].
pub fn plugin_schemes() -> Vec<String> {
    PLUGIN_SCHEMES.read().map(|g| g.clone()).unwrap_or_default()
}

/// Whether `uri`'s scheme is one a plugin registered.
pub fn is_plugin_scheme(uri: &str) -> bool {
    scheme_of(uri).is_some_and(|s| plugin_schemes().contains(&s))
}

fn valid_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.len() <= 32
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// What to do with a click on a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenDecision {
    /// Open it now.
    Open(String),
    /// Ask first, showing this text (target, and the visible text when it
    /// differs). On "yes", act on [`resolve`] of the same target.
    Ask(String),
    /// Reveal a local file in the file manager.
    Reveal(std::path::PathBuf),
    /// Refuse, with the reason for a banner.
    Refuse(&'static str),
}

/// A URL found in plain text: columns `start..end` of one viewport row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedUrl {
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
    /// The URL.
    pub url: String,
}

// ------------------------------------------------------------------ policy

/// Applies the open policy to `target` shown as `visible_text`, with no
/// local host name (only empty and `localhost` `file:` hosts are local).
pub fn decide(target: &str, visible_text: &str, confirm: LinkConfirm) -> OpenDecision {
    decide_on(target, visible_text, confirm, None)
}

/// [`decide`] where `local_host` is this machine's name, also accepted as
/// the host of a `file:` URI (compared case-insensitively).
pub fn decide_on(
    target: &str,
    visible_text: &str,
    confirm: LinkConfirm,
    local_host: Option<&str>,
) -> OpenDecision {
    let action = resolve(target, local_host);
    if let OpenDecision::Refuse(_) = action {
        return action;
    }
    if let Some(alias) = session_link_alias(target) {
        // Always asked (spec 10.1): the answer runs `ssh` to `alias`.
        return OpenDecision::Ask(session_confirm_text(target, visible_text, &alias));
    }
    let web = matches!(scheme_of(target).as_deref(), Some("http" | "https"));
    let spoof = spoofed(target, visible_text);
    let risky = web && risky_web_target(target);
    let ask = spoof
        || risky
        || match confirm {
            LinkConfirm::Always => true,
            LinkConfirm::Never => false,
            LinkConfirm::NonWeb => !web,
        };
    if ask {
        OpenDecision::Ask(confirm_text(target, visible_text, &action, spoof, risky))
    } else {
        action
    }
}

/// What opening `target` means once allowed: [`OpenDecision::Open`] for
/// `http`, `https` and `mailto`, [`OpenDecision::Reveal`] for a local
/// `file:` URI, [`OpenDecision::Refuse`] for anything else. Never
/// [`OpenDecision::Ask`].
pub fn resolve(target: &str, local_host: Option<&str>) -> OpenDecision {
    resolve_with(target, local_host, &plugin_schemes())
}

/// [`resolve`] with an explicit list of plugin schemes: a target with one
/// of them (and something after the colon) is [`OpenDecision::Open`]; the
/// window hands it to the plugin host instead of the desktop.
pub fn resolve_with(target: &str, local_host: Option<&str>, plugin: &[String]) -> OpenDecision {
    if target.is_empty()
        || target.len() > 64 * 1024
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return OpenDecision::Refuse("the link target is not a valid address");
    }
    let Some(scheme) = scheme_of(target) else {
        return OpenDecision::Refuse("the link target is not a valid address");
    };
    let rest = &target[scheme.len() + 1..];
    match scheme.as_str() {
        "http" | "https" => {
            if host_of(target).is_some_and(|h| !h.is_empty()) {
                OpenDecision::Open(target.to_owned())
            } else {
                OpenDecision::Refuse("the link target is not a valid address")
            }
        }
        "mailto" => {
            if rest.is_empty() {
                OpenDecision::Refuse("the link target is not a valid address")
            } else {
                OpenDecision::Open(target.to_owned())
            }
        }
        "file" => resolve_file(rest, local_host),
        s if s == SESSION_SCHEME => {
            if is_session_link(target) {
                OpenDecision::Open(target.to_owned())
            } else {
                OpenDecision::Refuse("the session link does not name a valid SSH host")
            }
        }
        s if plugin.iter().any(|p| p == s) => {
            if rest.trim_start_matches('/').is_empty() || target.len() > URL_MAX_BYTES {
                OpenDecision::Refuse("the link target is not a valid address")
            } else {
                OpenDecision::Open(target.to_owned())
            }
        }
        _ => OpenDecision::Refuse("only http, https, mailto and file links are opened"),
    }
}

/// A `file:` URI after `file:` (RFC 8089): `//host/path` or `/path`.
fn resolve_file(rest: &str, local_host: Option<&str>) -> OpenDecision {
    const BAD: OpenDecision = OpenDecision::Refuse("the file link is not a valid local path");
    let (host, path) = match rest.strip_prefix("//") {
        Some(r) => match r.find('/') {
            Some(i) => r.split_at(i),
            None => return BAD,
        },
        None if rest.starts_with('/') => ("", rest),
        None => return BAD,
    };
    let local = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || local_host.is_some_and(|l| !l.is_empty() && host.eq_ignore_ascii_case(l));
    if !local {
        return OpenDecision::Refuse("file links to another computer are not opened");
    }
    let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    let Some(bytes) = percent_decode(path) else {
        return BAD;
    };
    let Ok(path) = String::from_utf8(bytes) else {
        return BAD;
    };
    if path.chars().any(char::is_control) {
        return BAD;
    }
    // RFC 8089 appendix E.2: `file:///C:/x` names the DOS path `C:/x`.
    #[cfg(windows)]
    let path = {
        let b = path.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            path[1..].to_owned()
        } else {
            path
        }
    };
    OpenDecision::Reveal(PathBuf::from(path))
}

/// RFC 3986 2.1 percent-decoding; `None` on a malformed escape.
fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The RFC 3986 3.1 scheme, lowercased.
fn scheme_of(uri: &str) -> Option<String> {
    let end = uri.find(':')?;
    let s = &uri[..end];
    let mut chars = s.chars();
    let first = chars.next()?;
    (first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then(|| s.to_ascii_lowercase())
}

/// The authority of a `scheme://authority/…` URI.
fn authority_of(uri: &str) -> Option<&str> {
    let scheme_end = uri.find(':')?;
    let rest = uri[scheme_end + 1..].strip_prefix("//")?;
    Some(&rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())])
}

/// The host of a URI, normalised for comparison: lowercase, no user
/// information, no port, no trailing dot; an IPv6 literal keeps its
/// brackets. For `mailto:` the domain of the first address.
fn host_of(uri: &str) -> Option<String> {
    if scheme_of(uri).as_deref() == Some("mailto") {
        let addr = &uri[7..];
        let addr = &addr[..addr.find(['?', ',']).unwrap_or(addr.len())];
        let domain = &addr[addr.rfind('@')? + 1..];
        return Some(normalise_host(domain));
    }
    let auth = authority_of(uri)?;
    let host = &auth[auth.rfind('@').map_or(0, |i| i + 1)..];
    let host = if host.starts_with('[') {
        &host[..=host.find(']')?]
    } else {
        match host.rfind(':') {
            Some(i) if host[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &host[..i],
            Some(_) => return None,
            None => host,
        }
    };
    Some(normalise_host(host))
}

fn normalise_host(h: &str) -> String {
    let h = h.trim_end_matches('.').to_lowercase();
    match h.strip_prefix("www.") {
        Some(rest) if !rest.is_empty() => rest.to_owned(),
        _ => h,
    }
}

/// An `http(s)` target that asks whatever the setting: user information
/// before the host, or a host that is not plain ASCII or is punycode
/// (homograph risk).
fn risky_web_target(target: &str) -> bool {
    let Some(auth) = authority_of(target) else {
        return false;
    };
    auth.contains('@')
        || !auth.is_ascii()
        || auth
            .to_ascii_lowercase()
            .split('.')
            .any(|l| l.starts_with("xn--"))
}

/// The anti-spoofing rule: the visible text contains a URL or a host name
/// whose host differs from the target's. Host names without a scheme are
/// looked for only when the target is a web or mail link (a `file:` link's
/// text is usually a file name such as `main.rs`).
fn spoofed(target: &str, visible: &str) -> bool {
    let target_host = host_of(target).unwrap_or_default();
    let urls = detect_urls(visible);
    for (_, url) in &urls {
        if host_of(url).unwrap_or_default() != target_host {
            return true;
        }
    }
    let bare = matches!(
        scheme_of(target).as_deref(),
        Some("http" | "https" | "ftp" | "mailto")
    );
    if !bare {
        return false;
    }
    // Blank out the URLs found, then look at the remaining words.
    let mut rest = String::with_capacity(visible.len());
    let mut last = 0;
    for (r, _) in &urls {
        rest.push_str(&visible[last..r.start]);
        rest.push(' ');
        last = r.end;
    }
    rest.push_str(&visible[last..]);
    rest.split(|c: char| !(c.is_alphanumeric() || c == '.' || c == '-'))
        .map(|t| t.trim_matches(['.', '-']))
        .filter(|t| looks_like_host(t))
        .any(|t| normalise_host(t) != target_host)
}

/// `label.label…` whose last label is alphabetic of two or more letters,
/// or a dotted IPv4 address.
fn looks_like_host(t: &str) -> bool {
    let labels: Vec<&str> = t.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty()) {
        return false;
    }
    let last = labels[labels.len() - 1];
    let tld = last.len() >= 2 && last.chars().all(char::is_alphabetic);
    let ipv4 = labels.len() == 4
        && labels
            .iter()
            .all(|l| l.len() <= 3 && l.bytes().all(|b| b.is_ascii_digit()));
    tld || ipv4
}

/// The text of a confirmation (plain text; the shell shows it as is).
fn confirm_text(
    target: &str,
    visible: &str,
    action: &OpenDecision,
    spoof: bool,
    risky: bool,
) -> String {
    let mut s = String::new();
    match action {
        OpenDecision::Reveal(p) => {
            s.push_str("Show this file in the file manager?\n");
            s.push_str(&shown(&p.to_string_lossy(), CONFIRM_TARGET_MAX_CHARS));
        }
        _ => {
            s.push_str("Open this link?\n");
            s.push_str(&shown(target, CONFIRM_TARGET_MAX_CHARS));
        }
    }
    let text = crate::notify::sanitize(visible, CONFIRM_TEXT_MAX_CHARS);
    if !text.is_empty() && text != target {
        s.push_str("\nLink text: ");
        s.push_str(&text);
    }
    if spoof {
        s.push_str("\nWarning: the link text names a different site than the link opens.");
    }
    if risky {
        s.push_str(
            "\nWarning: the address has a user name or a non-ASCII host; check where it goes.",
        );
    }
    s
}

/// The confirmation of a session link: names the SSH host the answer
/// connects to, the link, and the visible text when it differs.
fn session_confirm_text(target: &str, visible: &str, alias: &str) -> String {
    let mut s = format!(
        "List the sessions on the SSH host \u{201c}{alias}\u{201d}?\n\
         This connects to that host with ssh.\n"
    );
    s.push_str(&shown(target, CONFIRM_TARGET_MAX_CHARS));
    let text = crate::notify::sanitize(visible, CONFIRM_TEXT_MAX_CHARS);
    if !text.is_empty() && text != target {
        s.push_str("\nLink text: ");
        s.push_str(&text);
        if session_link_alias(&text).is_some_and(|a| a != alias) {
            s.push_str("\nWarning: the link text names a different host than the link opens.");
        }
    }
    s
}

/// `text` without control characters, cut in the middle with `…` when
/// longer than `max` characters.
fn shown(text: &str, max: usize) -> String {
    let clean: Vec<char> = text
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'))
        .collect();
    if clean.len() <= max {
        return clean.into_iter().collect();
    }
    let head = (max - 1) / 2;
    let tail = max - 1 - head;
    let mut s: String = clean[..head].iter().collect();
    s.push('…');
    s.extend(&clean[clean.len() - tail..]);
    s
}

// ------------------------------------------------------------------ detection

/// URLs in `line` (one logical line's text) with their byte ranges, in
/// order, not overlapping (spec 14.2).
///
/// A URL starts with `http://`, `https://`, `ftp://`, `file://` or
/// `mailto:` (case-insensitive) not preceded by a letter, digit, `+`, `-`
/// or `.`; it runs over ASCII graphic characters except `<>"'`{}|\^` and
/// over non-ASCII letters and digits (so CJK text in a path stays, CJK
/// punctuation such as `。` ends it); then trailing `.,;:!?` and closing
/// brackets without a matching opening one inside the URL are dropped.
/// It must have a host (`http`, `https`, `ftp`; an IPv6 literal in
/// brackets is one), a path (`file`) or an `@` (`mailto`), and be at most
/// [`URL_MAX_BYTES`] long.
pub fn detect_urls(line: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut extra = plugin_schemes();
    extra.push(SESSION_SCHEME.to_owned());
    detect_urls_with(line, &extra)
}

/// [`detect_urls`] that also detects `<scheme>://...` for each of
/// `plugin` (registered plugin schemes).
pub fn detect_urls_with(line: &str, plugin: &[String]) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < line.len() {
        if let Some((scheme, prefix)) = scheme_at(line, i, plugin) {
            let start_rest = i + prefix;
            let raw_end = url_end(line, start_rest);
            if raw_end - i > URL_MAX_BYTES + 64 {
                // Far too long to become a URL by trimming: skip the run
                // (keeps hostile input linear).
                i = raw_end;
                continue;
            }
            let end = trim_trailing(line, start_rest, raw_end);
            if end > start_rest
                && end - i <= URL_MAX_BYTES
                && valid_rest(scheme, &line[start_rest..end])
            {
                out.push((i..end, line[i..end].to_owned()));
                i = end;
            } else {
                i = start_rest;
            }
            continue;
        }
        i += line[i..].chars().next().map_or(1, char::len_utf8);
    }
    out
}

/// The scheme starting at byte `i` and the length of scheme plus
/// separator, at a word start.
fn scheme_at<'a>(line: &str, i: usize, plugin: &'a [String]) -> Option<(&'a str, usize)> {
    let b = &line.as_bytes()[i..];
    if !b.first()?.is_ascii_alphabetic() {
        return None;
    }
    if let Some(prev) = line[..i].chars().next_back()
        && (prev.is_alphanumeric() || matches!(prev, '+' | '-' | '.'))
    {
        return None;
    }
    let fixed = DETECT.iter().map(|(s, sep)| (*s, *sep));
    let extra = plugin.iter().map(|s| (s.as_str(), "://"));
    fixed.chain(extra).find_map(|(scheme, sep)| {
        let n = scheme.len() + sep.len();
        (b.len() >= n
            && b[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
            && &b[scheme.len()..n] == sep.as_bytes())
        .then_some((scheme, n))
    })
}

fn is_url_char(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_graphic()
            && !matches!(
                c,
                '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '\\' | '^'
            )
    } else {
        c.is_alphanumeric()
    }
}

/// End of the run of URL characters from `from`.
fn url_end(line: &str, from: usize) -> usize {
    line[from..]
        .char_indices()
        .find(|(_, c)| !is_url_char(*c))
        .map_or(line.len(), |(k, _)| from + k)
}

/// Drops trailing punctuation and unbalanced closing brackets, never
/// before `floor`.
fn trim_trailing(line: &str, floor: usize, mut end: usize) -> usize {
    while end > floor {
        let s = &line[floor..end];
        let Some(c) = s.chars().next_back() else {
            break;
        };
        let unbalanced = |open: char, close: char| {
            c == close && s.matches(open).count() < s.matches(close).count()
        };
        if matches!(c, '.' | ',' | ';' | ':' | '!' | '?')
            || unbalanced('(', ')')
            || unbalanced('[', ']')
        {
            end -= c.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// The part after `scheme:` or `scheme://` is well formed enough.
fn valid_rest(scheme: &str, rest: &str) -> bool {
    match scheme {
        "mailto" => rest.contains('@') && !rest.starts_with('@'),
        "file" => {
            let path_start = rest.find('/').unwrap_or(rest.len());
            path_start < rest.len()
        }
        _ => {
            let auth = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
            let host = &auth[auth.rfind('@').map_or(0, |i| i + 1)..];
            valid_host_port(host)
        }
    }
}

/// `host[:port]` or `[ipv6][:port]` with a non-empty host.
fn valid_host_port(hp: &str) -> bool {
    let (host, port) = if let Some(v6) = hp.strip_prefix('[') {
        let Some(close) = v6.find(']') else {
            return false;
        };
        let addr = &v6[..close];
        // RFC 3986 3.2.2 IP-literal, with an RFC 6874 zone (`%25` then
        // unreserved characters).
        let (ip, zone) = match addr.find('%') {
            Some(p) => (&addr[..p], Some(&addr[p..])),
            None => (addr, None),
        };
        let zone_ok = zone.is_none_or(|z| {
            z.strip_prefix("%25").is_some_and(|z| {
                !z.is_empty()
                    && z.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~'))
            })
        });
        if ip.is_empty()
            || !ip.contains(':')
            || !ip
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
            || !zone_ok
        {
            return false;
        }
        (addr, &v6[close + 1..])
    } else {
        match hp.find(':') {
            Some(i) => (&hp[..i], &hp[i..]),
            None => (hp, ""),
        }
    };
    let port_ok = port.is_empty()
        || port.strip_prefix(':').is_some_and(|p| {
            !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())
        });
    !host.is_empty()
        && port_ok
        && (hp.starts_with('[')
            || host
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_')))
}

/// Detected URLs of one row on its own (no wrapping), as columns.
pub fn detect_in_row(row: &RowRef<'_>) -> Vec<DetectedUrl> {
    let mut text = String::new();
    let mut cols = Vec::new();
    row.text_mapped(&mut text, &mut cols);
    detect_urls(&text)
        .into_iter()
        .filter_map(|(r, url)| {
            let start = *cols.get(r.start)?;
            let last = *cols.get(r.end - 1)?;
            Some(DetectedUrl {
                start,
                end: last + cell_width(row, last),
                url,
            })
        })
        .collect()
}

// ------------------------------------------------------------------ hover

/// Where a hovered link comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkSource {
    /// An OSC 8 hyperlink.
    Osc8(HyperlinkId),
    /// A URL detected in the text (`links.detect_urls`).
    Detected,
}

/// Cells `start..end` of viewport row `row` that belong to a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkRun {
    /// Index into the rows passed to [`link_at`].
    pub row: usize,
    /// First column.
    pub start: u16,
    /// One past the last column.
    pub end: u16,
}

/// The link under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoveredLink {
    /// Origin.
    pub source: LinkSource,
    /// What a click opens (give it to [`decide_on`]).
    pub target: String,
    /// The text the user sees for it: an OSC 8 link's contiguous cells
    /// around the pointer (across soft wraps), or the detected URL.
    pub visible_text: String,
    /// Every viewport cell run to underline: for OSC 8 all cells with the
    /// same link (the OSC 8 specification hovers cells sharing an id
    /// together), for a detected URL its cells on each row it spans.
    pub runs: Vec<LinkRun>,
}

/// The link at viewport `row`, `col`. `rows` are the viewport's rows top
/// to bottom (history rows included when scrolled back); `term` resolves
/// OSC 8 ids. An OSC 8 link wins over a detected URL; URLs are detected
/// only when `detect` (`links.detect_urls`), within the logical line
/// (rows joined by soft wraps) inside `rows`.
pub fn link_at(
    term: &Terminal,
    rows: &[RowRef<'_>],
    row: usize,
    col: u16,
    detect: bool,
) -> Option<HoveredLink> {
    let r = rows.get(row)?;
    let col = if r.cell(col)?.is_spacer() && col > 0 {
        col - 1
    } else {
        col
    };
    if let Some(id) = r.cell(col)?.hyperlink()
        && let Some(link) = term.hyperlink_by_id(id)
    {
        return Some(osc8_link(rows, row, col, id, link.uri()));
    }
    if detect {
        return detected_link(rows, row, col);
    }
    None
}

/// The rows `first..=last` of the logical line holding `row`.
fn logical_line(rows: &[RowRef<'_>], row: usize) -> (usize, usize) {
    let mut first = row;
    while first > 0 && rows[first - 1].wrapped() {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < rows.len() && rows[last].wrapped() {
        last += 1;
    }
    (first, last)
}

fn cell_width(row: &RowRef<'_>, col: u16) -> u16 {
    if row.cell(col).is_some_and(|c| c.is_wide()) {
        2
    } else {
        1
    }
}

fn osc8_link(rows: &[RowRef<'_>], row: usize, col: u16, id: HyperlinkId, uri: &str) -> HoveredLink {
    // A cell belongs when it carries the id, or is the spacer of a wide
    // cell that does.
    let member = |r: &RowRef<'_>, c: u16, prev: bool| {
        r.cell(c)
            .is_some_and(|cell| cell.hyperlink() == Some(id) || (prev && cell.is_spacer()))
    };
    let mut runs = Vec::new();
    for (ri, r) in rows.iter().enumerate() {
        let mut c = 0;
        let mut prev = false;
        let mut start = None;
        while c < r.cols() {
            let m = member(r, c, prev);
            match (m, start) {
                (true, None) => start = Some(c),
                (false, Some(s)) => {
                    runs.push(LinkRun {
                        row: ri,
                        start: s,
                        end: c,
                    });
                    start = None;
                }
                _ => {}
            }
            prev = m;
            c += 1;
        }
        if let Some(s) = start {
            runs.push(LinkRun {
                row: ri,
                start: s,
                end: r.cols(),
            });
        }
    }
    // Visible text: the contiguous member cells around the pointer, in
    // logical-line order.
    let (first, last) = logical_line(rows, row);
    let mut cells: Vec<(usize, u16, bool)> = Vec::new();
    for (ri, r) in rows.iter().enumerate().take(last + 1).skip(first) {
        let mut prev = false;
        for c in 0..r.cols() {
            let m = member(r, c, prev);
            cells.push((ri, c, m));
            prev = m;
        }
    }
    let at = cells
        .iter()
        .position(|&(r, c, _)| r == row && c == col)
        .unwrap_or(0);
    let mut lo = at;
    while lo > 0 && cells[lo - 1].2 {
        lo -= 1;
    }
    let mut hi = at;
    while hi + 1 < cells.len() && cells[hi + 1].2 {
        hi += 1;
    }
    let mut visible = String::new();
    for &(r, c, _) in &cells[lo..=hi] {
        if let Some(cell) = rows[r].cell(c) {
            if cell.cell().is_empty() && !cell.is_spacer() {
                visible.push(' ');
            } else {
                cell.write_text(&mut visible);
            }
        }
    }
    HoveredLink {
        source: LinkSource::Osc8(id),
        target: uri.to_owned(),
        visible_text: visible.trim().to_owned(),
        runs,
    }
}

fn detected_link(rows: &[RowRef<'_>], row: usize, col: u16) -> Option<HoveredLink> {
    let (first, last) = logical_line(rows, row);
    let mut text = String::new();
    let mut map: Vec<(usize, u16)> = Vec::new();
    let mut cols = Vec::new();
    for (ri, r) in rows.iter().enumerate().take(last + 1).skip(first) {
        cols.clear();
        r.text_mapped(&mut text, &mut cols);
        map.extend(cols.iter().map(|&c| (ri, c)));
    }
    let at = map.iter().position(|&(r, c)| r == row && c == col)?;
    let (range, url) = detect_urls(&text)
        .into_iter()
        .find(|(r, _)| r.contains(&at))?;
    let runs = runs_of(rows, &map, range);
    Some(HoveredLink {
        source: LinkSource::Detected,
        visible_text: url.clone(),
        target: url,
        runs,
    })
}

/// Per-row column runs covered by the bytes `range` of a mapped line.
fn runs_of(rows: &[RowRef<'_>], map: &[(usize, u16)], range: Range<usize>) -> Vec<LinkRun> {
    let mut runs: Vec<LinkRun> = Vec::new();
    for &(r, c) in &map[range] {
        let end = c + cell_width(&rows[r], c);
        match runs.last_mut() {
            Some(run) if run.row == r => {
                run.start = run.start.min(c);
                run.end = run.end.max(end);
            }
            _ => runs.push(LinkRun {
                row: r,
                start: c,
                end,
            }),
        }
    }
    runs
}

/// The hovered link of one pane (pointer motion updates it; the renderer
/// underlines it while the modifier is held).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkHover {
    link: Option<HoveredLink>,
}

impl LinkHover {
    /// Replaces the hovered link; `true` when it changed (redraw).
    pub fn set(&mut self, link: Option<HoveredLink>) -> bool {
        let changed = self.link != link;
        self.link = link;
        changed
    }

    /// The hovered link.
    pub fn link(&self) -> Option<&HoveredLink> {
        self.link.as_ref()
    }
}

/// Whether the link modifier is held (spec 14.2). `links.modifier =
/// "none"` needs no modifier, except while the program tracks the mouse:
/// then Ctrl is required (spec: "with mouse reporting on, a modifier is
/// always required"; Ctrl is our choice).
pub fn modifier_held(setting: LinkModifier, mods: Modifiers, mouse_reporting: bool) -> bool {
    let need = match setting {
        LinkModifier::Ctrl => Modifiers::CTRL,
        LinkModifier::Shift => Modifiers::SHIFT,
        LinkModifier::Alt => Modifiers::ALT,
        LinkModifier::None if mouse_reporting => Modifiers::CTRL,
        LinkModifier::None => return true,
    };
    mods.contains(need)
}

/// The pointer over a pane: [`PointerShape::Link`] over a link with the
/// modifier held, else `otherwise` (the pane's usual shape).
pub fn pointer_shape(
    hovering_link: bool,
    modifier_held: bool,
    otherwise: PointerShape,
) -> PointerShape {
    if hovering_link && modifier_held && otherwise != PointerShape::Hidden {
        PointerShape::Link
    } else {
        otherwise
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_vt_core::{Config, Size};

    // -------------------------------------------------------- plugin schemes

    #[test]
    fn plugin_schemes_are_detected_and_handed_on_after_the_policy() {
        let p = vec!["ssh".to_owned()];
        let found: Vec<String> = detect_urls_with("x ssh://web1 y", &p)
            .into_iter()
            .map(|(_, u)| u)
            .collect();
        assert_eq!(found, ["ssh://web1"]);
        assert!(detect_urls_with("x ssh://web1 y", &[]).is_empty());
        assert_eq!(
            resolve_with("ssh://web1", None, &p),
            OpenDecision::Open("ssh://web1".into())
        );
        assert!(matches!(
            resolve_with("ssh://web1", None, &[]),
            OpenDecision::Refuse(_)
        ));
        assert!(matches!(
            resolve_with("ssh://", None, &p),
            OpenDecision::Refuse(_)
        ));
        // The registry drops built-ins and malformed schemes. The scheme
        // name is unique to this test (the registry is process-wide).
        set_plugin_schemes(vec![
            "PlugTest".into(),
            "https".into(),
            "file".into(),
            "bad scheme".into(),
            SESSION_SCHEME.to_ascii_uppercase(),
        ]);
        assert_eq!(plugin_schemes(), ["plugtest"]);
        assert!(is_plugin_scheme("plugtest://h/x"));
        assert!(!is_plugin_scheme("https://h/x"));
        // The same confirmation rules as other non-web links.
        assert!(matches!(
            decide("plugtest://h/x", "plugtest://h/x", LinkConfirm::NonWeb),
            OpenDecision::Ask(_)
        ));
        assert_eq!(
            decide("plugtest://h/x", "plugtest://h/x", LinkConfirm::Never),
            OpenDecision::Open("plugtest://h/x".into())
        );
        // A built-in keeps its own handling.
        assert_eq!(
            decide("https://h/x", "https://h/x", LinkConfirm::NonWeb),
            OpenDecision::Open("https://h/x".into())
        );
        set_plugin_schemes(Vec::new());
    }

    #[test]
    fn session_links_always_ask_naming_the_host() {
        let s = SESSION_SCHEME;
        let link = format!("{s}://session/build-01");
        assert_eq!(
            detect_urls(&format!("open {link}."))
                .into_iter()
                .map(|(_, u)| u)
                .collect::<Vec<_>>(),
            [link.as_str()]
        );
        for confirm in [LinkConfirm::Never, LinkConfirm::NonWeb, LinkConfirm::Always] {
            let OpenDecision::Ask(text) = decide(&link, &link, confirm) else {
                panic!("a session link asks ({confirm:?})");
            };
            assert!(text.contains("\u{201c}build-01\u{201d}"), "{text}");
            assert!(text.contains(&link), "{text}");
        }
        // Link text naming another host is called out.
        let OpenDecision::Ask(text) = decide(
            &link,
            &format!("{s}://session/trusted"),
            LinkConfirm::NonWeb,
        ) else {
            panic!("asks")
        };
        assert!(text.contains("different host"), "{text}");
        assert_eq!(resolve(&link, None), OpenDecision::Open(link.clone()));
        for bad in ["-oProxyCommand=x", "a%20b", "", "h;x"] {
            assert!(matches!(
                decide(&format!("{s}://session/{bad}"), "x", LinkConfirm::Never),
                OpenDecision::Refuse(_)
            ));
        }
        assert!(matches!(
            decide(&format!("{s}://other/host"), "x", LinkConfirm::Never),
            OpenDecision::Refuse(_)
        ));
        // OSC 8 targets with the scheme attach (the engine allow-list).
        let cfg =
            crate::apply::engine_config(&crabitty_config::Config::default(), Size::new(10, 2));
        assert!(cfg.hyperlink_schemes.iter().any(|x| x == s));
    }

    // -------------------------------------------------------------- detection

    fn urls(line: &str) -> Vec<String> {
        detect_urls(line).into_iter().map(|(_, u)| u).collect()
    }

    #[test]
    fn detection_table() {
        let table: &[(&str, &[&str])] = &[
            ("see https://example.com now", &["https://example.com"]),
            ("HTTP://EXAMPLE.COM/A", &["HTTP://EXAMPLE.COM/A"]),
            ("http://a.b/c?d=e&f=g#h", &["http://a.b/c?d=e&f=g#h"]),
            (
                "ftp://ftp.example.org/pub/x.tar.gz",
                &["ftp://ftp.example.org/pub/x.tar.gz"],
            ),
            ("file:///home/u/a%20b.txt", &["file:///home/u/a%20b.txt"]),
            ("file://host/etc/x", &["file://host/etc/x"]),
            ("mail mailto:me@example.com.", &["mailto:me@example.com"]),
            // Other schemes are not detected.
            (
                "javascript:alert(1) ssh://h/ data:text/html,x gopher://g/",
                &[],
            ),
            ("www.example.com example.com", &[]),
            // Trailing punctuation.
            ("go to https://example.com.", &["https://example.com"]),
            (
                "https://example.com/a, https://example.com/b;",
                &["https://example.com/a", "https://example.com/b"],
            ),
            ("really https://example.com/x?!", &["https://example.com/x"]),
            ("https://example.com/a:", &["https://example.com/a"]),
            ("https://example.com/a.b.", &["https://example.com/a.b"]),
            // Parentheses and brackets.
            ("(see https://example.com/x)", &["https://example.com/x"]),
            (
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                &["https://en.wikipedia.org/wiki/Rust_(programming_language)"],
            ),
            (
                "(https://en.wikipedia.org/wiki/Rust_(language)).",
                &["https://en.wikipedia.org/wiki/Rust_(language)"],
            ),
            ("[https://example.com/a]", &["https://example.com/a"]),
            ("https://example.com/a[1]", &["https://example.com/a[1]"]),
            // Quotes and angle brackets end it.
            ("<https://example.com/x>", &["https://example.com/x"]),
            ("\"https://example.com/x\"", &["https://example.com/x"]),
            ("'https://example.com/x'", &["https://example.com/x"]),
            ("`https://example.com/x`", &["https://example.com/x"]),
            // IPv6 literals and ports.
            ("http://[::1]:8080/x", &["http://[::1]:8080/x"]),
            ("http://[2001:db8::7]/", &["http://[2001:db8::7]/"]),
            ("(http://[fe80::1%25eth0]/)", &["http://[fe80::1%25eth0]/"]),
            ("http://[::1", &[]),
            ("http://[zz::1]/", &[]),
            ("http://127.0.0.1:3000/api", &["http://127.0.0.1:3000/api"]),
            ("http://host:99999999/", &[]),
            // Wide characters.
            ("見て https://例え.jp/パス を", &["https://例え.jp/パス"]),
            (
                "https://example.com/路径。次の文",
                &["https://example.com/路径"],
            ),
            (
                "リンク:https://example.com/、です",
                &["https://example.com/"],
            ),
            // Needs a host / path / address.
            ("http:// x https:/// mailto: mailto:@x file://", &[]),
            // Word boundary.
            ("xhttps://example.com", &[]),
            ("a.https://example.com", &[]),
            ("=https://example.com", &["https://example.com"]),
            // Several.
            (
                "a https://x.io b http://y.io c",
                &["https://x.io", "http://y.io"],
            ),
        ];
        for (line, want) in table {
            assert_eq!(urls(line), *want, "{line:?}");
        }
    }

    #[test]
    fn detection_ranges_and_length_limit() {
        let line = "ab https://é.example/x cd";
        let found = detect_urls(line);
        assert_eq!(found.len(), 1);
        let (r, u) = &found[0];
        assert_eq!(&line[r.clone()], u);
        let long = format!("https://example.com/{}", "a".repeat(URL_MAX_BYTES));
        assert_eq!(urls(&long), Vec::<String>::new());
        let just = format!("https://example.com/{}", "a".repeat(URL_MAX_BYTES - 20));
        assert_eq!(just.len(), URL_MAX_BYTES);
        assert_eq!(urls(&just), std::slice::from_ref(&just));
        // Pathological input stays linear enough and never panics.
        let junk = "https://".repeat(5000) + &"(".repeat(3000) + &")".repeat(3000);
        let _ = detect_urls(&junk);
        for s in [
            "",
            "h",
            "https:",
            "\u{10FFFF}https://a.b",
            "https://a.b\u{0}x",
        ] {
            let _ = detect_urls(s);
        }
    }

    // -------------------------------------------------------------- open policy

    use LinkConfirm::{Always, Never, NonWeb};

    fn kind(d: &OpenDecision) -> &'static str {
        match d {
            OpenDecision::Open(_) => "open",
            OpenDecision::Ask(_) => "ask",
            OpenDecision::Reveal(_) => "reveal",
            OpenDecision::Refuse(_) => "refuse",
        }
    }

    #[test]
    fn open_policy_table() {
        let table: &[(&str, &str, LinkConfirm, &str)] = &[
            ("https://example.com/", "", NonWeb, "open"),
            ("http://example.com/", "click here", NonWeb, "open"),
            ("HTTPS://Example.COM/", "", NonWeb, "open"),
            ("https://example.com/", "", Always, "ask"),
            ("https://example.com/", "", Never, "open"),
            ("mailto:me@example.com", "", NonWeb, "ask"),
            ("mailto:me@example.com", "", Never, "open"),
            ("file:///home/u/x.txt", "x.txt", NonWeb, "ask"),
            ("file:///home/u/x.txt", "x.txt", Never, "reveal"),
            ("file://localhost/home/u/x.txt", "", Never, "reveal"),
            ("file://LOCALHOST/x", "", Never, "reveal"),
            ("file://otherhost/home/u/x.txt", "", Never, "refuse"),
            ("file://otherhost/home/u/x.txt", "", NonWeb, "refuse"),
            ("file:/home/u/x", "", Never, "reveal"),
            ("file:relative", "", Never, "refuse"),
            ("file:///bad%zz", "", Never, "refuse"),
            ("file:///nul%00x", "", Never, "refuse"),
            ("file:///bad%ff", "", Never, "refuse"),
            ("ftp://ftp.example.org/x", "", Never, "refuse"),
            ("javascript:alert(1)", "", Never, "refuse"),
            ("ssh://host", "", Never, "refuse"),
            ("vbscript:x", "", Always, "refuse"),
            ("", "", Never, "refuse"),
            ("no scheme", "", Never, "refuse"),
            ("https://exa mple.com/", "", Never, "refuse"),
            ("https://example.com/\u{7}", "", Never, "refuse"),
            ("https:///path", "", Never, "refuse"),
            ("mailto:", "", Never, "refuse"),
            // Spoofing: visible text names a different host: always asks.
            (
                "https://evil.example/",
                "https://bank.example/login",
                Never,
                "ask",
            ),
            ("https://evil.example/", "bank.example", Never, "ask"),
            (
                "https://evil.example/",
                "Log in at www.bank.example now",
                Never,
                "ask",
            ),
            ("https://evil.example/", "10.0.0.1", Never, "ask"),
            ("https://evil.example/", "http://[::1]/", Never, "ask"),
            (
                "mailto:a@evil.example",
                "support@bank.example",
                Never,
                "ask",
            ),
            // Same host (case, www., trailing dot, port, userinfo-free): no.
            (
                "https://www.Example.com:443/a",
                "example.com",
                NonWeb,
                "open",
            ),
            (
                "https://example.com./a",
                "https://EXAMPLE.com/b",
                NonWeb,
                "open",
            ),
            (
                "https://example.com/a",
                "https://example.com/a/file.txt",
                NonWeb,
                "open",
            ),
            (
                "https://example.com/",
                "Read the docs (v1.2)",
                NonWeb,
                "open",
            ),
            ("http://[::1]:8080/", "http://[::1]/", NonWeb, "open"),
            // File links: file names are not host names.
            ("file:///src/main.rs", "main.rs", Never, "reveal"),
            ("file:///x", "https://bank.example", Never, "ask"),
            // Risky web targets: user information, non-ASCII, punycode.
            ("https://bank.example@evil.example/", "", Never, "ask"),
            ("https://xn--bnk-sna.example/", "", Never, "ask"),
            ("https://bänk.example/", "", Never, "ask"),
        ];
        for (target, visible, confirm, want) in table {
            let d = decide(target, visible, *confirm);
            assert_eq!(
                kind(&d),
                *want,
                "{target:?} shown as {visible:?} with {confirm:?}: {d:?}"
            );
        }
    }

    #[test]
    fn local_host_name_is_local() {
        let d = decide_on("file://MyBox/home/u/x", "", Never, Some("mybox"));
        assert_eq!(d, OpenDecision::Reveal(PathBuf::from("/home/u/x")));
        assert_eq!(
            kind(&decide_on("file://other/x", "", Never, Some("mybox"))),
            "refuse"
        );
        assert_eq!(kind(&decide_on("file:///x", "", Never, Some(""))), "reveal");
        assert_eq!(
            kind(&decide_on("file://x/y", "", Never, Some(""))),
            "refuse"
        );
    }

    #[test]
    fn resolve_after_yes() {
        assert_eq!(
            resolve("mailto:a@b.c", None),
            OpenDecision::Open("mailto:a@b.c".into())
        );
        assert_eq!(
            resolve("file:///a%20b/c?q#f", None),
            OpenDecision::Reveal(PathBuf::from("/a b/c"))
        );
        // Spoofed or risky links still resolve to the plain action once the
        // user agreed.
        assert_eq!(
            resolve("https://bank.example@evil.example/", None),
            OpenDecision::Open("https://bank.example@evil.example/".into())
        );
    }

    #[test]
    fn confirmation_text() {
        let OpenDecision::Ask(t) =
            decide("https://evil.example/x", "https://bank.example/", NonWeb)
        else {
            panic!()
        };
        assert_eq!(
            t,
            "Open this link?\nhttps://evil.example/x\nLink text: https://bank.example/\n\
             Warning: the link text names a different site than the link opens."
        );
        let OpenDecision::Ask(t) = decide("mailto:me@example.com", "mailto:me@example.com", NonWeb)
        else {
            panic!()
        };
        assert_eq!(t, "Open this link?\nmailto:me@example.com");
        let OpenDecision::Ask(t) =
            decide("file:///home/u/x.txt", "x\u{1b}[31m.txt\u{202e}", NonWeb)
        else {
            panic!()
        };
        assert_eq!(
            t,
            "Show this file in the file manager?\n/home/u/x.txt\nLink text: x[31m.txt"
        );
        let OpenDecision::Ask(t) = decide("https://a@b.example/", "", NonWeb) else {
            panic!()
        };
        assert!(t.ends_with("check where it goes."), "{t}");
        // A huge target is cut in the middle: both ends stay visible.
        let long = format!("https://example.com/{}END", "a".repeat(5000));
        let OpenDecision::Ask(t) = decide(&long, "", Always) else {
            panic!()
        };
        let shown_target = t.lines().nth(1).unwrap();
        assert_eq!(shown_target.chars().count(), CONFIRM_TARGET_MAX_CHARS);
        assert!(shown_target.starts_with("https://example.com/") && shown_target.ends_with("END"));
        assert!(shown_target.contains('…'));
    }

    // -------------------------------------------------------------- hover

    fn term(cols: u16, rows: u16, bytes: &str) -> Terminal {
        let mut t = Terminal::new(Config {
            size: Size::new(cols, rows),
            ..Config::default()
        });
        t.advance(bytes.as_bytes());
        t
    }

    fn rows(t: &Terminal) -> Vec<RowRef<'_>> {
        (0..t.size().rows)
            .filter_map(|r| t.grid().active_row(r))
            .collect()
    }

    #[test]
    fn hover_detected_url_on_one_row() {
        let t = term(40, 3, "see https://example.com/x. ok");
        let rs = rows(&t);
        let l = link_at(&t, &rs, 0, 10, true).unwrap();
        assert_eq!(l.source, LinkSource::Detected);
        assert_eq!(l.target, "https://example.com/x");
        assert_eq!(l.visible_text, l.target);
        assert_eq!(
            l.runs,
            [LinkRun {
                row: 0,
                start: 4,
                end: 25
            }]
        );
        // Off the URL, or detection off: nothing.
        assert_eq!(link_at(&t, &rs, 0, 2, true), None);
        assert_eq!(link_at(&t, &rs, 0, 25, true), None);
        assert_eq!(link_at(&t, &rs, 0, 10, false), None);
        assert_eq!(link_at(&t, &rs, 9, 0, true), None);
        assert_eq!(link_at(&t, &rs, 0, 99, true), None);
        let d = detect_in_row(&rs[0]);
        assert_eq!(
            d,
            [DetectedUrl {
                start: 4,
                end: 25,
                url: "https://example.com/x".into()
            }]
        );
    }

    #[test]
    fn hover_detected_url_across_a_soft_wrap() {
        // 10 columns: the URL wraps onto the second row.
        let t = term(10, 3, "a https://ex.io/abc d");
        let rs = rows(&t);
        assert!(rs[0].wrapped());
        for (row, col) in [(0, 5), (1, 2)] {
            let l = link_at(&t, &rs, row, col, true).unwrap();
            assert_eq!(l.target, "https://ex.io/abc");
            assert_eq!(
                l.runs,
                [
                    LinkRun {
                        row: 0,
                        start: 2,
                        end: 10
                    },
                    LinkRun {
                        row: 1,
                        start: 0,
                        end: 9
                    }
                ]
            );
        }
        // A hard line break ends the line: no URL across it.
        let t = term(30, 3, "https://ex.io/ab\r\ncd");
        let rs = rows(&t);
        assert_eq!(
            link_at(&t, &rs, 0, 3, true).unwrap().target,
            "https://ex.io/ab"
        );
        assert_eq!(link_at(&t, &rs, 1, 0, true), None);
    }

    #[test]
    fn hover_detected_url_with_wide_characters() {
        let t = term(40, 2, "見て https://例え.jp/パス を");
        let rs = rows(&t);
        // 見て = cols 0..4, space 4, URL starts at col 5.
        let l = link_at(&t, &rs, 0, 5, true).unwrap();
        assert_eq!(l.target, "https://例え.jp/パス");
        // 8 ASCII + 例え (4) + .jp/ (4) + パス (4) = 20 columns.
        assert_eq!(
            l.runs,
            [LinkRun {
                row: 0,
                start: 5,
                end: 25
            }]
        );
        // The second column of a wide character hovers it too.
        assert_eq!(
            link_at(&t, &rs, 0, 24, true).map(|l| l.target),
            Some(l.target.clone())
        );
        assert_eq!(link_at(&t, &rs, 0, 25, true), None);
    }

    #[test]
    fn hover_osc8_link() {
        let t = term(
            20,
            3,
            "x \x1b]8;id=a;https://example.com/\x1b\\link\x1b]8;;\x1b\\ y\r\n\
             \x1b]8;id=a;https://example.com/\x1b\\again\x1b]8;;\x1b\\",
        );
        let rs = rows(&t);
        let l = link_at(&t, &rs, 0, 3, false).unwrap();
        assert!(matches!(l.source, LinkSource::Osc8(_)));
        assert_eq!(l.target, "https://example.com/");
        assert_eq!(l.visible_text, "link");
        assert_eq!(
            l.runs,
            [
                LinkRun {
                    row: 0,
                    start: 2,
                    end: 6
                },
                LinkRun {
                    row: 1,
                    start: 0,
                    end: 5
                }
            ]
        );
        // OSC 8 wins over detection; plain cells are not links.
        assert_eq!(link_at(&t, &rs, 0, 0, true), None);
        assert_eq!(
            decide(&l.target, &l.visible_text, NonWeb),
            OpenDecision::Open(l.target.clone())
        );
    }

    #[test]
    fn hover_osc8_spoof_is_caught() {
        let t = term(
            40,
            2,
            "\x1b]8;;https://evil.example/\x1b\\https://bank.example/\x1b]8;;\x1b\\",
        );
        let rs = rows(&t);
        let l = link_at(&t, &rs, 0, 5, true).unwrap();
        assert_eq!(l.visible_text, "https://bank.example/");
        assert_eq!(kind(&decide(&l.target, &l.visible_text, Never)), "ask");
    }

    #[test]
    fn hover_osc8_across_wrap_and_wide() {
        let t = term(6, 3, "\x1b]8;;https://a.io/\x1b\\ab日本cd\x1b]8;;\x1b\\");
        let rs = rows(&t);
        let l = link_at(&t, &rs, 1, 1, false).unwrap();
        assert_eq!(l.visible_text, "ab日本cd");
        let l2 = link_at(&t, &rs, 0, 3, false).unwrap();
        assert_eq!(l2.visible_text, "ab日本cd");
    }

    #[test]
    fn hover_state_and_pointer() {
        let t = term(40, 1, "https://a.io");
        let rs = rows(&t);
        let mut h = LinkHover::default();
        assert!(h.set(link_at(&t, &rs, 0, 1, true)));
        assert!(!h.set(link_at(&t, &rs, 0, 2, true)));
        assert!(h.link().is_some());
        assert!(h.set(None));
        assert!(!h.set(None));

        use LinkModifier as M;
        let (ctrl, shift, none) = (Modifiers::CTRL, Modifiers::SHIFT, Modifiers::NONE);
        assert!(modifier_held(M::Ctrl, ctrl, false));
        assert!(modifier_held(M::Ctrl, ctrl | shift, true));
        assert!(!modifier_held(M::Ctrl, shift, false));
        assert!(modifier_held(M::Shift, shift, false));
        assert!(modifier_held(M::Alt, Modifiers::ALT, false));
        assert!(modifier_held(M::None, none, false));
        assert!(!modifier_held(M::None, none, true));
        assert!(modifier_held(M::None, ctrl, true));

        assert_eq!(
            pointer_shape(true, true, PointerShape::Text),
            PointerShape::Link
        );
        assert_eq!(
            pointer_shape(true, true, PointerShape::Default),
            PointerShape::Link
        );
        assert_eq!(
            pointer_shape(true, false, PointerShape::Text),
            PointerShape::Text
        );
        assert_eq!(
            pointer_shape(false, true, PointerShape::Default),
            PointerShape::Default
        );
        assert_eq!(
            pointer_shape(true, true, PointerShape::Hidden),
            PointerShape::Hidden
        );
    }
}
