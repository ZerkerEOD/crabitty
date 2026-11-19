// Package profiles contributes profiles (WIT interface `profiles`): they
// appear in the new-tab menu and the palette as `<plugin name>: <name>` and
// are addressed `<plugin-id>/<name>`.
package profiles

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	wt "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_profiles"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Profile is one contributed profile.
type Profile struct {
	// Name: 1 to 64 characters, no `/`, no control characters.
	Name string
	// Argv: program and arguments, never run through a shell; the
	// executable's basename must be on the manifest's pane.open:<names>.
	Argv []string
	// Cwd: starting directory ("" = inherited).
	Cwd string
	// Env: extra environment (names [A-Z0-9_], at most 32).
	Env []types.KeyValue
	// Keywords for the palette.
	Keywords string
	// Theme: a theme name for tabs of this profile ("" = none).
	Theme string
}

// Set replaces every profile this plugin contributes (at most 1000). The
// host caches the list, so the profiles exist before the plugin activates in
// a later session. Capability: profiles and pane.open:<executable>.
func Set(list []Profile) error {
	out := make([]wt.Profile, len(list))
	for i, p := range list {
		out[i] = wt.Profile{
			Name: p.Name, Argv: p.Argv, Cwd: conv.OptStr(p.Cwd), Env: conv.KVs(p.Env),
			Keywords: p.Keywords, Theme: conv.OptStr(p.Theme),
		}
		if out[i].Argv == nil {
			out[i].Argv = []string{}
		}
	}
	return conv.Unit(wt.SetProfiles(out))
}
