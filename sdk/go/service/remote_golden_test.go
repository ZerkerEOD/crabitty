package service

import (
	"bytes"
	"errors"
	"reflect"
	"testing"
)

// The API 1.1 fixtures (WIRE.md 5.5): the Go encoder produces the Rust
// crate's bytes, and the decoders and handlers read them back.

func req(name string, f func(e *Encoder)) []byte { return RequestPayload(name, enc(f)) }

func ret(f func(e *Encoder)) []byte { return Returned(enc(f)).Payload() }

func paneInfo() PaneInfo {
	return PaneInfo{ID: 31, Tab: 12, Window: 7, Title: "make", Cwd: ptr("/srv/app"), Foreground: ptr("claude"),
		Rows: 40, Cols: 120, Focused: true, Integrated: true}
}

func deniedErr(c string) func(e *Encoder) {
	return func(e *Encoder) { e.Err(); (&Error{Kind: KindDenied, Message: c}).Encode(e) }
}

func remoteFixtures() map[string][]byte {
	terminalEvents := []TerminalEvent{
		{Kind: EventCommandStarted, Pane: 31, Tab: 12, Window: 7, CommandLine: ptr("make release"), Cwd: ptr("/srv/app"), Time: 1700000000000},
		{Kind: EventRecordingResized, Pane: 31, OffsetMs: 1500, Rows: 40, Cols: 120},
		{Kind: EventLost, Kinds: 4, Kinds2: KindCommandStarted, Count: 3, Reason: 0},
		{Kind: EventCapabilitySummary, Uses: []CapabilityUse{{Plugin: "dev.example.x", Capability: "scrollback.read", Used: 4, Denied: 1, First: 1700000000000, Last: 1700000005000}}},
	}
	return map[string][]byte{
		"request-net-connect":         req(NameNetConnect, func(e *Encoder) { e.String("smtp.example.com"); e.U16(587) }),
		"response-net-connect-denied": ret(deniedErr("net.connect")),
		"request-events2-subscribe": req(NameEvents2Subscribe, func(e *Encoder) {
			e.Strings([]string{"command.*", "plugin:dev.example.agents/*"})
		}),
		"response-events2-subscribe-denied": ret(deniedErr("events.read")),
		"request-events2-emit": req(NameEvents2Emit, func(e *Encoder) {
			e.String("waiting")
			e.String(`{"agent":"claude"}`)
		}),
		"response-events2-emit":     ret(func(e *Encoder) { e.Ok(); e.String("01JD3K7Q8W2N5X0V6B9C4M1R7T") }),
		"request-hooks-reply":       req(NameHooksReply, func(e *Encoder) { e.U64(9); e.ByteList([]byte("{}")) }),
		"response-hooks-reply-gone": ret(func(e *Encoder) { e.Err(); (&Error{Kind: KindGone}).Encode(e) }),
		"request-hooks-release":     req(NameHooksRelease, func(e *Encoder) { e.U64(9) }),
		"response-unit":             Returned(nil).Payload(),
		"request-channels-send":     req(NameChannelsSend, func(e *Encoder) { e.U64(5); e.ByteList([]byte("hi")) }),
		"response-channels-send-limited": ret(func(e *Encoder) {
			e.Err()
			(&Error{Kind: KindLimited}).Encode(e)
		}),
		"request-channels-close": req(NameChannelsClose, func(e *Encoder) { e.U64(5) }),
		"request-channels-open": req(NameChannelsOpen, func(e *Encoder) {
			e.U64(7)
			e.String("dev.example.agents")
			e.String("agents")
		}),
		"response-channels-open-unsupported": ret(func(e *Encoder) {
			e.Err()
			(&Error{Kind: KindUnsupported, Message: "in the session daemon"}).Encode(e)
		}),
		"request-sessions-list": req(NameSessionsList, func(*Encoder) {}),
		"response-sessions-list": ret(func(e *Encoder) {
			e.Ok()
			e.Len(1)
			s := SessionInfo{ID: 7, Name: "deploy", Host: "prod1", Created: 1700000000000, Panes: []uint64{31, 32}, Clients: 1}
			s.Encode(e)
		}),
		"request-sessions-pane-info2": req(NameSessionsPaneInfo2, func(e *Encoder) { e.U64(31) }),
		"response-sessions-pane-info2": ret(func(e *Encoder) {
			e.Ok()
			p := PaneDetails{Info: paneInfo(), Session: ptr(uint64(7)), Host: ptr("prod1"), Pid: ptr(uint32(4242))}
			p.Encode(e)
		}),
		"request-sessions-open-in-session": req(NameSessionsOpenIn, func(e *Encoder) {
			e.U64(7)
			e.Case(1)
			e.Strings([]string{"claude"})
			e.OptString(ptr("/srv/app"))
		}),
		"response-sessions-open-in-session":       ret(func(e *Encoder) { e.Ok(); e.U64(33) }),
		"request-terminal2-set-recording":         req(NameTerminal2SetRecord, func(e *Encoder) { e.U64(31); e.Bool(true) }),
		"response-terminal2-set-recording-denied": ret(deniedErr("terminal.record")),
		"request-terminal2-subscribe": req(NameTerminal2Subscribe, func(e *Encoder) {
			e.U8(uint8(KindCommandStarted | KindRecordingResized | KindDetailedLoss))
			e.Some()
			e.Len(1)
			e.U64(31)
		}),
		"response-ok": ret(func(e *Encoder) { e.Ok() }),
		"request-on-bus-events": req(NameOnBusEvents, func(e *Encoder) {
			e.Len(1)
			b := BusEvent{ID: "01JD3K7Q8W2N5X0V6B9C4M1R7T", Type: "bell", Time: 1700000000000, Origin: "daemon", EnvelopeJSON: "{}"}
			b.Encode(e)
			e.U64(2)
		}),
		"request-on-hook": req(NameOnHook, func(e *Encoder) {
			h := HookCall{ID: 9, Hook: "claude", Args: []string{"PermissionRequest"}, Payload: []byte("{}"), Pane: ptr(uint64(31)), Verified: true}
			h.Encode(e)
		}),
		"response-on-hook-done":    ret(func(e *Encoder) { r := HookReply{Kind: HookDone, Output: []byte("{}")}; r.Encode(e) }),
		"response-on-hook-pending": ret(func(e *Encoder) { r := HookReply{Kind: HookPending}; r.Encode(e) }),
		"response-on-hook-none":    ret(func(e *Encoder) { r := HookReply{}; r.Encode(e) }),
		"request-on-channel-opened": req(NameOnChannel, func(e *Encoder) {
			c := ChannelEvent{Kind: ChannelOpened, Chan: 5, Client: 3, ReadOnly: true, Name: "agents"}
			c.Encode(e)
		}),
		"request-on-channel-data": req(NameOnChannel, func(e *Encoder) {
			c := ChannelEvent{Kind: ChannelData, Chan: 5, Data: []byte("hi")}
			c.Encode(e)
		}),
		"request-on-channel-closed": req(NameOnChannel, func(e *Encoder) {
			c := ChannelEvent{Kind: ChannelClosed, Chan: 5, Reason: 4}
			c.Encode(e)
		}),
		"request-on-channel-peer": req(NameOnChannelPeer, func(e *Encoder) {
			e.U64(5)
			e.Bool(true)
		}),
		"request-notify-validate": req(NameNotifyValidate, func(e *Encoder) {
			e.String("ntfy")
			e.String(`{"topic":"ops"}`)
		}),
		"response-notify-validate-err": ret(func(e *Encoder) { e.Err(); e.String("topic: required") }),
		"request-notify-deliver": req(NameNotifyDeliver, func(e *Encoder) {
			d := delivery()
			d.Encode(e)
		}),
		"response-notify-deliver-ok":  ret(func(e *Encoder) { e.Ok(); e.OptString(ptr("m-1")) }),
		"response-notify-deliver-err": ret(func(e *Encoder) { e.Err(); e.Bool(true); e.String("HTTP 503") }),
		"request-on-terminal-events": req(NameOnTerminalEvents, func(e *Encoder) {
			e.Len(len(terminalEvents))
			for i := range terminalEvents {
				terminalEvents[i].Encode(e)
			}
		}),
	}
}

