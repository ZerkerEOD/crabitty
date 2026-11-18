package service

import (
	"net"
	"os"
	"strconv"
)

// API 1.1 (remote sessions; WIRE.md 5.5): the function names, the types and
// the clients of the world service-ext. The encodings follow the WIT field
// and case order exactly and are pinned by the Rust crate's fixtures.

// Function names of API 1.1.
const (
	NameNetConnect               = "net-connect.connect"
	NameEvents2Subscribe         = "events2.subscribe"
	NameEvents2Emit              = "events2.emit"
	NameHooksReply               = "hooks.reply"
	NameHooksRelease             = "hooks.release"
	NameChannelsSend             = "channels.send"
	NameChannelsClose            = "channels.close"
	NameChannelsOpen             = "channels.open"
	NameSessionsList             = "sessions.list-sessions"
	NameSessionsPaneInfo2        = "sessions.pane-info2"
	NameSessionsOpenIn           = "sessions.open-in-session"
	NameTerminal2SetRecord       = "terminal2.set-recording"
	NameTerminal2Subscribe       = "terminal2.subscribe"
	NameOnBusEvents              = "events2-guest.on-bus-events"
	NameOnHook                   = "hooks-guest.on-hook"
	NameOnChannel                = "channels-guest.on-channel"
	NameOnChannelPeer            = "channels2-guest.on-channel-peer"
	NameNotifyValidate           = "notify-channel.validate"
	NameNotifyDeliver            = "notify-channel.deliver"
	NameOnTerminalEvents         = "terminal2-guest.on-terminal-events"
	terminal2KindsMask     uint8 = 0x0f
)

// BusEvent is events2-guest.bus-event.
type BusEvent struct {
	ID, Type     string
	Time         uint64
	Origin       string
	EnvelopeJSON string
}

// Encode appends the value.
func (b *BusEvent) Encode(e *Encoder) {
	e.String(b.ID)
	e.String(b.Type)
	e.U64(b.Time)
	e.String(b.Origin)
	e.String(b.EnvelopeJSON)
}

// DecodeBusEvent reads a bus-event.
func DecodeBusEvent(d *Decoder) (b BusEvent, err error) {
	if b.ID, err = d.String(); err != nil {
		return
	}
	if b.Type, err = d.String(); err != nil {
		return
	}
	if b.Time, err = d.U64(); err != nil {
		return
	}
	if b.Origin, err = d.String(); err != nil {
		return
	}
	b.EnvelopeJSON, err = d.String()
	return
}

// HookCall is hooks-guest.hook-call (untrusted: the hook program sent it).
type HookCall struct {
	ID       uint64
	Hook     string
	Args     []string
	Payload  []byte
	Pane     *uint64
	Verified bool
}

// Encode appends the value.
func (h *HookCall) Encode(e *Encoder) {
	e.U64(h.ID)
	e.String(h.Hook)
	e.Strings(h.Args)
	e.ByteList(h.Payload)
	e.OptU64(h.Pane)
	e.Bool(h.Verified)
}

// DecodeHookCall reads a hook-call.
func DecodeHookCall(d *Decoder) (h HookCall, err error) {
	if h.ID, err = d.U64(); err != nil {
		return
	}
	if h.Hook, err = d.String(); err != nil {
		return
	}
	if h.Args, err = d.Strings(); err != nil {
		return
	}
	if h.Payload, err = d.ByteList(); err != nil {
		return
	}
	if h.Pane, err = d.OptU64(); err != nil {
		return
	}
	h.Verified, err = d.Bool()
	return
}

// HookReply is hooks-guest.hook-reply. The zero value is NoDecision.
type HookReply struct {
	// Kind: HookNone, HookDone or HookPending.
	Kind HookReplyKind
	// Output is the hook program's standard output for HookDone.
	Output []byte
}

// HookReplyKind is the case of a HookReply.
type HookReplyKind uint8

// The cases (not in WIT order: the zero value is no decision).
const (
	HookNone HookReplyKind = iota
	HookDone
	HookPending
)

