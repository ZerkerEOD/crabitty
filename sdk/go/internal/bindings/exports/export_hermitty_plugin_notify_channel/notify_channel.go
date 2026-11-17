// Package export_hermitty_plugin_notify_channel is the `notify-channel`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the functions
// plugin.Register installed; the defaults refuse every kind.
package export_hermitty_plugin_notify_channel

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	wn "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_notify_channel"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

// Validate checks a channel's options for one of the plugin's kinds.
func Validate(kind string, optionsJSON string) witTypes.Result[witTypes.Unit, string] {
	if r := registry.Current; r != nil && r.ValidateChannel != nil {
		return r.ValidateChannel(kind, optionsJSON)
	}
	return witTypes.Err[witTypes.Unit, string]("this plugin provides no channel kind \"" + kind + "\"")
}

// Deliver delivers one event to one configured channel.
func Deliver(d wn.Delivery) witTypes.Result[wn.Delivered, wn.DeliveryError] {
	if r := registry.Current; r != nil && r.Deliver != nil {
		return r.Deliver(d)
	}
	return witTypes.Err[wn.Delivered, wn.DeliveryError](wn.DeliveryError{
		Retryable: false,
		Message:   "this plugin provides no channel kind \"" + d.Kind + "\"",
	})
}
