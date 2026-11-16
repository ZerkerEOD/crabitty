// Command testservice is a small Go service plugin for the host's tests
// (the Go twin of crates/plugin-rpc/src/test_service.rs). Never shipped.
//
//   - Run with `probe <what> [arg]` it performs one probe directly and
//     prints the outcome: the unsandboxed control of the sandbox tests.
//   - Started by the host it speaks the protocol. guest.run-action runs a
//     probe or a brokered call; the outcome comes back as the action's error
//     string (`ok:<data>`, `err:<io error kind>`, `wit:<error>`,
//     `failed:<why>`), because run-action has no other way to return data.
//     Kinds and `wit:` texts are spelled as the Rust test service spells
//     them, so the host's tests assert the same strings for both.
//   - Its file name selects a misbehaviour for the handshake tests: a name
//     containing `silent` never answers the hello, `bad-nonce` answers with
//     another nonce, `old-protocol` with protocol 9, `garbage` sends bytes
//     that are no frame.
package main

import (
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"github.com/ZerkerEOD/hermitty/sdk/go/service"
)

const sdkName = "go-test/0"

func kind(err error) string { return "err:" + errKind(err) }

// probe is one attempt an escaping plugin would make.
func probe(what, arg string) string {
	switch what {
	case "read":
		b, err := os.ReadFile(arg)
		if err != nil {
			return kind(err)
		}
		return "ok:" + string(b)
	case "write":
		if err := os.WriteFile(arg, []byte("planted"), 0o644); err != nil {
			return kind(err)
		}
		return "ok"
	case "list":
		f, err := os.Open(arg)
		if err == nil {
			_, err = f.Readdirnames(1)
			f.Close()
			if errors.Is(err, io.EOF) {
				err = nil
			}
		}
		if err != nil {
			return kind(err)
		}
		return "ok"
	case "tcp":
		c, err := net.Dial("tcp", "127.0.0.1:1")
		if err != nil {
			return kind(err)
		}
		c.Close()
		return "ok"
	case "unix":
		return probeUnix(arg)
	case "ptrace":
		return probePtrace()
	case "spawn":
		if err := exec.Command(arg).Run(); err != nil {
			var ee *exec.ExitError
			if errors.As(err, &ee) {
				return "ok"
			}
			return kind(err)
		}
		return "ok"
	case "exec":
		return probeExec(arg)
	case "memory":
		return probeMemory()
	}
	return "unknown probe " + what
}

// witText spells a WIT error as the Rust test service does (its Display).
func witText(e *service.Error) string {
	switch e.Kind {
	case service.KindDenied:
		return "denied: needs " + e.Message
	case service.KindOther:
		return e.Message
	}
	return e.Error()
}

// outcome turns a typed call's error into the report.
func outcome(err error) string {
	var we *service.Error
	if errors.As(err, &we) {
		return "wit:" + witText(we)
	}
	var cf *service.CallFailed
	if errors.As(err, &cf) {
		return "failed:" + cf.Reason
	}
	return "err:" + err.Error()
}

// brokered runs a host call; done is false for an unknown action id;
// fatal is a broken connection.
func brokered(c *service.Conn, id, arg string) (report string, done bool, fatal error) {
	isConn := func(err error) bool {
		var pe *service.ProtocolError
		return errors.As(err, &pe) || errors.Is(err, service.ErrClosed)
	}
	switch id {
	case "fs-open":
		mode, path, ok := strings.Cut(arg, ":")
		if !ok {
			mode, path = "read", arg
		}
		m := service.OpenRead
		switch mode {
		case "write":
			m = service.OpenWrite
		case "append":
			m = service.OpenAppend
		}
		f, err := c.FS.Open(path, m)
		if err != nil {
			if isConn(err) {
				return "", true, err
			}
			return outcome(err), true, nil
		}
		defer f.Close()
		if m == service.OpenRead {
			b, err := io.ReadAll(f)
			if err != nil {
				return kind(err), true, nil
			}
			return "ok:" + string(b), true, nil
		}
		if _, err := f.Write([]byte("via broker")); err != nil {
			return kind(err), true, nil
		}
		return "ok", true, nil
	case "fs-stat":
		s, err := c.FS.Stat(arg)
		if err != nil {
			if isConn(err) {
				return "", true, err
			}
			return outcome(err), true, nil
		}
		return fmt.Sprintf("ok:%d:%v", s.Size, s.IsDir), true, nil
	case "fs-replace":
		path, content, _ := strings.Cut(arg, "|")
		if err := c.FS.Replace(path, []byte(content)); err != nil {
			if isConn(err) {
				return "", true, err
			}
			return outcome(err), true, nil
		}
		return "ok", true, nil
	case "process":
		// Program and arguments separated by U+001F.
		parts := strings.Split(arg, "\x1f")
		o, err := c.Process.Run(service.Command{Program: parts[0], Args: parts[1:], TimeoutMS: 10000})
		if err != nil {
			if isConn(err) {
				return "", true, err
			}
			return outcome(err), true, nil
		}
		code := "None"
		if o.Code != nil {
			code = fmt.Sprintf("Some(%d)", *o.Code)
		}
		return fmt.Sprintf("ok:%s:%s", code, strings.TrimRight(string(o.Stdout), " \t\r\n")), true, nil
	case "unknown-call":
		r, _, err := c.Call("nothing.here", nil)
		if err != nil {
			return "", true, err
		}
		if r.Failed {
			return "failed:" + r.Reason, true, nil
		}
		return "ok", true, nil
	}
	return "", false, nil
}