// Encode appends the value.
func (h *HookReply) Encode(e *Encoder) {
	switch h.Kind {
	case HookDone:
		e.Case(0)
		e.ByteList(h.Output)
	case HookPending:
		e.Case(1)
	default:
		e.Case(2)
	}
}

// DecodeHookReply reads a hook-reply.
func DecodeHookReply(d *Decoder) (HookReply, error) {
	c, err := d.Case(3)
	if err != nil {
		return HookReply{}, err
	}
	switch c {
	case 0:
		b, err := d.ByteList()
		return HookReply{Kind: HookDone, Output: b}, err
	case 1:
		return HookReply{Kind: HookPending}, nil
	}
	return HookReply{Kind: HookNone}, nil
}

// ChannelEventKind is the case of a ChannelEvent.
type ChannelEventKind uint8

// The cases of channels-guest.channel-event, in WIT order.
const (
	ChannelOpened ChannelEventKind = iota
	ChannelData
	ChannelClosed
)

// ChannelEvent is channels-guest.channel-event: Opened uses Chan, Client,
// ReadOnly and Name; Data uses Chan and Data; Closed uses Chan and Reason
// (0 normal, 1 refused, 2 plugin-gone, 3 limit, 4 detached).
type ChannelEvent struct {
	Kind     ChannelEventKind
	Chan     uint64
	Client   uint64
	ReadOnly bool
	Name     string
	Data     []byte
	Reason   uint32
}

// Encode appends the value.
func (c *ChannelEvent) Encode(e *Encoder) {
	e.Case(uint32(c.Kind))
	e.U64(c.Chan)
	switch c.Kind {
	case ChannelOpened:
		e.U64(c.Client)
		if c.ReadOnly {
			e.Case(1)
		} else {
			e.Case(0)
		}
		e.String(c.Name)
	case ChannelData:
		e.ByteList(c.Data)
	default:
		e.Case(c.Reason)
	}
}

// DecodeChannelEvent reads a channel-event.
func DecodeChannelEvent(d *Decoder) (c ChannelEvent, err error) {
	k, err := d.Case(3)
	if err != nil {
		return
	}
	c.Kind = ChannelEventKind(k)
	if c.Chan, err = d.U64(); err != nil {
		return
	}
	switch c.Kind {
	case ChannelOpened:
		if c.Client, err = d.U64(); err != nil {
			return
		}
		var role uint32
		if role, err = d.Case(2); err != nil {
			return
		}
		c.ReadOnly = role == 1
		c.Name, err = d.String()
	case ChannelData:
		c.Data, err = d.ByteList()
	default:
		c.Reason, err = d.Case(5)
	}
	return
}

// Delivery is notify-channel.delivery. Never log Secret.
type Delivery struct {
	EventID, Channel, Kind, OptionsJSON string
	Secret                              *string
	Text, EnvelopeJSON                  string
	Attempt                             uint32
}

// String leaves the secret, the options (a URL may carry a token) and
// the text out, so printing a Delivery (%v, %+v, %s) never leaks them.
func (v Delivery) String() string {
	secret := "none"
	if v.Secret != nil {
		secret = "<redacted>"
	}
	return "Delivery{EventID:" + v.EventID + " Channel:" + v.Channel + " Kind:" + v.Kind +
		" Secret:" + secret + " Attempt:" + strconv.FormatUint(uint64(v.Attempt), 10) + "}"
}

// GoString is String, for %#v.
func (v Delivery) GoString() string { return "service." + v.String() }

// Encode appends the value.
func (v *Delivery) Encode(e *Encoder) {
	e.String(v.EventID)
	e.String(v.Channel)
	e.String(v.Kind)
	e.String(v.OptionsJSON)
	e.OptString(v.Secret)
	e.String(v.Text)
	e.String(v.EnvelopeJSON)
	e.U32(v.Attempt)
}

