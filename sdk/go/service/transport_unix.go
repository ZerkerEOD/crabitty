//go:build unix

package service

import (
	"fmt"
	"io"
	"net"
	"os"
	"strconv"
	"syscall"
)

// EnvVar names the environment variable that carries the channel.
const EnvVar = EnvPrefix + "_RPC_FD"

type unixTransport struct {
	c   *net.UnixConn
	oob []byte
}

func (u *unixTransport) read(p []byte) (int, []*os.File, error) {
	// Go's ReadMsgUnix sets MSG_CMSG_CLOEXEC where the platform has it.
	n, oobn, flags, _, err := u.c.ReadMsgUnix(p, u.oob)
	var files []*os.File
	if oobn > 0 {
		msgs, perrx := syscall.ParseSocketControlMessage(u.oob[:oobn])
		if perrx == nil {
			for _, m := range msgs {
				fds, e := syscall.ParseUnixRights(&m)
				if e != nil {
					continue
				}
				for _, fd := range fds {
					files = append(files, os.NewFile(uintptr(fd), "rpc-descriptor"))
				}
			}
		}
	}
	if flags&syscall.MSG_CTRUNC != 0 {
		closeAll(files)
		return n, nil, perr("descriptors were truncated")
	}
	if err == nil && n == 0 && oobn == 0 {
		return 0, files, io.EOF
	}
	return n, files, err
}

func (u *unixTransport) write(p []byte) error {
	for len(p) > 0 {
		n, err := u.c.Write(p)
		if err != nil {
			return err
		}
		p = p[n:]
	}
	return nil
}

func (u *unixTransport) close() error         { return u.c.Close() }
func (u *unixTransport) carriesHandles() bool { return true }

// NewSocketConn makes a connection over a connected Unix stream socket
// (descriptors travel as SCM_RIGHTS). Call Handshake next.
func NewSocketConn(c *net.UnixConn) *Conn {
	return newConn(&unixTransport{c: c, oob: make([]byte, syscall.CmsgSpace(MaxQueuedHandles*4))})
}

// Open adopts the channel named by EnvVar (descriptor 3 as the host
// starts plugins) without the handshake.
func Open() (*Conn, error) {
	v, ok := os.LookupEnv(EnvVar)
	if !ok {
		return nil, fmt.Errorf("%s is not set: not started by the host", EnvVar)
	}
	fd, err := strconv.Atoi(v)
	if err != nil || fd < 0 {
		return nil, fmt.Errorf("%s: bad descriptor %q", EnvVar, v)
	}
	f := os.NewFile(uintptr(fd), "rpc")
	if f == nil {
		return nil, fmt.Errorf("%s: bad descriptor %q", EnvVar, v)
	}
	defer f.Close()
	nc, err := net.FileConn(f)
	if err != nil {
		return nil, fmt.Errorf("%s: %w", EnvVar, err)
	}
	uc, ok := nc.(*net.UnixConn)
	if !ok {
		nc.Close()
		return nil, fmt.Errorf("%s: not a Unix socket", EnvVar)
	}
	return NewSocketConn(uc), nil
}

func fileFromValue(_ uint32, _ string) (*os.File, error) {
	return nil, perr("fs.open returned without a descriptor")
}
