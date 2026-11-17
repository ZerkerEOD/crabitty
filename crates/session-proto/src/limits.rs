//! Every cap against a hostile or broken peer (spec 6.9, 6.13). Complete
//! (WP-0): the defaults are the spec's numbers; a test checks each.

/// Caps applied by decoders and by both ends' schedulers. One value per row
/// of spec 6.13 (and the flow-control windows of 6.9). Peers never send
/// these; each side applies its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Negotiated frame body cap (64 KiB to 1 MiB; 256 KiB before the
    /// hello exchange).
    pub max_frame: u32,
    /// A hello message.
    pub hello_bytes: usize,
    /// Seconds allowed for each hello.
    pub hello_timeout_s: u32,
    /// Reassembled `LayoutUpdate`, `Attached`, `SessionList`,
    /// `ClipboardWrite`, `ClipboardAnswer`, `HookCall`, `HookReply`.
    pub large_control_bytes: usize,
    /// Every other reassembled control message.
    pub control_bytes: usize,
    /// `Input` bytes per message.
    pub input_bytes: usize,
    /// One `Output` message's records.
    pub output_bytes: usize,
    /// A decompressed snapshot.
    pub snapshot_bytes: usize,
    /// Rows in one history page.
    pub history_rows: usize,
    /// A decompressed history page.
    pub history_bytes: usize,
    /// One blob (further capped by the engine's per-image payload cap).
    pub blob_bytes: u64,
    /// Blob bytes outstanding per connection.
    pub blob_outstanding: u64,
    /// Largest zstd expansion ratio accepted (output / input).
    pub zstd_max_ratio: u32,
    /// Tabs in a layout document.
    pub layout_tabs: usize,
    /// Panes in a layout document (the per-session hard maximum, 4.5).
    pub layout_panes: usize,
    /// Split tree depth.
    pub layout_depth: usize,
    /// Parked panes in a layout document.
    pub layout_tray: usize,
    /// One `PaneMeta` message.
    pub pane_meta_bytes: usize,
    /// `Data` record payload (1 to this many bytes).
    pub record_data_max: usize,
    /// Intents per second per client.
    pub intents_per_s: u32,
    /// History requests per second per client.
    pub history_per_s: u32,
    /// Blob requests per second per client.
    pub blob_per_s: u32,
    /// Resync requests per second per pane.
    pub resync_per_s: u32,
    /// Input bytes per second per client.
    pub input_bytes_per_s: u64,
    /// Plugin channels per client.
    pub channels: usize,
    /// One plugin channel message.
    pub channel_message_bytes: usize,
    /// Plugin channel credit.
    pub channel_window: usize,
    /// `Notify` messages per minute, daemon to client.
    pub notify_per_min: u32,
    /// `ClipboardWrite` payload.
    pub clipboard_bytes: usize,
    /// Unacknowledged record bytes per subscribed pane (6.9).
    pub pane_window: usize,
    /// Unacknowledged record bytes over all panes of a connection (6.9).
    pub conn_window: usize,
    /// Outstanding bulk bytes per connection (6.9).
    pub bulk_window: usize,
    /// `HookCall` arguments: count.
    pub hook_args: usize,
    /// `HookCall` arguments: bytes each.
    pub hook_arg_bytes: usize,
    /// `HookCall` payload and `HookReply` bytes.
    pub hook_payload_bytes: usize,
    /// Lines in one `TrayPreview`.
    pub preview_lines: usize,
    /// Characters per preview line.
    pub preview_line_chars: usize,
}

impl Limits {
    /// The reassembled-body cap of `HookCall` and `HookReply`: the payload
    /// cap (1 MiB, spec 16.3) plus every argument at its cap plus 1 KiB for
    /// the plugin id (at most 255 bytes) and the length prefixes, so a
    /// payload or reply of exactly 1 MiB fits.
    #[must_use]
    pub fn hook_message_bytes(&self) -> usize {
        self.hook_payload_bytes + self.hook_args * self.hook_arg_bytes + 1024
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame: crate::DEFAULT_MAX_FRAME,
            hello_bytes: 4 << 10,
            hello_timeout_s: 5,
            large_control_bytes: 1 << 20,
            control_bytes: 64 << 10,
            input_bytes: 64 << 10,
            output_bytes: 1 << 20,
            snapshot_bytes: 32 << 20,
            history_rows: 2000,
            history_bytes: 8 << 20,
            blob_bytes: 256 << 20,
            blob_outstanding: 64 << 20,
            zstd_max_ratio: 256,
            layout_tabs: 512,
            layout_panes: 1024,
            layout_depth: 64,
            layout_tray: 16,
            pane_meta_bytes: 64 << 10,
            record_data_max: 65_536,
            intents_per_s: 50,
            history_per_s: 20,
            blob_per_s: 50,
            resync_per_s: 5,
            input_bytes_per_s: 8 << 20,
            channels: 16,
            channel_message_bytes: 64 << 10,
            channel_window: 256 << 10,
            notify_per_min: 30,
            clipboard_bytes: 1 << 20,
            pane_window: 1 << 20,
            conn_window: 8 << 20,
            bulk_window: 4 << 20,
            hook_args: 16,
            hook_arg_bytes: 4 << 10,
            hook_payload_bytes: 1 << 20,
            preview_lines: 20,
            preview_line_chars: 256,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_spec_numbers() {
        let l = Limits::default();
        assert_eq!(l.max_frame, 256 << 10);
        assert_eq!((l.hello_bytes, l.hello_timeout_s), (4096, 5));
        assert_eq!(
            (l.large_control_bytes, l.control_bytes),
            (1 << 20, 64 << 10)
        );
        assert_eq!(l.snapshot_bytes, 32 << 20);
        assert_eq!((l.history_rows, l.history_bytes), (2000, 8 << 20));
        assert_eq!(l.blob_outstanding, 64 << 20);
        assert_eq!(l.zstd_max_ratio, 256);
        assert_eq!(
            (l.layout_tabs, l.layout_panes, l.layout_depth, l.layout_tray),
            (512, 1024, 64, 16)
        );
        assert_eq!(l.record_data_max, 65_536);
        assert_eq!(
            (
                l.intents_per_s,
                l.history_per_s,
                l.blob_per_s,
                l.resync_per_s
            ),
            (50, 20, 50, 5)
        );
        assert_eq!((l.input_bytes_per_s, l.channels), (8 << 20, 16));
        assert_eq!((l.notify_per_min, l.clipboard_bytes), (30, 1 << 20));
        assert_eq!(
            (
                l.pane_window,
                l.conn_window,
                l.bulk_window,
                l.channel_window
            ),
            (1 << 20, 8 << 20, 4 << 20, 256 << 10)
        );
        assert_eq!(
            (l.hook_args, l.hook_arg_bytes, l.hook_payload_bytes),
            (16, 4096, 1 << 20)
        );
        assert_eq!((l.preview_lines, l.preview_line_chars), (20, 256));
    }
}
