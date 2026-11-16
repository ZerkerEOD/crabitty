package service

import (
	"errors"
	"io"
	"net"
	"reflect"
	"testing"
	"time"
)

// fakeHost plays the host's side of a connection in tests.
type fakeHost struct {
	t   *testing.T
	rw  io.ReadWriter
	dec FrameDecoder
	buf []byte
}

func newFakeHost(t *testing.T, rw io.ReadWriter) *fakeHost {
	return &fakeHost{t: t, rw: rw, buf: make([]byte, 4096)}
}

func (h *fakeHost) send(f Frame) {
	h.t.Helper()
	b, err := f.AppendTo(nil)
	if err != nil {
		h.t.Fatal(err)
	}
	if _, err := h.rw.Write(b); err != nil {
		h.t.Fatal(err)
	}
}

func (h *fakeHost) recv() Frame {
	h.t.Helper()
	for {
		f, err := h.dec.Next()
		if err != nil {
			h.t.Fatal(err)
		}
		if f != nil {
			return *f
		}
		n, err := h.rw.Read(h.buf)
		if err != nil {
			h.t.Fatalf("host read: %v", err)
		}
		h.dec.Push(h.buf[:n])
	}
}

func (h *fakeHost) recvControl() Control {
	h.t.Helper()
	f := h.recv()
	if f.Channel != 0 || f.Flags != 0 {
		h.t.Fatalf("expected a control frame, got %+v", f)
	}
	c, err := DecodeControl(f.Payload)
	if err != nil {
		h.t.Fatal(err)
	}
	return c
}

func (h *fakeHost) call(ch uint32, name string, args []byte) Response {
	h.t.Helper()
	for _, f := range SplitFrames(ch, FlagOpen, RequestPayload(name, args)) {
		h.send(f)
	}
	f := h.recv()
	if f.Channel != ch || f.Flags != FlagEnd {
		h.t.Fatalf("response frame %+v", f)
	}
	r, err := ParseResponse(f.Payload)
	if err != nil {
		h.t.Fatal(err)
	}
	return r
}

func (h *fakeHost) handshake() {
	h.t.Helper()
	h.send(ControlFrame(Hello{Protocol: 1, API: APIVersion, Granted: []string{"fs.read:~/x"}, Nonce: 99}))
	got := h.recvControl()
	want := Ready{Protocol: 1, API: APIVersion, SDK: SDKVersion, Nonce: 99}
	if !reflect.DeepEqual(got, want) {
		h.t.Fatalf("ready %#v", got)
	}
}

func runActionArgs(id string, arg *string) []byte {
	return enc(func(e *Encoder) {
		e.String(id)
		e.OptString(arg)
		c := ActionContext{}
		c.Encode(e)
	})
}

func stringResultOf(t *testing.T, r Response) (bool, string) {
	t.Helper()
	if r.Failed {
		t.Fatalf("failed: %s", r.Reason)
	}
	d := NewDecoder(r.Value)
	ok, err := d.Result()
	if err != nil {
		t.Fatal(err)
	}
	if ok {
		return true, ""
	}
	s, err := d.String()
	if err != nil {
		t.Fatal(err)
	}
	return false, s
}

