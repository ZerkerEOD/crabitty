//go:build !unix

package main

import (
	"errors"
	"os"
)

func probeUnix(string) string { return "unsupported" }

func probeExec(string) string { return "unsupported" }

func probeMemory() string {
	// No mapping primitive in the standard library here; a refused Go
	// allocation is fatal, so the Windows tests use the job object's own
	// accounting instead.
	return "unsupported"
}

// errKind spells an error as Rust's std::io::ErrorKind Debug name, for
// the cases the standard library distinguishes portably.
func errKind(err error) string {
	switch {
	case errors.Is(err, os.ErrNotExist):
		return "NotFound"
	case errors.Is(err, os.ErrPermission):
		return "PermissionDenied"
	case errors.Is(err, os.ErrExist):
		return "AlreadyExists"
	}
	return "Uncategorized"
}
