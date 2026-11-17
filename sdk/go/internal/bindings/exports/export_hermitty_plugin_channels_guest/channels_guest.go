// Package export_hermitty_plugin_channels_guest is the `channels-guest`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the function
// plugin.Register installed; the default ignores the event.
package export_hermitty_plugin_channels_guest

import (
	wcg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_channels_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

// OnChannel delivers one channel event.
func OnChannel(event wcg.ChannelEvent) {
	if r := registry.Current; r != nil && r.OnChannel != nil {
		r.OnChannel(event)
	}
}
