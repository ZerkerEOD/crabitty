// Package clipboard reads and writes the clipboard (WIT interface
// `clipboard`, spec 6.8).
package clipboard

import (
	wc "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_clipboard"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// WriteText puts text on the clipboard (at most 1 MiB).
// Capability: clipboard.write.
func WriteText(text string) error { return conv.Unit(wc.WriteText(text)) }

// ReadText reads the clipboard. Capability: clipboard.read (the user is
// asked at first use in each session; Cancelled when they decline).
func ReadText() (string, error) { return conv.Result(wc.ReadText()) }
