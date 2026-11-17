// Package export_hermitty_plugin_hooks_guest is the `hooks-guest`
// interface (API 1.1) the generated glue (package wit_exports) calls.
// Written by hand, not generated: it forwards to the function
// plugin.Register installed; the default answers no decision.
package export_hermitty_plugin_hooks_guest

import (
	whg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_hooks_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

// OnHook answers a hook call.
func OnHook(call whg.HookCall) whg.HookReply {
	if r := registry.Current; r != nil && r.OnHook != nil {
		return r.OnHook(call)
	}
	return whg.MakeHookReplyNone()
}
