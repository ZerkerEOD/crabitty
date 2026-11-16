//go:build unix

package service

import (
	"io"
	"net"
	"os"
	"path/filepath"
	"syscall"
	"testing"
)

func socketpair(t *testing.T) (*net.UnixConn, *net.UnixConn) {
	t.Helper()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		t.Fatal(err)
	}
	conv := func(fd int) *net.UnixConn {
		f := os.NewFile(uintptr(fd), "sp")
		defer f.Close()
		c, err := net.FileConn(f)
		if err != nil {
			t.Fatal(err)
		}
		return c.(*net.UnixConn)
	}
	return conv(fds[0]), conv(fds[1])
}

// fs.open over a real socketpair: the descriptor travels as SCM_RIGHTS
// beside the response frame flagged END|HANDLE, and the plugin reads the
// file through it. A HANDLE frame without a descriptor is a protocol
// error on a socket. The same path is used by Open (descriptor 3).
func TestDescriptorPassing(t *testing.T) {
	hostSock, pluginSock := socketpair(t)
	defer hostSock.Close()
	dir := t.TempDir()
	path := filepath.Join(dir, "config")
	if err := os.WriteFile(path, []byte("Host web1\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	got := make(chan string, 2)
	go func() {
		c := NewSocketConn(pluginSock)
		if _, err := c.Handshake(APIVersion, SDKVersion); err != nil {
			got <- "handshake: " + err.Error()
			return
		}
		f, err := c.FS.Open("~/.ssh/config", OpenRead)
		if err != nil {
			got <- "open: " + err.Error()
			return
		}
		b, _ := io.ReadAll(f)
		f.Close()
		got <- string(b)
		// Second call: HANDLE without a descriptor.
		_, err = c.FS.Open("~/.ssh/config", OpenRead)
		if err == nil {
			got <- "accepted a HANDLE frame without a descriptor"
			return
		}
		got <- err.Error()
	}()
	host := newFakeHost(t, hostSock)
	host.handshake()
	req := host.recv()
	name, _, err := ParseRequest(req.Payload)
	if err != nil || name != NameFSOpen || req.Channel != 2 {
		t.Fatalf("%q %v %d", name, err, req.Channel)
	}
	resp, _ := (Frame{Channel: 2, Flags: FlagEnd | FlagHandle,
		Payload: Returned(enc(func(e *Encoder) { e.Ok(); e.U32(0) })).Payload()}).AppendTo(nil)
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := hostSock.WriteMsgUnix(resp, syscall.UnixRights(int(f.Fd())), nil); err != nil {
		t.Fatal(err)
	}
	f.Close()
	if s := <-got; s != "Host web1\n" {
		t.Fatalf("read through the descriptor: %q", s)
	}
	req = host.recv()
	if req.Channel != 4 {
		t.Fatalf("channel %d", req.Channel)
	}
	host.send(Frame{Channel: 4, Flags: FlagEnd | FlagHandle,
		Payload: Returned(enc(func(e *Encoder) { e.Ok(); e.U32(0) })).Payload()})
	if s := <-got; s != "protocol error: HANDLE frame without a descriptor" {
		t.Fatalf("%q", s)
	}
}

// The real adoption path: the channel named by the environment variable.
func TestOpenFromEnvironment(t *testing.T) {
	hostSock, pluginSock := socketpair(t)
	defer hostSock.Close()
	pf, err := pluginSock.File()
	if err != nil {
		t.Fatal(err)
	}
	pluginSock.Close()
	defer pf.Close()
	t.Setenv(EnvVar, itoa(int(pf.Fd())))
	done := make(chan error, 1)
	go func() {
		c, err := Adopt()
		if err != nil {
			done <- err
			return
		}
		done <- Serve(c, Handlers{})
	}()
	host := newFakeHost(t, hostSock)
	host.handshake()
	host.send(ControlFrame(Shutdown{}))
	if err := <-done; err != nil {
		t.Fatal(err)
	}
	t.Setenv(EnvVar, "nope")
	if _, err := Open(); err == nil {
		t.Error("bad descriptor accepted")
	}
}

func itoa(n int) string {
	if n == 0 {
		return "0"
	}
	var b []byte
	for n > 0 {
		b = append([]byte{byte('0' + n%10)}, b...)
		n /= 10
	}
	return string(b)
}
