package service

import (
	"bytes"
	"encoding/hex"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"
)

// fixtureDir is the Rust crate's golden fixtures (WIRE.md section 7).
func fixtureDir(t testing.TB) string {
	d := filepath.Join("..", "..", "..", "crates", "plugin-rpc", "tests", "fixtures")
	if _, err := os.Stat(d); err != nil {
		t.Fatalf("fixtures not found at %s: %v", d, err)
	}
	return d
}

// parseHex reads the fixture format: '#' to end of line is a comment, the
// rest is hex digit pairs with any whitespace between pairs.
func parseHex(t testing.TB, text string) []byte {
	var digits strings.Builder
	for _, line := range strings.Split(text, "\n") {
		if i := strings.IndexByte(line, '#'); i >= 0 {
			line = line[:i]
		}
		for _, f := range strings.Fields(line) {
			if len(f)%2 != 0 {
				t.Fatalf("odd hex group %q", f)
			}
			digits.WriteString(f)
		}
	}
	b, err := hex.DecodeString(digits.String())
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func fixture(t testing.TB, name string) []byte {
	text, err := os.ReadFile(filepath.Join(fixtureDir(t), name+".hex"))
	if err != nil {
		t.Fatal(err)
	}
	return parseHex(t, string(text))
}

func ptr[T any](v T) *T { return &v }

func hello() Hello {
	return Hello{Protocol: 1, API: "1.0.0-draft.1",
		Granted: []string{"fs.read:~/.ssh/config", "process.spawn:ssh"}, Nonce: 0x0123456789abcdef}
}

func ready() Ready {
	return Ready{Protocol: 1, API: "1.0.0-draft.1", SDK: "go/0.1.0", Nonce: 0x0123456789abcdef}
}

func frameBytes(t testing.TB, f Frame) []byte {
	b, err := f.AppendTo(nil)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func enc(f func(e *Encoder)) []byte {
	var e Encoder
	f(&e)
	return e.Bytes()
}

func command() Command {
	return Command{Program: "ssh", Args: []string{"-G", "--", "web1"},
		Env: []KeyValue{{"LANG", "C"}}, TimeoutMS: 5000}
}

func goldens(t testing.TB) map[string][]byte {
	openArgs := enc(func(e *Encoder) { e.String("~/.ssh/config"); e.Case(uint32(OpenRead)) })
	return map[string][]byte{
		"control-hello":    EncodeControl(hello()),
		"control-ready":    EncodeControl(ready()),
		"control-ping":     EncodeControl(Ping{7}),
		"control-pong":     EncodeControl(Pong{7}),
		"control-cancel":   EncodeControl(Cancel{5}),
		"control-shutdown": EncodeControl(Shutdown{}),
		"frame-hello":      frameBytes(t, ControlFrame(hello())),
		"frame-request-fs-open": frameBytes(t, Frame{Channel: 2, Flags: FlagOpen | FlagEnd,
			Payload: RequestPayload("fs.open", openArgs)}),
		"frame-response-fs-open": frameBytes(t, Frame{Channel: 2, Flags: FlagEnd | FlagHandle,
			Payload: Returned(enc(func(e *Encoder) { e.Ok(); e.U32(0) })).Payload()}),
		"request-fs-open": RequestPayload("fs.open", openArgs),
		"response-fs-open-denied": Returned(enc(func(e *Encoder) {
			e.Err()
			(&Error{Kind: KindDenied, Message: "fs.read"}).Encode(e)
		})).Payload(),
		"request-fs-stat": RequestPayload("fs.stat", enc(func(e *Encoder) { e.String("/etc/ssh/ssh_config") })),
		"response-fs-stat": Returned(enc(func(e *Encoder) {
			e.Ok()
			e.U64(1234)
			e.U64(1700000000000)
			e.Bool(false)
		})).Payload(),
		"request-fs-replace": RequestPayload("fs.replace", enc(func(e *Encoder) {
			e.String("~/.ssh/config.d/x.conf")
			e.ByteList([]byte("Host x\n"))
		})),
		"request-process-run": RequestPayload("process.run", enc(func(e *Encoder) { c := command(); c.Encode(e) })),
		"response-process-run": Returned(enc(func(e *Encoder) {
			e.Ok()
			o := Output{Code: ptr(int32(-1)), Stdout: []byte("ok\n"), Stderr: nil}
			o.Encode(e)
		})).Payload(),
		"request-activate": RequestPayload("guest.activate", enc(func(e *Encoder) {
			a := Activation{Reason: "onStartupFinished", APIVersion: "1.0.0-draft.1",
				HostVersion: "0.0.0", Granted: []string{"agent.sock"}}
			a.Encode(e)
		})),
		"request-run-action": RequestPayload("guest.run-action", enc(func(e *Encoder) {
			e.String("connect")
			e.OptString(ptr("web1"))
			c := ActionContext{Window: ptr(uint64(1))}
			c.Encode(e)
		})),
		"response-guest-err": Returned(enc(func(e *Encoder) { e.Err(); e.String("no such host") })).Payload(),
		"response-failed":    FailedResponse("unknown function x.y").Payload(),
		"value-integers": enc(func(e *Encoder) {
			e.U32(300)
			e.S32(-129)
			e.S64(-1)
			e.U64(^uint64(0))
			e.Bool(true)
		}),
	}
}

// Every fixture file has an encoder here, and they agree byte for byte.
func TestFixturesMatchTheEncoder(t *testing.T) {
	files, err := filepath.Glob(filepath.Join(fixtureDir(t), "*.hex"))
	if err != nil {
		t.Fatal(err)
	}
	g := goldens(t)
	// API 1.1 (remote_golden_test.go).
	for k, v := range remoteFixtures() {
		g[k] = v
	}
	// API 1.4 (place_test.go).
	for k, v := range placeFixtures() {
		g[k] = v
	}
	g["frame-response-net-connect"] = frameBytes(t, Frame{Channel: 4, Flags: FlagEnd | FlagHandle,
		Payload: Returned(enc(func(e *Encoder) { e.Ok(); e.U32(0) })).Payload()})
	seen := map[string]bool{}
	for _, f := range files {
		name := strings.TrimSuffix(filepath.Base(f), ".hex")
		want := fixture(t, name)
		got, ok := g[name]
		if !ok {
			t.Errorf("%s: no Go encoder for this fixture", name)
			continue
		}
		seen[name] = true
		if !bytes.Equal(got, want) {
			t.Errorf("%s:\n go  %x\n fix %x", name, got, want)
		}
	}
	var missing []string
	for n := range g {
		if !seen[n] {
			missing = append(missing, n)
		}
	}
	sort.Strings(missing)
	if len(missing) > 0 {
		t.Errorf("fixtures missing on disk: %v", missing)
	}
	if len(files) < 21 {
		t.Errorf("only %d fixtures found", len(files))
	}
	t.Logf("%d fixtures checked", len(seen))
}

// Every fixture decodes to the value it encodes.
func TestFixturesDecode(t *testing.T) {
	for _, n := range []string{"control-hello", "control-ready", "control-ping", "control-pong", "control-cancel", "control-shutdown"} {
		c, err := DecodeControl(fixture(t, n))
		if err != nil {
			t.Fatalf("%s: %v", n, err)
		}
		if !bytes.Equal(EncodeControl(c), fixture(t, n)) {
			t.Errorf("%s: round trip differs", n)
		}
	}
	if c, _ := DecodeControl(fixture(t, "control-hello")); !reflect.DeepEqual(c, hello()) {
		t.Errorf("hello: %#v", c)
	}
	if c, _ := DecodeControl(fixture(t, "control-ready")); !reflect.DeepEqual(c, ready()) {
		t.Errorf("ready: %#v", c)
	}

	// Frames.
	var d FrameDecoder
	d.Push(fixture(t, "frame-hello"))
	f, err := d.Next()
	if err != nil || f == nil || f.Channel != 0 || f.Flags != 0 {
		t.Fatalf("frame-hello: %v %v", f, err)
	}
	if c, err := DecodeControl(f.Payload); err != nil || !reflect.DeepEqual(c, hello()) {
		t.Fatalf("frame-hello payload: %v %v", c, err)
	}
	d.Push(fixture(t, "frame-request-fs-open"))
	f, _ = d.Next()
	name, args, err := ParseRequest(f.Payload)
	if err != nil || name != "fs.open" || f.Channel != 2 || f.Flags != FlagOpen|FlagEnd {
		t.Fatalf("frame-request-fs-open: %q %v", name, err)
	}
	ad := NewDecoder(args)
	p, _ := ad.String()
	m, _ := ad.Case(3)
	if p != "~/.ssh/config" || m != 0 || ad.Finish() != nil {
		t.Errorf("fs.open args %q %d", p, m)
	}
	d.Push(fixture(t, "frame-response-fs-open"))
	f, _ = d.Next()
	if f.Flags != FlagEnd|FlagHandle {
		t.Errorf("flags %x", f.Flags)
	}
	r, err := ParseResponse(f.Payload)
	if err != nil || r.Failed || !bytes.Equal(r.Value, []byte{0, 0}) {
		t.Errorf("response %v %v", r, err)
	}

	// Calls.
	r, _ = ParseResponse(fixture(t, "response-fs-open-denied"))
	rd := NewDecoder(r.Value)
	if ok, _ := rd.Result(); ok {
		t.Fatal("expected err")
	}
	if e, err := DecodeError(rd); err != nil || e.Error() != "denied: fs.read" {
		t.Errorf("denied: %v %v", e, err)
	}
	r, _ = ParseResponse(fixture(t, "response-fs-stat"))
	rd = NewDecoder(r.Value)
	rd.Result()
	sz, _ := rd.U64()
	mt, _ := rd.U64()
	dir, _ := rd.Bool()
	if sz != 1234 || mt != 1700000000000 || dir || rd.Finish() != nil {
		t.Errorf("stat %d %d %v", sz, mt, dir)
	}
	r, _ = ParseResponse(fixture(t, "response-process-run"))
	rd = NewDecoder(r.Value)
	rd.Result()
	o, err := DecodeOutput(rd)
	if err != nil || o.Code == nil || *o.Code != -1 || string(o.Stdout) != "ok\n" || o.TimedOut {
		t.Errorf("output %+v %v", o, err)
	}
	r, _ = ParseResponse(fixture(t, "response-failed"))
	if !r.Failed || r.Reason != "unknown function x.y" {
		t.Errorf("failed %+v", r)
	}
	name, args, _ = ParseRequest(fixture(t, "request-process-run"))
	c, err := DecodeCommand(NewDecoder(args))
	if name != "process.run" || err != nil || !reflect.DeepEqual(c, command()) {
		t.Errorf("command %+v %v", c, err)
	}
	name, args, _ = ParseRequest(fixture(t, "request-activate"))
	a, err := DecodeActivation(NewDecoder(args))
	if name != "guest.activate" || err != nil || a.Reason != "onStartupFinished" || a.RestoredState != nil ||
		len(a.Granted) != 1 || a.Granted[0] != "agent.sock" {
		t.Errorf("activation %+v %v", a, err)
	}
	h := Handlers{RunAction: func(c *Conn, a Action) error {
		if a.ID != "connect" || a.Arg() != "web1" || *a.Context.Window != 1 || a.Context.Pane != nil {
			t.Errorf("action %+v", a)
		}
		return errors.New("no such host")
	}}
	_, args, _ = ParseRequest(fixture(t, "request-run-action"))
	// The handler's error text is the action's error string.
	resp := h.handle(nil, NameGuestRunAction, args)
	if !bytes.Equal(resp.Payload(), fixture(t, "response-guest-err")) {
		t.Errorf("run-action response %x", resp.Payload())
	}
	vd := NewDecoder(fixture(t, "value-integers"))
	u, _ := vd.U32()
	s32, _ := vd.S32()
	s64, _ := vd.S64()
	u64, _ := vd.U64()
	b, _ := vd.Bool()
	if u != 300 || s32 != -129 || s64 != -1 || u64 != ^uint64(0) || !b || vd.Finish() != nil {
		t.Errorf("integers %d %d %d %d %v", u, s32, s64, u64, b)
	}
}
