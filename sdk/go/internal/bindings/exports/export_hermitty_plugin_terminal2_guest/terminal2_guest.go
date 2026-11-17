// Package export_hermitty_plugin_terminal2_guest is the `terminal2-guest`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the function
// plugin.Register installed; the default drops the batch.
package export_hermitty_plugin_terminal2_guest

import (
	wtg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal2_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

// OnTerminalEvents delivers subscribed 1.1 terminal events.
func OnTerminalEvents(batch []wtg.TerminalEvent) {
	if r := registry.Current; r != nil && r.OnTerminalEvents != nil {
		r.OnTerminalEvents(batch)
	}
}
