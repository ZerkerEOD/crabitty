// Package export_hermitty_plugin_guest is the `guest` interface the
// generated glue (package wit_exports) calls. Written by hand, not
// generated: it forwards every export to the functions plugin.Register
// installed, with the defaults of docs/specs/plugins.md 6.3 when a plugin
// registered none.
package export_hermitty_plugin_guest

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_ui"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

func ok() witTypes.Result[witTypes.Unit, string] {
	return witTypes.Ok[witTypes.Unit, string](witTypes.Unit{})
}

// Activate is the first call of an instance.
func Activate(info hermitty_plugin_guest.Activation) witTypes.Result[witTypes.Unit, string] {
	if r := registry.Current; r != nil && r.Activate != nil {
		return r.Activate(info)
	}
	return ok()
}

// Deactivate is the last call of an instance.
func Deactivate() {
	if r := registry.Current; r != nil && r.Deactivate != nil {
		r.Deactivate()
	}
}

// RunAction runs one of the manifest's actions.
func RunAction(id string, argument witTypes.Option[string], context hermitty_plugin_guest.ActionContext) witTypes.Result[witTypes.Unit, string] {
	if r := registry.Current; r != nil && r.RunAction != nil {
		return r.RunAction(id, argument, context)
	}
	return witTypes.Err[witTypes.Unit, string]("action " + id + " is not implemented")
}

// OnEvents delivers subscribed events.
func OnEvents(batch []hermitty_plugin_events.Event) {
	if r := registry.Current; r != nil && r.OnEvents != nil {
		r.OnEvents(batch)
	}
}

// OnTimer reports a fired timer.
func OnTimer(id uint64) {
	if r := registry.Current; r != nil && r.OnTimer != nil {
		r.OnTimer(id)
	}
}

// OnUi reports a prompt answer or a panel event.
func OnUi(event hermitty_plugin_ui.UiEvent) {
	if r := registry.Current; r != nil && r.OnUi != nil {
		r.OnUi(event)
	}
}

// SaveState returns state for the next instance (developer mode).
func SaveState() witTypes.Option[[]uint8] {
	if r := registry.Current; r != nil && r.SaveState != nil {
		return r.SaveState()
	}
	return witTypes.None[[]uint8]()
}