func delivery() Delivery {
	return Delivery{EventID: "01JD3K7Q8W2N5X0V6B9C4M1R7T", Channel: "ops", Kind: "ntfy", OptionsJSON: `{"topic":"ops"}`,
		Secret: ptr("s3"), Text: "bell · deploy/make · prod1", EnvelopeJSON: "{}", Attempt: 1}
}

func TestRemoteFixturesMatchTheEncoder(t *testing.T) {
	for name, want := range remoteFixtures() {
		if got := fixture(t, name); !bytes.Equal(got, want) {
			t.Errorf("%s: fixture %x, Go encoder %x", name, got, want)
		}
	}
	// The net-connect response frame carries the descriptor flag.
	var d FrameDecoder
	d.Push(fixture(t, "frame-response-net-connect"))
	f, err := d.Next()
	if err != nil || f == nil || f.Flags != FlagEnd|FlagHandle || f.Channel != 4 {
		t.Fatalf("frame-response-net-connect: %+v %v", f, err)
	}
}

func TestRemoteFixturesDecode(t *testing.T) {
	_, args, _ := ParseRequest(fixture(t, "request-on-terminal-events"))
	d := NewDecoder(args)
	n, _ := d.Len(1)
	var got []TerminalEvent
	for i := 0; i < n; i++ {
		ev, err := DecodeTerminalEvent(d)
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, ev)
	}
	if len(got) != 4 || got[1].OffsetMs != 1500 || got[3].Uses[0].Capability != "scrollback.read" || d.Finish() != nil {
		t.Errorf("terminal events %+v", got)
	}
	r, _ := ParseResponse(fixture(t, "response-sessions-pane-info2"))
	rd := NewDecoder(r.Value)
	rd.Result()
	p, err := DecodePaneDetails(rd)
	if err != nil || !reflect.DeepEqual(p.Info, paneInfo()) || *p.Pid != 4242 || rd.Finish() != nil {
		t.Errorf("pane details %+v %v", p, err)
	}
	// Unknown flag bits in a loss are refused.
	bad := enc(func(e *Encoder) { e.Case(2); e.U8(0); e.U8(0x10); e.U64(1); e.Case(0) })
	if _, err := DecodeTerminalEvent(NewDecoder(bad)); err == nil {
		t.Error("unknown kinds2 bit accepted")
	}
}

