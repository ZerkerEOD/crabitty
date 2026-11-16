//go:build unix

package main

import (
	"errors"
	"net"
	"os"
	"syscall"
)

func probeUnix(path string) string {
	c, err := net.Dial("unix", path)
	if err != nil {
		return kind(err)
	}
	c.Close()
	return "ok"
}

func probeExec(path string) string {
	// Returns only on failure; on success this process becomes `path` and
	// the host sees the channel close.
	err := syscall.Exec(path, []string{path}, nil)
	return kind(err)
}

// probeMemory maps 512 MiB and touches it page by page: over the 256 MiB
// limit. Mapping instead of make() keeps a refusal an error the probe can
// report (the Go runtime treats its own allocation failure as fatal).
func probeMemory() string {
	const size = 512 << 20
	b, err := syscall.Mmap(-1, 0, size, syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_ANON|syscall.MAP_PRIVATE)
	if err != nil {
		return "err:OutOfMemory"
	}
	defer syscall.Munmap(b)
	for i := 0; i < len(b); i += 4096 {
		b[i] = 1
	}
	return "ok:536870912"
}

// errKind spells an error as Rust's std::io::ErrorKind Debug name.
func errKind(err error) string {
	var en syscall.Errno
	if !errors.As(err, &en) {
		switch {
		case errors.Is(err, os.ErrNotExist):
			return "NotFound"
		case errors.Is(err, os.ErrPermission):
			return "PermissionDenied"
		}
		return "Other"
	}
	switch en {
	case syscall.EPERM, syscall.EACCES:
		return "PermissionDenied"
	case syscall.ENOENT:
		return "NotFound"
	case syscall.EINTR:
		return "Interrupted"
	case syscall.E2BIG:
		return "ArgumentListTooLong"
	case syscall.EAGAIN:
		return "WouldBlock"
	case syscall.ENOMEM:
		return "OutOfMemory"
	case syscall.EBUSY:
		return "ResourceBusy"
	case syscall.EEXIST:
		return "AlreadyExists"
	case syscall.EXDEV:
		return "CrossesDevices"
	case syscall.ENOTDIR:
		return "NotADirectory"
	case syscall.EISDIR:
		return "IsADirectory"
	case syscall.EINVAL:
		return "InvalidInput"
	case syscall.ETXTBSY:
		return "ExecutableFileBusy"
	case syscall.EFBIG:
		return "FileTooLarge"
	case syscall.ENOSPC:
		return "StorageFull"
	case syscall.ESPIPE:
		return "NotSeekable"
	case syscall.EROFS:
		return "ReadOnlyFilesystem"
	case syscall.EMLINK:
		return "TooManyLinks"
	case syscall.EPIPE:
		return "BrokenPipe"
	case syscall.EDEADLK:
		return "Deadlock"
	case syscall.ENAMETOOLONG:
		return "InvalidFilename"
	case syscall.ENOSYS:
		return "Unsupported"
	case syscall.ENOTEMPTY:
		return "DirectoryNotEmpty"
	case syscall.ELOOP:
		return "FilesystemLoop"
	case syscall.EADDRINUSE:
		return "AddrInUse"
	case syscall.EADDRNOTAVAIL:
		return "AddrNotAvailable"
	case syscall.ENETDOWN:
		return "NetworkDown"
	case syscall.ENETUNREACH:
		return "NetworkUnreachable"
	case syscall.ECONNABORTED:
		return "ConnectionAborted"
	case syscall.ECONNRESET:
		return "ConnectionReset"
	case syscall.ENOTCONN:
		return "NotConnected"
	case syscall.ETIMEDOUT:
		return "TimedOut"
	case syscall.ECONNREFUSED:
		return "ConnectionRefused"
	case syscall.EHOSTUNREACH:
		return "HostUnreachable"
	case syscall.ESTALE:
		return "StaleNetworkFileHandle"
	case syscall.EDQUOT:
		return "QuotaExceeded"
	}
	return "Uncategorized"
}