// DecodeDelivery reads a delivery.
func DecodeDelivery(d *Decoder) (v Delivery, err error) {
	for _, s := range []*string{&v.EventID, &v.Channel, &v.Kind, &v.OptionsJSON} {
		if *s, err = d.String(); err != nil {
			return
		}
	}
	if v.Secret, err = d.OptString(); err != nil {
		return
	}
	if v.Text, err = d.String(); err != nil {
		return
	}
	if v.EnvelopeJSON, err = d.String(); err != nil {
		return
	}
	v.Attempt, err = d.U32()
	return
}

// DeliveryError is notify-channel.delivery-error; Deliver handlers return
// it (any other error is not retryable).
type DeliveryError struct {
	Retryable bool
	Message   string
}

func (e *DeliveryError) Error() string { return e.Message }

// SessionInfo is sessions.session-info.
type SessionInfo struct {
	ID         uint64
	Name, Host string
	Created    uint64
	Panes      []uint64
	Clients    uint32
}

// Encode appends the value.
func (s *SessionInfo) Encode(e *Encoder) {
	e.U64(s.ID)
	e.String(s.Name)
	e.String(s.Host)
	e.U64(s.Created)
	e.Len(len(s.Panes))
	for _, p := range s.Panes {
		e.U64(p)
	}
	e.U32(s.Clients)
}

// DecodeSessionInfo reads a session-info.
func DecodeSessionInfo(d *Decoder) (s SessionInfo, err error) {
	if s.ID, err = d.U64(); err != nil {
		return
	}
	if s.Name, err = d.String(); err != nil {
		return
	}
	if s.Host, err = d.String(); err != nil {
		return
	}
	if s.Created, err = d.U64(); err != nil {
		return
	}
	var n int
	if n, err = d.Len(1); err != nil {
		return
	}
	s.Panes = make([]uint64, 0, n)
	for i := 0; i < n; i++ {
		var p uint64
		if p, err = d.U64(); err != nil {
			return
		}
		s.Panes = append(s.Panes, p)
	}
	s.Clients, err = d.U32()
	return
}

// PaneInfo is terminal.pane-info (API 1.0).
type PaneInfo struct {
	ID, Tab, Window                     uint64
	Title                               string
	Cwd, Foreground, Profile            *string
	Rows, Cols                          uint16
	Focused, Integrated, OpenedByCaller bool
}

// Encode appends the value.
func (p *PaneInfo) Encode(e *Encoder) {
	e.U64(p.ID)
	e.U64(p.Tab)
	e.U64(p.Window)
	e.String(p.Title)
	e.OptString(p.Cwd)
	e.OptString(p.Foreground)
	e.OptString(p.Profile)
	e.U16(p.Rows)
	e.U16(p.Cols)
	e.Bool(p.Focused)
	e.Bool(p.Integrated)
	e.Bool(p.OpenedByCaller)
}

// DecodePaneInfo reads a pane-info.
func DecodePaneInfo(d *Decoder) (p PaneInfo, err error) {
	for _, v := range []*uint64{&p.ID, &p.Tab, &p.Window} {
		if *v, err = d.U64(); err != nil {
			return
		}
	}
	if p.Title, err = d.String(); err != nil {
		return
	}
	for _, v := range []**string{&p.Cwd, &p.Foreground, &p.Profile} {
		if *v, err = d.OptString(); err != nil {
			return
		}
	}
	if p.Rows, err = d.U16(); err != nil {
		return
	}
	if p.Cols, err = d.U16(); err != nil {
		return
	}
	for _, v := range []*bool{&p.Focused, &p.Integrated, &p.OpenedByCaller} {
		if *v, err = d.Bool(); err != nil {
			return
		}
	}
	return
}

// PaneDetails is sessions.pane-details.
type PaneDetails struct {
	Info    PaneInfo
	Session *uint64
	Host    *string
	Pid     *uint32
}

