// Package export_crabitty_plugin_channels_guest is the `channels-guest`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the function
// plugin.Register installed; the default ignores the event.
package export_crabitty_plugin_channels_guest

import (
	wcg "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_channels_guest"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/registry"
)

// OnChannel delivers one channel event.
func OnChannel(event wcg.ChannelEvent) {
	if r := registry.Current; r != nil && r.OnChannel != nil {
		r.OnChannel(event)
	}
}
