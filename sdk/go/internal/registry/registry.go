// Package registry holds the plugin's export functions between
// plugin.Register (which fills it) and the generated export glue (which
// calls it). It exists only to break the import cycle between the two.
package registry

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_ui"

	wcg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_channels_guest"
	weg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events2_guest"
	whg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_hooks_guest"
	wn "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_notify_channel"
	wtg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal2_guest"
)

// Exports are the guest functions in the generated bindings' types.
type Exports struct {
	Activate   func(hermitty_plugin_guest.Activation) witTypes.Result[witTypes.Unit, string]
	Deactivate func()
	RunAction  func(string, witTypes.Option[string], hermitty_plugin_guest.ActionContext) witTypes.Result[witTypes.Unit, string]
	OnEvents   func([]hermitty_plugin_events.Event)
	OnTimer    func(uint64)
	OnUi       func(hermitty_plugin_ui.UiEvent)
	SaveState  func() witTypes.Option[[]uint8]
	OnUri      func(string) witTypes.Result[witTypes.Unit, string]

	// API 1.1 (the world plugin-ext).
	OnBusEvents      func([]weg.BusEvent, uint64)
	OnHook           func(whg.HookCall) whg.HookReply
	OnChannel        func(wcg.ChannelEvent)
	ValidateChannel  func(kind, optionsJSON string) witTypes.Result[witTypes.Unit, string]
	Deliver          func(wn.Delivery) witTypes.Result[wn.Delivered, wn.DeliveryError]
	OnTerminalEvents func([]wtg.TerminalEvent)
}

// Current is set by plugin.Register.
var Current *Exports
