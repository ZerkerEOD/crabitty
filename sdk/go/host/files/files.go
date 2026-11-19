// Package files reads and writes files the user chose in a file dialog
// (WIT interface `files`; ui.ChooseFile). A handle is valid for this
// session and this plugin only. Capability: ui.file-dialog.
package files

import (
	wf "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_files"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Read reads the whole file (at most 64 MiB).
func Read(handle uint64) ([]byte, error) { return conv.Result(wf.Read(handle)) }

// Write replaces the file atomically.
func Write(handle uint64, contents []byte) error {
	if contents == nil {
		contents = []byte{}
	}
	return conv.Unit(wf.Write(handle, contents))
}