// Encode appends the value.
func (p *PaneDetails) Encode(e *Encoder) {
	p.Info.Encode(e)
	e.OptU64(p.Session)
	e.OptString(p.Host)
	if p.Pid == nil {
		e.None()
	} else {
		e.Some()
		e.U32(*p.Pid)
	}
}

// DecodePaneDetails reads a pane-details.
func DecodePaneDetails(d *Decoder) (p PaneDetails, err error) {
	if p.Info, err = DecodePaneInfo(d); err != nil {
		return
	}
	if p.Session, err = d.OptU64(); err != nil {
		return
	}
	if p.Host, err = d.OptString(); err != nil {
		return
	}
	var some bool
	if some, err = d.Option(); err != nil || !some {
		return
	}
	var v uint32
	v, err = d.U32()
	p.Pid = &v
	return
}

// Terminal2Kinds is terminal2.kinds (and terminal2-guest.kinds2).
type Terminal2Kinds uint8

// The flags.
const (
	KindCommandStarted   Terminal2Kinds = 1
	KindRecordingResized Terminal2Kinds = 2
	KindDetailedLoss     Terminal2Kinds = 4
	KindCapabilityUse    Terminal2Kinds = 8
)

// TerminalEventKind is the case of a TerminalEvent.
type TerminalEventKind uint8

// The cases of terminal2-guest.terminal-event, in WIT order.
const (
	EventCommandStarted TerminalEventKind = iota
	EventRecordingResized
	EventLost
	EventCapabilitySummary
)

// CapabilityUse is terminal2-guest.capability-use.
type CapabilityUse struct {
	Plugin, Capability string
	Used, Denied       uint32
	First, Last        uint64
}

// TerminalEvent is terminal2-guest.terminal-event. CommandStarted uses
// Pane, Tab, Window, CommandLine, Cwd, Time (started); RecordingResized
// uses Pane, OffsetMs, Rows, Cols; Lost uses Kinds, Kinds2, Count, Reason
// (0 queue-full, 1 plugin-inactive, 2 host-limit); CapabilitySummary uses
// Uses.
type TerminalEvent struct {
	Kind              TerminalEventKind
	Pane, Tab, Window uint64
	CommandLine, Cwd  *string
	Time              uint64
	OffsetMs          uint64
	Rows, Cols        uint16
	Kinds             uint8
	Kinds2            Terminal2Kinds
	Count             uint64
	Reason            uint32
	Uses              []CapabilityUse
}

// Encode appends the value.
func (t *TerminalEvent) Encode(e *Encoder) {
	e.Case(uint32(t.Kind))
	switch t.Kind {
	case EventCommandStarted:
		e.U64(t.Pane)
		e.U64(t.Tab)
		e.U64(t.Window)
		e.OptString(t.CommandLine)
		e.OptString(t.Cwd)
		e.U64(t.Time)
	case EventRecordingResized:
		e.U64(t.Pane)
		e.U64(t.OffsetMs)
		e.U16(t.Rows)
		e.U16(t.Cols)
	case EventLost:
		e.U8(t.Kinds)
		e.U8(uint8(t.Kinds2))
		e.U64(t.Count)
		e.Case(t.Reason)
	default:
		e.Len(len(t.Uses))
		for _, u := range t.Uses {
			e.String(u.Plugin)
			e.String(u.Capability)
			e.U32(u.Used)
			e.U32(u.Denied)
			e.U64(u.First)
			e.U64(u.Last)
		}
	}
}

