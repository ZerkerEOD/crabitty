// Package palette sets dynamic palette entries (WIT interface `palette`),
// for example one per host. Static actions are declared in the manifest.
package palette

import (
	wp "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_palette"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Entry runs one of this plugin's declared actions with an argument.
type Entry struct {
	// Action: a declared action of this plugin (its name, or the full id
	// `<plugin-id>.<name>`).
	Action string
	// Argument: 1 to 200 bytes, no control characters ("" = none).
	Argument string
	// Title: at most 128 characters.
	Title string
	// Keywords are matched but not shown.
	Keywords string
}

// Set replaces this plugin's dynamic entries (at most 1000). The host
// caches them, so they are listed before the plugin activates next time.
// Capability: none.
func Set(entries []Entry) error {
	out := make([]wp.Entry, len(entries))
	for i, e := range entries {
		out[i] = wp.Entry{Action: e.Action, Argument: conv.OptStr(e.Argument), Title: e.Title, Keywords: e.Keywords}
	}
	return conv.Unit(wp.SetEntries(out))
}
