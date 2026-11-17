//! Every channel kind against a loopback fake of its service's API
//! (remote-sessions spec 14.2, WP-CHAN). Each fake is written from the
//! same public document the kind's module cites, not from the plugin's
//! code: it checks the method, path, headers and body fields that
//! document requires and answers as it describes (success and the
//! documented errors). These shapes are Unverified against the live
//! services (no network here); the fakes pin what the plugin sends.

mod support;

use hermitty_plugin_notify_channels::http::Secret;
use hermitty_plugin_notify_channels::sign;
use hermitty_plugin_notify_channels::{Delivery, deliver, validate};
use serde_json::json;
use support::{Answer, Fake, HOSTILE, Loopback, Seen, no_plain_links};

const EVENT: &str = "01JD3K7Q8W2N5X0V6B9C4M1R7T";
const NOW: u64 = 1_763_388_187;

fn delivery(kind: &str, options: serde_json::Value, secret: Option<&str>) -> Delivery {
    Delivery {
        event_id: EVENT.into(),
        channel: "ops".into(),
        kind: kind.into(),
        options_json: options.to_string(),
        secret: secret.map(Secret::new),
        text: HOSTILE.into(),
        envelope_json: format!(r#"{{"v":1,"id":"{EVENT}","type":"osc.notify"}}"#),
        attempt: 1,
    }
}

fn bearer(s: &Seen) -> Option<&str> {
    s.header("Authorization")?.strip_prefix("Bearer ")
}

// ---------------------------------------------------------------- ntfy

/// ntfy, "Publish as JSON": POST / with `topic` and `message`; bad or
/// missing token on a protected topic: 401/403 with `error`.
fn ntfy_fake(token: &'static str) -> Fake {
    Fake::start(move |s| {
        if bearer(s) != Some(token) {
            return Answer::json(
                403,
                json!({"code": 40301, "http": 403, "error": "forbidden"}),
            );
        }
        let j = s.json();
        let topic = j["topic"].as_str().unwrap_or("");
        let ok = s.method == "POST"
            && s.target == "/"
            && s.header("Content-Type") == Some("application/json")
            && !topic.is_empty()
            && j["message"].is_string()
            && j.get("markdown").is_none()
            && j.get("priority")
                .is_none_or(|p| (1..=5).contains(&p.as_i64().unwrap_or(0)));
        if !ok {
            return Answer::json(
                400,
                json!({"code": 40001, "http": 400, "error": "bad request"}),
            );
        }
        Answer::json(
            200,
            json!({"id": "sPs71M8A2T", "time": NOW, "event": "message", "topic": topic,
                   "message": j["message"]}),
        )
    })
}

#[test]
fn ntfy_publishes_json_with_a_bearer_token() {
    let fake = ntfy_fake("tk_abcdefghijklmnopqrstuvwxyz123");
    let mut net = Loopback::default().route("https://ntfy.example.org:8443", &fake);
    let d = delivery(
        "ntfy",
        json!({"server": "https://ntfy.example.org:8443", "topic": "alerts_1", "priority": 4}),
        Some("tk_abcdefghijklmnopqrstuvwxyz123"),
    );
    let ok = deliver(&d, NOW, &mut net).unwrap();
    assert_eq!(ok.receipt.as_deref(), Some("sPs71M8A2T"));
    let s = fake.only();
    let j = s.json();
    assert_eq!(j["topic"], "alerts_1");
    assert_eq!(j["priority"], 4);
    assert_eq!(j["title"], "osc.notify · deploy/make release · prod1");
    let msg = j["message"].as_str().unwrap();
    no_plain_links(msg);
    assert!(!msg.contains('\u{1b}') && !msg.contains('\u{202e}') && !msg.contains('\u{7}'));
    assert_eq!(s.header("Host"), Some("ntfy.example.org"));
}

#[test]
fn ntfy_defaults_to_ntfy_sh_and_maps_errors() {
    let fake = ntfy_fake("right-token");
    let mut net = Loopback::default().route("https://ntfy.sh", &fake);
    let d = delivery("ntfy", json!({"topic": "t"}), Some("wrong-token"));
    let e = deliver(&d, NOW, &mut net).unwrap_err();
    assert!(!e.retryable, "{e:?}");
    assert!(
        e.message.contains("403") && e.message.contains("forbidden"),
        "{e:?}"
    );
    assert!(!e.message.contains("wrong-token"));
    assert_eq!(net.urls, ["https://ntfy.sh/"]);
}

// ---------------------------------------------------------------- Gotify

/// Gotify, "Push messages" and `createMessage`: POST /message,
/// `X-Gotify-Key`, JSON `message` required; 401 without a valid token.
fn gotify_fake() -> Fake {
    Fake::start(|s| {
        if s.header("X-Gotify-Key") != Some("AbCdEf.123") {
            return Answer::json(
                401,
                json!({"error": "Unauthorized", "errorCode": 401,
                       "errorDescription": "you need to provide a valid access token or user credentials to access this api"}),
            );
        }
        let j = s.json();
        if s.method != "POST" || s.target != "/gotify/message" || !j["message"].is_string() {
            return Answer::json(
                400,
                json!({"error": "Bad Request", "errorCode": 400,
                                            "errorDescription": "Field 'message' is required"}),
            );
        }
        assert_eq!(j["extras"]["client::display"]["contentType"], "text/plain");
        Answer::json(
            200,
            json!({"id": 25, "appid": 5, "message": j["message"],
                                 "title": j["title"], "priority": j["priority"],
                                 "date": "2026-11-17T10:00:00Z"}),
        )
    })
}

#[test]
fn gotify_posts_a_plain_text_message() {
    let fake = gotify_fake();
    let mut net = Loopback::default().route("https://push.example.net", &fake);
    let opts = json!({"server": "https://push.example.net/gotify/", "priority": 8});
    let ok = deliver(
        &delivery("gotify", opts.clone(), Some("AbCdEf.123")),
        NOW,
        &mut net,
    )
    .unwrap();
    assert_eq!(ok.receipt.as_deref(), Some("25"));
    let j = fake.only().json();
    assert_eq!(j["priority"], 8);
    no_plain_links(j["message"].as_str().unwrap());
    let e = deliver(&delivery("gotify", opts, Some("bad")), NOW, &mut net).unwrap_err();
    assert!(!e.retryable && e.message.contains("401"), "{e:?}");
    let e = deliver(
        &delivery(
            "gotify",
            json!({"server": "https://push.example.net"}),
            None,
        ),
        NOW,
        &mut net,
    )
    .unwrap_err();
    assert!(!e.retryable && e.message.contains("secret"), "{e:?}");
}

// ---------------------------------------------------------------- Pushover

const PO_TOKEN: &str = "azGDORePK8gMaC0QOYAMyEEuzJnyUi";
const PO_USER: &str = "uQiRzpo4DXghDmr9QzzfQu27cmVRsG";

fn form(body: &str) -> Vec<(String, String)> {
    let dec = |s: &str| {
        let s = s.replace('+', " ");
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    };
    body.split('&')
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap();
            (dec(k), dec(v))
        })
        .collect()
}