// DecodeTerminalEvent reads a terminal-event.
func DecodeTerminalEvent(d *Decoder) (t TerminalEvent, err error) {
	k, err := d.Case(4)
	if err != nil {
		return
	}
	t.Kind = TerminalEventKind(k)
	switch t.Kind {
	case EventCommandStarted:
		for _, v := range []*uint64{&t.Pane, &t.Tab, &t.Window} {
			if *v, err = d.U64(); err != nil {
				return
			}
		}
		if t.CommandLine, err = d.OptString(); err != nil {
			return
		}
		if t.Cwd, err = d.OptString(); err != nil {
			return
		}
		t.Time, err = d.U64()
	case EventRecordingResized:
		if t.Pane, err = d.U64(); err != nil {
			return
		}
		if t.OffsetMs, err = d.U64(); err != nil {
			return
		}
		if t.Rows, err = d.U16(); err != nil {
			return
		}
		t.Cols, err = d.U16()
	case EventLost:
		if t.Kinds, err = d.U8(); err != nil {
			return
		}
		var k2 uint8
		if k2, err = d.U8(); err != nil {
			return
		}
		if k2&^terminal2KindsMask != 0 {
			return t, verr("unknown flag bits")
		}
		t.Kinds2 = Terminal2Kinds(k2)
		if t.Count, err = d.U64(); err != nil {
			return
		}
		t.Reason, err = d.Case(3)
	default:
		var n int
		if n, err = d.Len(1); err != nil {
			return
		}
		for i := 0; i < n; i++ {
			var u CapabilityUse
			if u.Plugin, err = d.String(); err != nil {
				return
			}
			if u.Capability, err = d.String(); err != nil {
				return
			}
			if u.Used, err = d.U32(); err != nil {
				return
			}
			if u.Denied, err = d.U32(); err != nil {
				return
			}
			if u.First, err = d.U64(); err != nil {
				return
			}
			if u.Last, err = d.U64(); err != nil {
				return
			}
			t.Uses = append(t.Uses, u)
		}
	}
	return
}

// NetClient is brokered TCP (net-connect, service-ext).
type NetClient struct{ c *Conn }

// Net returns the brokered-TCP client.
func (c *Conn) Net() NetClient { return NetClient{c} }

// ConnectFile asks the host to connect to host:port and returns the
// connected socket as a file (Linux: passed beside the reply). Capability:
// net.connect:<host>:<port> (high risk; bundled and trusted plugins only).
func (n NetClient) ConnectFile(host string, port uint16) (*os.File, error) {
	var e Encoder
	e.String(host)
	e.U16(port)
	d, file, err := n.c.call(NameNetConnect, &e)
	if err != nil {
		return nil, err
	}
	fail := func(err error) (*os.File, error) {
		if file != nil {
			file.Close()
		}
		return nil, err
	}
	ok, err := d.Result()
	if err != nil {
		return fail(err)
	}
	if !ok {
		return fail(errResult(d))
	}
	v, err := d.U32()
	if err != nil {
		return fail(err)
	}
	if err := d.Finish(); err != nil {
		return fail(err)
	}
	if file != nil {
		return file, nil
	}
	return fileFromValue(v, host)
}

// Connect is ConnectFile as a net.Conn.
func (n NetClient) Connect(host string, port uint16) (net.Conn, error) {
	f, err := n.ConnectFile(host, port)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	return net.FileConn(f)
}

// BusSubscribe replaces the bus subscription (events2.subscribe).
// Capability: events.read covering each pattern.
func (c *Conn) BusSubscribe(patterns ...string) error {
	var e Encoder
	e.Strings(patterns)
	return c.unitCall(NameEvents2Subscribe, &e)
}

// BusEmit raises plugin:<id>/<name> (events2.emit) and returns the event
// id. Capability: events.emit.
func (c *Conn) BusEmit(name, dataJSON string) (string, error) {
	var e Encoder
	e.String(name)
	e.String(dataJSON)
	d, _, err := c.call(NameEvents2Emit, &e)
	if err != nil {
		return "", err
	}
	ok, err := d.Result()
	if err != nil {
		return "", err
	}
	if !ok {
		return "", errResult(d)
	}
	id, err := d.String()
	if err != nil {
		return "", err
	}
	return id, d.Finish()
}

// HookReplyLater answers a pending hook call (hooks.reply).
func (c *Conn) HookReplyLater(callID uint64, output []byte) error {
	var e Encoder
	e.U64(callID)
	e.ByteList(output)
	return c.unitCall(NameHooksReply, &e)
}

