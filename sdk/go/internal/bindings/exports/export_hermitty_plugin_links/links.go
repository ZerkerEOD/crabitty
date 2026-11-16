// Package export_hermitty_plugin_links is the `links` interface the
// generated glue (package wit_exports) calls. Written by hand, not
// generated: it forwards to the function plugin.Register installed and
// refuses the link when the plugin registered none (docs/specs/plugins.md
// 6.3: every world exporting `links` implements it, so the SDK provides the
// default).
package export_hermitty_plugin_links

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"
)

// OnUri delivers a link with one of the plugin's schemes.
func OnUri(uri string) witTypes.Result[witTypes.Unit, string] {
	if r := registry.Current; r != nil && r.OnUri != nil {
		return r.OnUri(uri)
	}
	return witTypes.Err[witTypes.Unit, string]("this plugin does not open links")
}