// A whole conversation over an in-memory pipe: handshake, activation, a
// handler that calls the host and stays busy while the host pings, an
// unknown export, cancel of a queued call, shutdown.
func TestConversation(t *testing.T) {
	hostEnd, pluginEnd := net.Pipe()
	defer hostEnd.Close()
	release := make(chan struct{})
	busy := make(chan struct{})
	var activated Activation
	h := Handlers{
		Activate: func(c *Conn, info Activation) error { activated = info; return nil },
		Actions: map[string]ActionFunc{
			"stat": func(c *Conn, a Action) error {
				s, err := c.FS.Stat(a.Arg())
				if err != nil {
					return err
				}
				if s.Size != 10 || s.IsDir {
					return errors.New("bad stat")
				}
				close(busy)
				<-release
				return nil
			},
			"denied": func(c *Conn, a Action) error { _, err := c.FS.Stat("/secret"); return err },
		},
		Shutdown: func(c *Conn) {},
	}
	done := make(chan error, 1)
	go func() {
		c := NewStreamConn(pluginEnd, pluginEnd, pluginEnd)
		if _, err := c.Handshake(APIVersion, SDKVersion); err != nil {
			done <- err
			return
		}
		if !reflect.DeepEqual(c.Granted(), []string{"fs.read:~/x"}) {
			done <- errors.New("granted")
			return
		}
		done <- Serve(c, h)
	}()
	host := newFakeHost(t, hostEnd)
	host.handshake()

	r := host.call(1, NameGuestActivate, enc(func(e *Encoder) {
		a := Activation{Reason: "onCommand:stat", APIVersion: APIVersion, Granted: []string{"fs.read:~/x"}}
		a.Encode(e)
	}))
	if ok, _ := stringResultOf(t, r); !ok || activated.Reason != "onCommand:stat" {
		t.Fatalf("activate %+v", activated)
	}

	// run-action "stat": the plugin calls fs.stat on channel 2.
	for _, f := range SplitFrames(3, FlagOpen, RequestPayload(NameGuestRunAction, runActionArgs("stat", ptr("~/x")))) {
		host.send(f)
	}
	req := host.recv()
	if req.Channel != 2 || req.Flags != FlagOpen|FlagEnd {
		t.Fatalf("plugin call frame %+v", req)
	}
	name, args, err := ParseRequest(req.Payload)
	if err != nil || name != NameFSStat {
		t.Fatalf("%q %v", name, err)
	}
	if p, _ := NewDecoder(args).String(); p != "~/x" {
		t.Fatalf("path %q", p)
	}
	host.send(Frame{Channel: 2, Flags: FlagEnd, Payload: Returned(enc(func(e *Encoder) {
		e.Ok()
		e.U64(10)
		e.U64(5)
		e.Bool(false)
	})).Payload()})
	<-busy
	// The handler is busy: pings are still answered.
	for v := uint64(1); v <= 3; v++ {
		host.send(ControlFrame(Ping{v}))
		if got := host.recvControl(); got != (Pong{v}) {
			t.Fatalf("pong %v", got)
		}
	}
	// A call queued behind the busy one, then cancelled: never answered.
	for _, f := range SplitFrames(5, FlagOpen, RequestPayload(NameGuestRunAction, runActionArgs("stat", nil))) {
		host.send(f)
	}
	host.send(ControlFrame(Cancel{5}))
	host.send(ControlFrame(Ping{4}))
	if got := host.recvControl(); got != (Pong{4}) {
		t.Fatalf("pong %v", got)
	}
	close(release)
	f := host.recv()
	if f.Channel != 3 {
		t.Fatalf("expected the response on 3 (5 was cancelled), got %+v", f)
	}

	// A WIT error from the host comes back as the action's error string.
	for _, f := range SplitFrames(7, FlagOpen, RequestPayload(NameGuestRunAction, runActionArgs("denied", nil))) {
		host.send(f)
	}
	req = host.recv()
	if req.Channel != 4 {
		t.Fatalf("second plugin call on %d", req.Channel)
	}
	host.send(Frame{Channel: 4, Flags: FlagEnd, Payload: Returned(enc(func(e *Encoder) {
		e.Err()
		(&Error{Kind: KindDenied, Message: "fs.read"}).Encode(e)
	})).Payload()})
	f = host.recv()
	r, _ = ParseResponse(f.Payload)
	if ok, s := stringResultOf(t, r); ok || s != "denied: fs.read" {
		t.Fatalf("denied result %v %q", ok, s)
	}

	// Unknown action and unknown export.
	r = host.call(9, NameGuestRunAction, runActionArgs("nope", nil))
	if ok, s := stringResultOf(t, r); ok || s != "action nope is not implemented" {
		t.Fatalf("%q", s)
	}
	r = host.call(11, "guest.frobnicate", nil)
	if !r.Failed {
		t.Fatal("unknown export answered")
	}
	r = host.call(13, NameGuestRunAction, []byte{0xff})
	if !r.Failed {
		t.Fatal("malformed arguments answered")
	}
	r = host.call(15, "guest.save-state", nil)
	if r.Failed || len(r.Value) != 1 || r.Value[0] != 0 {
		t.Fatalf("save-state %+v", r)
	}

	host.send(ControlFrame(Shutdown{}))
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("no exit after shutdown")
	}
}