/// Pushover Message API: POST /1/messages.json, form fields `token`,
/// `user`, `message` (≤ 1024 characters), `title` (≤ 250); answers
/// `{"status":1,"request":...}` or 400 with `errors`.
fn pushover_fake() -> Fake {
    Fake::start(|s| {
        let f = form(&s.text());
        let get = |k: &str| f.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        let mut errors = Vec::new();
        if s.method != "POST"
            || s.target != "/1/messages.json"
            || s.header("Content-Type") != Some("application/x-www-form-urlencoded")
        {
            errors.push("bad request shape".to_owned());
        }
        if get("token").as_deref() != Some(PO_TOKEN) {
            errors.push("application token is invalid".into());
        }
        if get("user").as_deref() != Some(PO_USER) {
            errors
                .push("user identifier is not a valid user, group, or subscribed user key".into());
        }
        match get("message") {
            Some(m) if !m.is_empty() && m.chars().count() <= 1024 => {}
            _ => errors.push("message cannot be blank".into()),
        }
        if get("title").is_some_and(|t| t.chars().count() > 250) {
            errors.push("title is too long".into());
        }
        if get("html").is_some() {
            errors.push("html must not be sent".into());
        }
        if errors.is_empty() {
            Answer::json(
                200,
                json!({"status": 1, "request": "647d2300-702c-4b38-8b2f-d56326ae460b"}),
            )
        } else {
            Answer::json(
                400,
                json!({"status": 0, "errors": errors,
                                     "request": "5042853c-402d-4a18-abcb-168734a801de"}),
            )
        }
    })
}

