// Package timers starts host-driven timers (WIT interface `timers`):
// plugins never need goroutines that outlive a call (ADR 0103; under
// standard Go they are frozen between calls anyway). A timer fires the
// OnTimer handler of plugin.Handlers. Capability: none.
package timers

import (
	wt "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_timers"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
)

// ID names a timer.
type ID = uint64

// Start starts a timer firing after delayMs (at least 100) and then every
// delayMs if repeat. At most 16 per plugin.
func Start(delayMs uint32, repeat bool) (ID, error) { return conv.Result(wt.Start(delayMs, repeat)) }

// After starts a one-shot timer.
func After(delayMs uint32) (ID, error) { return Start(delayMs, false) }

// Every starts a repeating timer.
func Every(delayMs uint32) (ID, error) { return Start(delayMs, true) }

// Cancel stops a timer (unknown ids are ignored).
func Cancel(id ID) { wt.Cancel(id) }
