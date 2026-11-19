// Package export_crabitty_plugin_events2_guest is the `events2-guest`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the function
// plugin.Register installed; the default drops the batch.
package export_crabitty_plugin_events2_guest

import (
	weg "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_events2_guest"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/registry"
)

// OnBusEvents delivers subscribed bus events.
func OnBusEvents(batch []weg.BusEvent, dropped uint64) {
	if r := registry.Current; r != nil && r.OnBusEvents != nil {
		r.OnBusEvents(batch, dropped)
	}
}