#[test]
fn pushover_posts_a_form() {
    let fake = pushover_fake();
    let mut net = Loopback::default().route("https://api.pushover.net", &fake);
    let mut d = delivery(
        "pushover",
        json!({"user": PO_USER, "priority": -1}),
        Some(PO_TOKEN),
    );
    d.text = format!("{HOSTILE}{}", "long ".repeat(400));
    let ok = deliver(&d, NOW, &mut net).unwrap();
    assert_eq!(
        ok.receipt.as_deref(),
        Some("647d2300-702c-4b38-8b2f-d56326ae460b")
    );
    let f = form(&fake.only().text());
    assert!(f.contains(&("priority".into(), "-1".into())));
    let msg = &f.iter().find(|(k, _)| k == "message").unwrap().1;
    no_plain_links(msg);
    let wrong = delivery(
        "pushover",
        json!({"user": PO_USER}),
        Some("bzGDORePK8gMaC0QOYAMyEEuzJnyUi"),
    );
    let e = deliver(&wrong, NOW, &mut net).unwrap_err();
    assert!(
        !e.retryable && e.message.contains("application token is invalid"),
        "{e:?}"
    );
    assert!(!e.message.contains("bzGDORePK8gMaC0QOYAMyEEuzJnyUi"));
    assert!(validate("pushover", r#"{"user":"short"}"#).is_err());
    assert!(
        validate(
            "pushover",
            &json!({"user": PO_USER, "priority": 2}).to_string()
        )
        .is_err()
    );
}

// ---------------------------------------------------------------- Matrix

/// Matrix client-server API: PUT
/// /_matrix/client/v3/rooms/{roomId}/send/m.room.message/{txnId}; a
/// repeated txnId returns the first event id; 429 M_LIMIT_EXCEEDED.
fn matrix_fake(limit_first: bool) -> Fake {
    let txns = std::sync::Mutex::new(Vec::<String>::new());
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Fake::start(move |s| {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 && limit_first {
            return Answer::json(
                429,
                json!({"errcode": "M_LIMIT_EXCEEDED",
                                            "error": "Too many requests", "retry_after_ms": 2000}),
            );
        }
        if bearer(s) != Some("syt_YWxpY2U_abcdefghij_0123") {
            return Answer::json(
                401,
                json!({"errcode": "M_UNKNOWN_TOKEN",
                                            "error": "Invalid access token passed."}),
            );
        }
        let rest = s
            .target
            .strip_prefix(
                "/_matrix/client/v3/rooms/%21room%3Amatrix.example.org/send/m.room.message/",
            )
            .unwrap_or("");
        let j = s.json();
        if s.method != "PUT"
            || rest.is_empty()
            || rest.contains('/')
            || !j["body"].is_string()
            || !j["msgtype"].is_string()
        {
            return Answer::json(400, json!({"errcode": "M_UNRECOGNIZED", "error": "bad"}));
        }
        let mut t = txns.lock().unwrap();
        let n = t.iter().position(|x| x == rest).unwrap_or_else(|| {
            t.push(rest.to_owned());
            t.len() - 1
        });
        Answer::json(
            200,
            json!({"event_id": format!("$event{n}:matrix.example.org")}),
        )
    })
}

#[test]
fn matrix_sends_an_idempotent_notice() {
    let fake = matrix_fake(false);
    let mut net = Loopback::default().route("https://matrix.example.org", &fake);
    let opts =
        json!({"homeserver": "https://matrix.example.org", "room": "!room:matrix.example.org"});
    let d = delivery("matrix", opts.clone(), Some("syt_YWxpY2U_abcdefghij_0123"));
    let a = deliver(&d, NOW, &mut net).unwrap();
    let mut retry = d.clone();
    retry.attempt = 2;
    let b = deliver(&retry, NOW, &mut net).unwrap();
    assert_eq!(a, b, "a retry reuses the transaction id");
    assert_eq!(a.receipt.as_deref(), Some("$event0:matrix.example.org"));
    let seen = fake.seen();
    assert_eq!(seen[0].target, seen[1].target);
    let j = seen[0].json();
    assert_eq!(j["msgtype"], "m.notice");
    assert_eq!(j["format"], "org.matrix.custom.html");
    let html = j["formatted_body"].as_str().unwrap();
    assert!(html.starts_with("<pre><code>") && html.ends_with("</code></pre>"));
    assert!(!html.contains("<script>") && html.contains("&lt;script&gt;"));
    no_plain_links(j["body"].as_str().unwrap());
    // Another channel: another transaction.
    let mut other = d.clone();
    other.channel = "ops2".into();
    let c = deliver(&other, NOW, &mut net).unwrap();
    assert_eq!(c.receipt.as_deref(), Some("$event1:matrix.example.org"));
    assert!(
        validate(
            "matrix",
            &json!({"homeserver": "https://m", "room": "#alias:m"}).to_string()
        )
        .is_err()
    );
}

#[test]
fn matrix_rate_limit_is_retried() {
    let fake = matrix_fake(true);
    let mut net = Loopback::default().route("https://matrix.example.org", &fake);
    let opts =
        json!({"homeserver": "https://matrix.example.org", "room": "!room:matrix.example.org"});
    let e = deliver(
        &delivery("matrix", opts.clone(), Some("syt_YWxpY2U_abcdefghij_0123")),
        NOW,
        &mut net,
    )
    .unwrap_err();
    assert!(
        e.retryable && e.message.contains("M_LIMIT_EXCEEDED"),
        "{e:?}"
    );
    let e = deliver(&delivery("matrix", opts, Some("syt_wrong")), NOW, &mut net).unwrap_err();
    assert!(
        !e.retryable && e.message.contains("M_UNKNOWN_TOKEN"),
        "{e:?}"
    );
}

// ---------------------------------------------------------------- Discord

const DISCORD_HOOK: &str =
    "https://discord.com/api/webhooks/1234567890123456789/AbC_dEf-123456789abcdefABCDEF";

/// Discord, "Execute Webhook": POST /api/webhooks/{id}/{token}?wait=true
/// with `content` ≤ 2000 characters; the message object comes back.
fn discord_fake() -> Fake {
    Fake::start(|s| {
        if s.target != "/api/webhooks/1234567890123456789/AbC_dEf-123456789abcdefABCDEF?wait=true" {
            return Answer::json(
                401,
                json!({"message": "Invalid Webhook Token", "code": 50027}),
            );
        }
        let j = s.json();
        let content = j["content"].as_str().unwrap_or("");
        if s.method != "POST" || content.is_empty() || content.chars().count() > 2000 {
            return Answer::json(400, json!({"message": "Invalid Form Body", "code": 50035}));
        }
        Answer::json(
            200,
            json!({"id": "1310000000000000001", "type": 0,
                                 "content": content, "channel_id": "1"}),
        )
    })
}

#[test]
fn discord_executes_the_webhook_in_a_code_block() {
    let fake = discord_fake();
    let mut net = Loopback::default().route("https://discord.com", &fake);
    let ok = deliver(
        &delivery("discord", json!({}), Some(DISCORD_HOOK)),
        NOW,
        &mut net,
    )
    .unwrap();
    assert_eq!(ok.receipt.as_deref(), Some("1310000000000000001"));
    let j = fake.only().json();
    assert_eq!(j["allowed_mentions"], json!({"parse": []}));
    assert_eq!(j["flags"], 4);
    let c = j["content"].as_str().unwrap();
    assert!(c.starts_with("```\n") && c.ends_with("\n```"));
    assert_eq!(c.matches("```").count(), 2, "{c}");
    let e = deliver(
        &delivery(
            "discord",
            json!({}),
            Some("https://evil.example/api/webhooks/1/x"),
        ),
        NOW,
        &mut net,
    )
    .unwrap_err();
    assert!(!e.retryable && !e.message.contains("evil"), "{e:?}");
}

// ---------------------------------------------------------------- Slack

const SLACK_HOOK: &str =
    "https://hooks.slack.com/services/T00000000/B00000000/placeholder";

/// Slack incoming webhooks: POST the JSON `text`; `ok`, or 4xx with a code.
fn slack_fake() -> Fake {
    Fake::start(|s| {
        if s.target != "/services/T00000000/B00000000/placeholder" {
            return Answer::text(403, "invalid_token");
        }
        let j = s.json();
        if s.method != "POST" || !j["text"].is_string() {
            return Answer::text(400, "invalid_payload");
        }
        Answer::text(200, "ok")
    })
}

#[test]
fn slack_posts_escaped_mrkdwn() {
    let fake = slack_fake();
    let mut net = Loopback::default().route("https://hooks.slack.com", &fake);
    let ok = deliver(
        &delivery("slack", json!({}), Some(SLACK_HOOK)),
        NOW,
        &mut net,
    )
    .unwrap();
    assert_eq!(ok.receipt, None);
    let j = fake.only().json();
    let t = j["text"].as_str().unwrap();
    assert!(!t.contains('<') && !t.contains('>'), "{t}");
    assert!(t.contains("&lt;!channel&gt;"));
    assert_eq!(t.matches("```").count(), 2);
    assert_eq!(j["unfurl_links"], false);
    let bad = "https://hooks.slack.com/services/T00000000/B00000000/YYYY";
    let e = deliver(&delivery("slack", json!({}), Some(bad)), NOW, &mut net).unwrap_err();
    assert!(!e.retryable && e.message.contains("invalid_token"), "{e:?}");
    assert!(!e.message.contains("YYYY"));
}

// ---------------------------------------------------------------- Telegram

const BOT: &str = "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";

/// Bot API sendMessage: POST /bot<token>/sendMessage; `{"ok":true,
/// "result":{...}}`; errors `{"ok":false,"error_code","description"}`,
/// flood control 429 with `parameters.retry_after`.
fn telegram_fake() -> Fake {
    Fake::start(|s| {
        let Some(rest) = s.target.strip_prefix(&format!("/bot{BOT}/")) else {
            return Answer::json(
                401,
                json!({"ok": false, "error_code": 401,
                                            "description": "Unauthorized"}),
            );
        };
        let j = s.json();
        if rest != "sendMessage" || s.method != "POST" {
            return Answer::json(
                404,
                json!({"ok": false, "error_code": 404, "description": "Not Found"}),
            );
        }
        if j["chat_id"] == json!(-1) {
            return Answer::json(
                429,
                json!({"ok": false, "error_code": 429,
                "description": "Too Many Requests: retry after 5", "parameters": {"retry_after": 5}}),
            );
        }
        if j["parse_mode"] != "HTML" || j["text"].as_str().is_none_or(|t| t.is_empty()) {
            return Answer::json(
                400,
                json!({"ok": false, "error_code": 400,
                "description": "Bad Request: message text is empty"}),
            );
        }
        Answer::json(
            200,
            json!({"ok": true, "result": {"message_id": 4242,
            "chat": {"id": j["chat_id"]}, "date": NOW, "text": "x"}}),
        )
    })
}

#[test]
fn telegram_sends_html_pre() {
    let fake = telegram_fake();
    let mut net = Loopback::default().route("https://api.telegram.org", &fake);
    let ok = deliver(
        &delivery("telegram", json!({"chat_id": "@ops_alerts"}), Some(BOT)),
        NOW,
        &mut net,
    )
    .unwrap();
    assert_eq!(ok.receipt.as_deref(), Some("4242"));
    let j = fake.only().json();
    assert_eq!(j["chat_id"], "@ops_alerts");
    assert_eq!(j["link_preview_options"]["is_disabled"], true);
    let t = j["text"].as_str().unwrap();
    assert!(t.starts_with("<pre>") && t.ends_with("</pre>"));
    assert_eq!(t.matches('<').count(), 2, "only the <pre> tags: {t}");
    let e = deliver(
        &delivery("telegram", json!({"chat_id": -1}), Some(BOT)),
        NOW,
        &mut net,
    )
    .unwrap_err();
    assert!(e.retryable && e.message.contains("429"), "{e:?}");
    let other = "987654321:BBHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
    let e = deliver(
        &delivery("telegram", json!({"chat_id": 5}), Some(other)),
        NOW,
        &mut net,
    )
    .unwrap_err();
    assert!(!e.retryable && !e.message.contains(other), "{e:?}");
    assert!(validate("telegram", r#"{"chat_id":"ops"}"#).is_err());
}

// ---------------------------------------------------------------- webhook

#[test]
fn webhook_posts_the_signed_envelope() {
    let key = "whsec_0123456789abcdef";
    let fake = Fake::start(move |s| {
        let ok = sign::verify(
            key.as_bytes(),
            s.header(&sign::timestamp_header()).unwrap_or(""),
            s.header(&sign::signature_header()).unwrap_or(""),
            &s.body,
            NOW + 10,
            300,
        );
        if ok {
            Answer::text(204, "")
        } else {
            Answer::text(401, "bad signature")
        }
    });
    let mut net = Loopback::default().route("http://127.0.0.1:9", &fake);
    let opts = json!({"url": "http://127.0.0.1:9/hooks/term?src=x"});
    let d = delivery("webhook", opts.clone(), Some(key));
    assert_eq!(deliver(&d, NOW, &mut net).unwrap().receipt, None);
    let s = fake.only();
    assert_eq!(s.target, "/hooks/term?src=x");
    assert_eq!(
        s.body,
        d.envelope_json.as_bytes(),
        "the envelope, unchanged"
    );
    assert_eq!(s.header("Content-Type"), Some("application/json"));
    assert_eq!(
        s.header(&sign::timestamp_header()),
        Some(NOW.to_string().as_str())
    );
    // A stale timestamp (the receiver's clock is 10 min ahead) fails.
    let e = deliver(&d, NOW - 600, &mut net).unwrap_err();
    assert!(!e.retryable && e.message.contains("401"), "{e:?}");
    // A key that is too short is refused before sending.
    let e = deliver(&delivery("webhook", opts, Some("short")), NOW, &mut net).unwrap_err();
    assert!(!e.retryable && e.message.contains("16 bytes"), "{e:?}");
    assert_eq!(fake.seen().len(), 2);
}

#[test]
fn server_errors_are_retried_and_network_errors_too() {
    let fake = Fake::start(|_| Answer::text(503, "<html>down</html>"));
    let mut net = Loopback::default().route("https://hooks.example.com", &fake);
    let d = delivery(
        "webhook",
        json!({"url": "https://hooks.example.com/x"}),
        Some("0123456789abcdef"),
    );
    let e = deliver(&d, NOW, &mut net).unwrap_err();
    assert!(e.retryable && e.message.contains("503"), "{e:?}");
    // No route: the broker's refusal is not retried and names no URL.
    let mut nowhere = Loopback::default();
    let e = deliver(
        &delivery("ntfy", json!({"topic": "t"}), None),
        NOW,
        &mut nowhere,
    )
    .unwrap_err();
    assert!(!e.retryable, "{e:?}");
}