// HookRelease ends a pending hook call with no decision (hooks.release).
func (c *Conn) HookRelease(callID uint64) error {
	var e Encoder
	e.U64(callID)
	return c.noResultCall(NameHooksRelease, &e)
}

// ChannelSend sends a channel message (channels.send).
func (c *Conn) ChannelSend(ch uint64, data []byte) error {
	var e Encoder
	e.U64(ch)
	e.ByteList(data)
	return c.unitCall(NameChannelsSend, &e)
}

// ChannelClose closes a channel (channels.close).
func (c *Conn) ChannelClose(ch uint64) error {
	var e Encoder
	e.U64(ch)
	return c.noResultCall(NameChannelsClose, &e)
}

// Sessions lists sessions (sessions.list-sessions). Capability: terminal.info.
func (c *Conn) Sessions() ([]SessionInfo, error) {
	d, _, err := c.call(NameSessionsList, &Encoder{})
	if err != nil {
		return nil, err
	}
	ok, err := d.Result()
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, errResult(d)
	}
	n, err := d.Len(1)
	if err != nil {
		return nil, err
	}
	out := make([]SessionInfo, 0, n)
	for i := 0; i < n; i++ {
		s, err := DecodeSessionInfo(d)
		if err != nil {
			return nil, err
		}
		out = append(out, s)
	}
	return out, d.Finish()
}

// PaneDetails returns a pane with its session, host and process id
// (sessions.pane-info2). Capability: terminal.info (pid: terminal.processes).
func (c *Conn) PaneDetails(pane uint64) (PaneDetails, error) {
	var e Encoder
	e.U64(pane)
	d, _, err := c.call(NameSessionsPaneInfo2, &e)
	if err != nil {
		return PaneDetails{}, err
	}
	ok, err := d.Result()
	if err != nil {
		return PaneDetails{}, err
	}
	if !ok {
		return PaneDetails{}, errResult(d)
	}
	p, err := DecodePaneDetails(d)
	if err != nil {
		return PaneDetails{}, err
	}
	return p, d.Finish()
}

// OpenInSession opens a tab running argv (never through a shell) in a
// session (sessions.open-in-session, launch.argv). Capability:
// pane.open:<executable>.
func (c *Conn) OpenInSession(session uint64, argv []string, cwd *string) (uint64, error) {
	var e Encoder
	e.U64(session)
	e.Case(1)
	e.Strings(argv)
	e.OptString(cwd)
	d, _, err := c.call(NameSessionsOpenIn, &e)
	if err != nil {
		return 0, err
	}
	ok, err := d.Result()
	if err != nil {
		return 0, err
	}
	if !ok {
		return 0, errResult(d)
	}
	p, err := d.U64()
	if err != nil {
		return 0, err
	}
	return p, d.Finish()
}

// SetRecording switches recording of a pane (terminal2.set-recording).
// Capability: terminal.record.
func (c *Conn) SetRecording(pane uint64, on bool) error {
	var e Encoder
	e.U64(pane)
	e.Bool(on)
	return c.unitCall(NameTerminal2SetRecord, &e)
}

// Terminal2Subscribe replaces the subscription to the 1.1 terminal kinds
// (terminal2.subscribe); panes nil means every pane.
func (c *Conn) Terminal2Subscribe(kinds Terminal2Kinds, panes []uint64) error {
	var e Encoder
	e.U8(uint8(kinds))
	if panes == nil {
		e.None()
	} else {
		e.Some()
		e.Len(len(panes))
		for _, p := range panes {
			e.U64(p)
		}
	}
	return c.unitCall(NameTerminal2Subscribe, &e)
}

func (c *Conn) unitCall(name string, e *Encoder) error {
	d, _, err := c.call(name, e)
	if err != nil {
		return err
	}
	return unitResult(d)
}

func (c *Conn) noResultCall(name string, e *Encoder) error {
	d, _, err := c.call(name, e)
	if err != nil {
		return err
	}
	return d.Finish()
}
