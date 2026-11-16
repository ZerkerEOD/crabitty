//go:build linux

package main

import (
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/ZerkerEOD/hermitty/sdk/go/service"
)

// host is a minimal stand-in for the supervisor: it starts the test
// service with the socket at descriptor 3, as the sandbox launcher does
// (unsandboxed here; the sandboxed run is the Rust integration test).
type host struct {
	t   *testing.T
	cmd *exec.Cmd
	c   *net.UnixConn
	dec service.FrameDecoder
	ch  uint32
}

func build(t *testing.T) string {
	t.Helper()
	out := filepath.Join(t.TempDir(), "svc")
	gobin := filepath.Join(runtime.GOROOT(), "bin", "go")
	b, err := exec.Command(gobin, "build", "-o", out, ".").CombinedOutput()
	if err != nil {
		t.Fatalf("build: %v\n%s", err, b)
	}
	return out
}

func start(t *testing.T, program string) *host {
	t.Helper()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM|syscall.SOCK_CLOEXEC, 0)
	if err != nil {
		t.Fatal(err)
	}
	mine := os.NewFile(uintptr(fds[0]), "host")
	theirs := os.NewFile(uintptr(fds[1]), "plugin")
	cmd := exec.Command(program)
	cmd.ExtraFiles = []*os.File{theirs} // descriptor 3
	cmd.Env = []string{service.EnvVar + "=3"}
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	theirs.Close()
	nc, err := net.FileConn(mine)
	mine.Close()
	if err != nil {
		t.Fatal(err)
	}
	h := &host{t: t, cmd: cmd, c: nc.(*net.UnixConn), ch: 1}
	t.Cleanup(func() {
		h.c.Close()
		h.cmd.Process.Kill()
		h.cmd.Wait()
	})
	return h
}

func (h *host) send(f service.Frame) {
	b, err := f.AppendTo(nil)
	if err != nil {
		h.t.Fatal(err)
	}
	if _, err := h.c.Write(b); err != nil {
		h.t.Fatal(err)
	}
}

func (h *host) recv(timeout time.Duration) (*service.Frame, error) {
	h.c.SetReadDeadline(time.Now().Add(timeout))
	buf := make([]byte, 4096)
	for {
		f, err := h.dec.Next()
		if err != nil || f != nil {
			return f, err
		}
		n, err := h.c.Read(buf)
		if err != nil {
			return nil, err
		}
		h.dec.Push(buf[:n])
	}
}

func (h *host) hello(nonce uint64) (service.Control, error) {
	h.send(service.ControlFrame(service.Hello{Protocol: 1, API: service.APIVersion, Nonce: nonce}))
	f, err := h.recv(5 * time.Second)
	if err != nil {
		return nil, err
	}
	return service.DecodeControl(f.Payload)
}

func (h *host) act(id, arg string) string {
	h.t.Helper()
	var e service.Encoder
	e.String(id)
	e.OptString(&arg)
	ctx := service.ActionContext{}
	ctx.Encode(&e)
	ch := h.ch
	h.ch += 2
	h.send(service.Frame{Channel: ch, Flags: service.FlagOpen | service.FlagEnd,
		Payload: service.RequestPayload(service.NameGuestRunAction, e.Bytes())})
	f, err := h.recv(10 * time.Second)
	if err != nil {
		h.t.Fatal(err)
	}
	if f.Channel != ch {
		h.t.Fatalf("frame on %d, want %d (a plugin call?)", f.Channel, ch)
	}
	r, err := service.ParseResponse(f.Payload)
	if err != nil || r.Failed {
		h.t.Fatalf("%+v %v", r, err)
	}
	d := service.NewDecoder(r.Value)
	ok, _ := d.Result()
	if ok {
		return "<ok>"
	}
	s, _ := d.String()
	return s
}

func TestTestServiceSpeaksTheProtocol(t *testing.T) {
	bin := build(t)
	h := start(t, bin)
	r, err := h.hello(77)
	if err != nil {
		t.Fatal(err)
	}
	if rd, ok := r.(service.Ready); !ok || rd.Nonce != 77 || rd.SDK != sdkName || rd.Protocol != 1 {
		t.Fatalf("%#v", r)
	}
	if got := h.act("pid", ""); !strings.HasPrefix(got, "ok:") {
		t.Fatal(got)
	}
	if got := h.act("probe", "read:/nonexistent"); got != "err:NotFound" {
		t.Fatal(got)
	}
	if got := h.act("nope", ""); got != "unknown action nope" {
		t.Fatal(got)
	}
	h.send(service.ControlFrame(service.Ping{Value: 5}))
	f, err := h.recv(2 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if c, _ := service.DecodeControl(f.Payload); c != (service.Pong{Value: 5}) {
		t.Fatalf("%#v", c)
	}
	// stop-answering: the next ping goes unanswered.
	var e service.Encoder
	e.String("stop-answering")
	e.None()
	e.None()
	e.None()
	h.send(service.Frame{Channel: 99, Flags: service.FlagOpen | service.FlagEnd,
		Payload: service.RequestPayload(service.NameGuestRunAction, e.Bytes())})
	time.Sleep(100 * time.Millisecond)
	h.send(service.ControlFrame(service.Ping{Value: 6}))
	if f, err := h.recv(500 * time.Millisecond); err == nil {
		t.Fatalf("answered while hanging: %+v", f)
	}
}

func TestShutdownExits(t *testing.T) {
	h := start(t, build(t))
	if _, err := h.hello(1); err != nil {
		t.Fatal(err)
	}
	h.send(service.ControlFrame(service.Shutdown{}))
	done := make(chan error, 1)
	go func() { done <- h.cmd.Wait() }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("did not exit within 2 s")
	}
}

func TestHandshakeMisbehaviours(t *testing.T) {
	bin := build(t)
	dir := filepath.Dir(bin)
	for _, name := range []string{"svc-silent", "svc-bad-nonce", "svc-old-protocol", "svc-garbage"} {
		p := filepath.Join(dir, name)
		if err := os.Link(bin, p); err != nil {
			t.Fatal(err)
		}
		h := start(t, p)
		h.send(service.ControlFrame(service.Hello{Protocol: 1, API: service.APIVersion, Nonce: 10}))
		f, err := h.recv(time.Second)
		switch name {
		case "svc-silent":
			if err == nil {
				t.Errorf("silent answered %+v", f)
			}
		case "svc-garbage":
			if err == nil || err == io.EOF {
				t.Errorf("garbage: %v %+v", err, f)
			}
		default:
			if err != nil {
				t.Fatalf("%s: %v", name, err)
			}
			c, _ := service.DecodeControl(f.Payload)
			r := c.(service.Ready)
			if name == "svc-bad-nonce" && r.Nonce == 10 {
				t.Error("bad-nonce sent the right nonce")
			}
			if name == "svc-old-protocol" && r.Protocol != 9 {
				t.Error("old-protocol sent protocol 1")
			}
		}
	}
}
