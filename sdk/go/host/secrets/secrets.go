// Package secrets stores secrets in the OS keychain, scoped to this
// plugin (WIT interface `secrets`, spec 6.8). Capability: secrets. Names
// are 1 to 128 bytes, values at most 8 KiB. Never keep secrets in storage.
package secrets

import (
	ws "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_secrets"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Get returns a secret; ok is false when it does not exist.
func Get(name string) (value string, ok bool, err error) {
	o, err := conv.Result(ws.Get(name))
	if err != nil || o.IsNone() {
		return "", false, err
	}
	return o.Some(), true, nil
}

// Set stores a secret.
func Set(name, value string) error { return conv.Unit(ws.Set(name, value)) }

// Delete removes a secret.
func Delete(name string) error { return conv.Unit(ws.Delete(name)) }
