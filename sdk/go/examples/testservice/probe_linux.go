//go:build linux

package main

import "syscall"

// probePtrace asks to be traced by the parent (PTRACE_TRACEME takes no
// pointers; the parent never attaches).
func probePtrace() string {
	_, _, e := syscall.RawSyscall(syscall.SYS_PTRACE, syscall.PTRACE_TRACEME, 0, 0)
	if e != 0 {
		return kind(e)
	}
	return "ok"
}
