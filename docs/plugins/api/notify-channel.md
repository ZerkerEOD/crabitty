# `notify-channel`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/notify-channel@1.0.0-draft.1`.

Notification channel kinds a plugin provides (remote-sessions spec 14),
such as `ntfy`, `slack` or `webhook`. A user configures channels of these kinds
under `[[notify.channel]]`; deliveries run in the plugin with its grants
(`net:<pattern>` for HTTPS, `net.connect:<host>:<port>` for services).
Only kinds the manifest declares (`[[channel_kind]]`) are routed here.
Optional export: the SDKs provide defaults that refuse.

| SDK | Where |
|---|---|
| Rust | - |
| Go | - |

## Types

### `delivery`

```wit
/// One delivery of one event to one configured channel.
record delivery {
    /// The event's id (ULID): the same on every retry, so receivers can
    /// deduplicate.
    event-id: string,
    /// The configured channel's name (`[[notify.channel]] name`).
    channel: string,
    /// Its kind (one of the manifest's `[[channel_kind]]` ids).
    kind: string,
    /// `[notify.channel.options]` as a JSON object (validated by
    /// `validate` before).
    options-json: string,
    /// The secret the channel names (`secret = "..."`), resolved by the
    /// core from the secret store; `none` when the channel names none.
    /// Never log it.
    secret: option<string>,
    /// The rendered text per the channel's template (`short`, `full`;
    /// for `json` the envelope). Contains untrusted text: never render
    /// it as markup.
    text: string,
    /// The spec 12.1 envelope as JSON.
    envelope-json: string,
    /// 1 for the first attempt.
    attempt: u32,
}
```

### `delivered`

```wit
/// A successful delivery.
record delivered {
    /// What the service returned to identify the message, for the
    /// event log (at most 256 bytes), if anything.
    receipt: option<string>,
}
```

### `delivery-error`

```wit
/// A failed delivery.
record delivery-error {
    /// The core retries with backoff (up to 24 hours) when true.
    retryable: bool,
    /// For the event log (at most 1 KiB; never the secret).
    message: string,
}
```

## Functions

### `validate`

```wit
validate: func(kind: string, options-json: string) -> result<_, string>;
```

Checks a channel's options for one of the plugin's kinds before it
is used (config load, the settings screen). An error names what is
wrong.

### `deliver`

```wit
deliver: func(delivery: delivery) -> result<delivered, delivery-error>;
```

Delivers one event. Bounded by the host's call deadline (10 s).

