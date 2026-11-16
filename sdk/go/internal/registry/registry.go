// Package registry holds the plugin's export functions between
// plugin.Register (which fills it) and the generated export glue (which
// calls it). It exists only to break the import cycle between the two.
package registry

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_ui"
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
}

// Current is set by plugin.Register.
var Current *Exports
