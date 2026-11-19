// Package bus subscribes to and raises event-bus events (WIT interfaces
// `events2` and `events2-guest`, API 1.1; remote-sessions spec 12 and 16.2):
// the events notification rules see, as the JSON envelope of spec 12.1.
// Batches arrive through the OnBusEvents handler of plugin.Handlers.
package bus

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	we "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_events2"
	weg "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_events2_guest"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Event is one bus event. EnvelopeJSON is the whole spec 12.1 object; the
// fields listed in its "untrusted" array came from programs or plugins.
type Event struct {
	// ID is the event's ULID, the deduplication key.
	ID string
	// Type is the event type (`command.finished`, `plugin:<id>/<name>`).
	Type string
	// Time is the wall clock when it was raised.
	Time types.TimestampMs
	// Origin is `daemon`, `client`, `relay` or `plugin:<id>`.
	Origin string
	// EnvelopeJSON is the envelope (at most 64 KiB).
	EnvelopeJSON string
}

// FromWIT converts the generated record (used by package plugin).
func FromWIT(e weg.BusEvent) Event {
	return Event{ID: e.Id, Type: e.EventType, Time: e.Time, Origin: e.Origin, EnvelopeJSON: e.EnvelopeJson}
}

// Subscribe replaces the subscription with these type patterns
// (`command.*`, `plugin:<id>/*`, `bell`; at most 32; none stops it).
// Capability: events.read covering each pattern (high risk for `command.*`
// and `output.*`).
func Subscribe(patterns ...string) error {
	if patterns == nil {
		patterns = []string{}
	}
	return conv.Unit(we.Subscribe(patterns))
}

// Emit raises `plugin:<this plugin's id>/<name>` with dataJSON (a JSON
// object of at most 4 KiB) as its data and returns the event id. At most
// 10 per second. Capability: events.emit.
func Emit(name, dataJSON string) (string, error) {
	return conv.Result(we.Emit(name, dataJSON))
}