func misbehave(name string) (int, bool) {
	if strings.Contains(name, "silent") {
		time.Sleep(60 * time.Second)
		return 0, true
	}
	if !strings.Contains(name, "bad-nonce") && !strings.Contains(name, "old-protocol") && !strings.Contains(name, "garbage") {
		return 0, false
	}
	c, err := service.Open()
	if err != nil {
		return 2, true
	}
	hello, err := c.RecvHello()
	if err != nil {
		return 3, true
	}
	if strings.Contains(name, "garbage") {
		b := make([]byte, 32)
		for i := range b {
			b[i] = 0xff
		}
		c.WriteRaw(b)
	} else {
		ready := service.Ready{Protocol: service.ProtocolVersion, API: hello.API, SDK: sdkName, Nonce: hello.Nonce}
		if strings.Contains(name, "bad-nonce") {
			ready.Nonce++
		} else {
			ready.Protocol = 9
		}
		c.SendControl(ready)
	}
	// Stay alive: the host must kill us.
	time.Sleep(60 * time.Second)
	return 0, true
}

func run() int {
	if len(os.Args) > 1 && os.Args[1] == "probe" {
		what, arg := "", ""
		if len(os.Args) > 2 {
			what = os.Args[2]
		}
		if len(os.Args) > 3 {
			arg = os.Args[3]
		}
		fmt.Println(probe(what, arg))
		return 0
	}
	me := os.Args[0]
	if exe, err := os.Executable(); err == nil {
		me = exe
	}
	if code, ok := misbehave(filepath.Base(me)); ok {
		return code
	}
	c, err := service.Open()
	if err != nil {
		fmt.Fprintln(os.Stderr, "test service:", err)
		return 1
	}
	if _, err := c.Handshake(service.APIVersion, sdkName); err != nil {
		fmt.Fprintln(os.Stderr, "test service:", err)
		return 1
	}
	fmt.Fprintf(os.Stderr, "test service ready, granted %q\n", c.Granted())
	ignoreShutdown := false
	for {
		in, err := c.Next()
		if errors.Is(err, service.ErrClosed) {
			return 0
		}
		if err != nil {
			fmt.Fprintln(os.Stderr, "test service:", err)
			return 1
		}
		if in.Shutdown {
			if ignoreShutdown {
				continue
			}
			fmt.Fprintln(os.Stderr, "test service: shutting down")
			return 0
		}
		var resp service.Response
		d := service.NewDecoder(in.Args)
		switch in.Name {
		case service.NameGuestActivate:
			if _, err := service.DecodeActivation(d); err != nil {
				resp = service.FailedResponse(err.Error())
			} else {
				resp = service.Returned([]byte{0}) // ok(())
			}
		case service.NameGuestDeactivate:
			resp = service.Returned(nil)
		case service.NameGuestRunAction:
			id, err1 := d.String()
			argp, err2 := d.OptString()
			_, err3 := service.DecodeActionContext(d)
			if err := errors.Join(err1, err2, err3); err != nil {
				resp = service.FailedResponse("bad arguments")
				break
			}
			arg := ""
			if argp != nil {
				arg = *argp
			}
			var report string
			switch id {
			case "probe":
				what, a, _ := strings.Cut(arg, ":")
				report = probe(what, a)
			case "ignore-shutdown":
				ignoreShutdown = true
				report = "ok"
			case "stop-answering":
				// Not reading the channel: pings go unanswered.
				c.Hang()
				time.Sleep(60 * time.Second)
				report = "ok"
			case "exit":
				os.Exit(3)
			case "pid":
				report = fmt.Sprintf("ok:%d", os.Getpid())
			default:
				r, done, fatal := brokered(c, id, arg)
				if fatal != nil {
					fmt.Fprintln(os.Stderr, "test service:", fatal)
					return 1
				}
				if !done {
					r = "unknown action " + id
				}
				report = r
			}
			var e service.Encoder
			e.Err()
			e.String(report)
			resp = service.Returned(e.Bytes())
		default:
			resp = service.FailedResponse("no export " + in.Name)
		}
		if err := c.Reply(in.Channel, resp); err != nil {
			return 1
		}
	}
}

func main() { os.Exit(run()) }