// The handlers answer with the fixtures' bytes.
func TestRemoteHandlers(t *testing.T) {
	h := Handlers{
		OnHook: func(_ *Conn, c HookCall) HookReply {
			if c.Hook != "claude" || !c.Verified || *c.Pane != 31 || c.Args[0] != "PermissionRequest" {
				t.Errorf("call %+v", c)
			}
			return HookReply{Kind: HookDone, Output: []byte("{}")}
		},
		ValidateChannel: func(_ *Conn, kind, options string) error {
			if kind != "ntfy" || options != `{"topic":"ops"}` {
				t.Errorf("validate %q %q", kind, options)
			}
			return errors.New("topic: required")
		},
		Deliver: func(_ *Conn, d Delivery) (*string, error) {
			if !reflect.DeepEqual(d, delivery()) {
				t.Errorf("delivery %+v", d)
			}
			if d.Attempt == 1 {
				return ptr("m-1"), nil
			}
			return nil, &DeliveryError{Retryable: true, Message: "HTTP 503"}
		},
	}
	call := func(fx string) []byte {
		name, args, err := ParseRequest(fixture(t, fx))
		if err != nil {
			t.Fatal(err)
		}
		return h.handle(nil, name, args).Payload()
	}
	for fx, want := range map[string]string{
		"request-on-hook":         "response-on-hook-done",
		"request-notify-validate": "response-notify-validate-err",
		"request-notify-deliver":  "response-notify-deliver-ok",
	} {
		if got := call(fx); !bytes.Equal(got, fixture(t, want)) {
			t.Errorf("%s: %x, want %s", fx, got, want)
		}
	}
	d := delivery()
	d.Attempt = 2
	h.Deliver = func(_ *Conn, _ Delivery) (*string, error) {
		return nil, &DeliveryError{Retryable: true, Message: "HTTP 503"}
	}
	if got := h.handle(nil, NameNotifyDeliver, enc(d.Encode)).Payload(); !bytes.Equal(got, fixture(t, "response-notify-deliver-err")) {
		t.Errorf("deliver err %x", got)
	}
	// Without a handler the export is not provided.
	var none Handlers
	if r := none.handle(nil, NameOnHook, nil); !r.Failed {
		t.Errorf("unset on-hook answered %+v", r)
	}
	var events []TerminalEvent
	h.OnTerminalEvents = func(_ *Conn, b []TerminalEvent) { events = b }
	if r := call("request-on-terminal-events"); !bytes.Equal(r, fixture(t, "response-unit")) || len(events) != 4 {
		t.Errorf("terminal events %x %d", r, len(events))
	}
	var chans []ChannelEvent
	h.OnChannel = func(_ *Conn, e ChannelEvent) { chans = append(chans, e) }
	for _, fx := range []string{"request-on-channel-opened", "request-on-channel-data", "request-on-channel-closed"} {
		call(fx)
	}
	if len(chans) != 3 || !chans[0].ReadOnly || string(chans[1].Data) != "hi" || chans[2].Reason != 4 {
		t.Errorf("channel events %+v", chans)
	}
	var bus []BusEvent
	var dropped uint64
	h.OnBusEvents = func(_ *Conn, b []BusEvent, n uint64) { bus, dropped = b, n }
	call("request-on-bus-events")
	if len(bus) != 1 || bus[0].Type != "bell" || dropped != 2 {
		t.Errorf("bus %+v %d", bus, dropped)
	}
}
