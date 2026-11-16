//go:build !unix && !windows

package service

import (
	"errors"
	"os"
)

// EnvVar names the environment variable that carries the channel (none on
// this platform).
const EnvVar = EnvPrefix + "_RPC_FD"

// Open fails: service plugins run on Unix and Windows only.
func Open() (*Conn, error) {
	return nil, errors.New("service plugins are not supported on this platform")
}

func fileFromValue(_ uint32, _ string) (*os.File, error) {
	return nil, perr("fs.open returned without a descriptor")
}