func TestProtocolViolationsEndTheConnection(t *testing.T) {
	cases := map[string]func(h *fakeHost){
		"ready from host": func(h *fakeHost) { h.send(ControlFrame(Ready{})) },
		"flags on control": func(h *fakeHost) {
			h.send(Frame{Channel: 0, Flags: FlagEnd, Payload: EncodeControl(Ping{1})})
		},
		"undefined flags": func(h *fakeHost) { h.rw.Write([]byte{0, 0, 0, 0, 1, 0, 0, 0, 0x40}) },
		"even request":    func(h *fakeHost) { h.send(Frame{Channel: 2, Flags: FlagOpen | FlagEnd}) },
		"garbage request": func(h *fakeHost) { h.send(Frame{Channel: 1, Flags: FlagOpen | FlagEnd, Payload: []byte{0xff}}) },
		"end inside a frame": func(h *fakeHost) {
			h.rw.Write([]byte{5, 0, 0, 0, 1, 0, 0, 0, 3, 'a'})
			h.rw.(io.Closer).Close()
		},
	}
	for name, bad := range cases {
		hostEnd, pluginEnd := net.Pipe()
		done := make(chan error, 1)
		go func() {
			c := NewStreamConn(pluginEnd, pluginEnd, pluginEnd)
			if _, err := c.Handshake(APIVersion, SDKVersion); err != nil {
				done <- err
				return
			}
			done <- Serve(c, Handlers{})
		}()
		host := newFakeHost(t, hostEnd)
		host.handshake()
		go bad(host)
		select {
		case err := <-done:
			var pe *ProtocolError
			if !errors.As(err, &pe) {
				t.Errorf("%s: %v", name, err)
			}
		case <-time.After(5 * time.Second):
			t.Errorf("%s: connection survived", name)
		}
		hostEnd.Close()
	}
	// End of stream is an orderly end.
	hostEnd, pluginEnd := net.Pipe()
	done := make(chan error, 1)
	go func() {
		c := NewStreamConn(pluginEnd, pluginEnd, pluginEnd)
		c.Handshake(APIVersion, SDKVersion)
		done <- Serve(c, Handlers{})
	}()
	host := newFakeHost(t, hostEnd)
	host.handshake()
	hostEnd.Close()
	if err := <-done; err != nil {
		t.Errorf("end of stream: %v", err)
	}
	// A host with another protocol version gets no Ready.
	hostEnd, pluginEnd = net.Pipe()
	go func() {
		c := NewStreamConn(pluginEnd, pluginEnd, pluginEnd)
		_, err := c.Handshake(APIVersion, SDKVersion)
		c.Close()
		done <- err
	}()
	host = newFakeHost(t, hostEnd)
	host.send(ControlFrame(Hello{Protocol: 9, API: APIVersion}))
	if err := <-done; err == nil {
		t.Error("protocol 9 accepted")
	}
}

func TestHangStopsPongs(t *testing.T) {
	hostEnd, pluginEnd := net.Pipe()
	defer hostEnd.Close()
	go func() {
		c := NewStreamConn(pluginEnd, pluginEnd, pluginEnd)
		c.Handshake(APIVersion, SDKVersion)
		Serve(c, Handlers{RunAction: func(c *Conn, a Action) error { c.Hang(); return nil }})
	}()
	host := newFakeHost(t, hostEnd)
	host.handshake()
	host.call(1, NameGuestRunAction, runActionArgs("hang", nil))
	host.send(ControlFrame(Ping{1}))
	got := make(chan struct{})
	go func() {
		b := make([]byte, 64)
		if n, _ := hostEnd.Read(b); n > 0 {
			close(got)
		}
	}()
	select {
	case <-got:
		t.Fatal("answered a ping after Hang")
	case <-time.After(300 * time.Millisecond):
	}
}
