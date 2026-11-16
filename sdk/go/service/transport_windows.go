//go:build windows

package service

import (
	"fmt"
	"os"
	"strconv"
	"strings"
)

// EnvVar names the environment variable that carries the channel: two
// anonymous pipe handles, "<read>,<write>" in decimal.
const EnvVar = EnvPrefix + "_RPC_HANDLES"

// Open adopts the two pipes named by EnvVar without the handshake. The
// directions are separate pipes, so a blocked read never holds up a write
// (a pong while the reader waits).
func Open() (*Conn, error) {
	v, ok := os.LookupEnv(EnvVar)
	if !ok {
		return nil, fmt.Errorf("%s is not set: not started by the host", EnvVar)
	}
	rs, ws, ok := strings.Cut(v, ",")
	if !ok {
		return nil, fmt.Errorf("%s: bad handles %q", EnvVar, v)
	}
	r, err1 := strconv.ParseUint(rs, 10, 64)
	w, err2 := strconv.ParseUint(ws, 10, 64)
	if err1 != nil || err2 != nil {
		return nil, fmt.Errorf("%s: bad handles %q", EnvVar, v)
	}
	rf := os.NewFile(uintptr(r), "rpc-read")
	wf := os.NewFile(uintptr(w), "rpc-write")
	if rf == nil || wf == nil {
		return nil, fmt.Errorf("%s: bad handles %q", EnvVar, v)
	}
	return NewStreamConn(rf, wf, rf, wf), nil
}

// fileFromValue: on Windows the host duplicated the handle into this
// process and fs.open's u32 is its value.
func fileFromValue(v uint32, path string) (*os.File, error) {
	f := os.NewFile(uintptr(v), path)
	if f == nil {
		return nil, perr("fs.open returned an invalid handle")
	}
	return f, nil
}
