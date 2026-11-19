// Package channels exchanges messages over plugin channels (WIT interfaces
// `channels` and `channels-guest`, API 1.1; remote-sessions spec 6.12):
// opaque messages of at most 64 KiB between a plugin in a session daemon
// and the clients attached to it. Events arrive through the OnChannel
// handler of plugin.Handlers.
package channels

import (
	wc "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_channels"
	wcg "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_channels_guest"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Role is a client's role on its session.
type Role uint8

const (
	// ReadWrite clients may send input and channel messages.
	ReadWrite Role = iota
	// ReadOnly clients observe; their channel messages are dropped by the core.
	ReadOnly
)

// CloseReason says why a channel closed.
type CloseReason uint8

// The reasons, in WIT order.
const (
	Normal CloseReason = iota
	Refused
	PluginGone
	Limit
	Detached
)

// Event is one of Opened, Data and Closed.
type Event interface{ isEvent() }

// Opened: a client opened one of the plugin's channels (daemon), or the
// daemon accepted one the plugin opened (GUI).
type Opened struct {
	Chan   uint64
	Client uint64
	Role   Role
	Name   string
}

// Data is a message (untrusted: the other side wrote it).
type Data struct {
	Chan  uint64
	Bytes []byte
}

// Closed: the channel closed.
type Closed struct {
	Chan   uint64
	Reason CloseReason
}

func (Opened) isEvent() {}
func (Data) isEvent()   {}
func (Closed) isEvent() {}

// FromWIT converts the generated variant (used by package plugin).
func FromWIT(e wcg.ChannelEvent) Event {
	switch e.Tag() {
	case wcg.ChannelEvent_Opened:
		o := e.Opened()
		return Opened{Chan: o.Chan, Client: o.Client, Role: Role(o.Role), Name: o.Name}
	case wcg.ChannelEvent_Data:
		d := e.Data()
		return Data{Chan: d.F0, Bytes: d.F1}
	case wcg.ChannelEvent_Closed:
		c := e.Closed()
		return Closed{Chan: c.F0, Reason: CloseReason(c.F1)}
	}
	return nil
}

// Send sends a message (Limited while the channel's credit is used up,
// Gone once it closed).
func Send(ch uint64, data []byte) error { return conv.Unit(wc.Send(ch, data)) }

// Close closes a channel.
func Close(ch uint64) { wc.Close(ch) }

// Open (GUI side) opens channel name of daemon plugin pluginID in an
// attached session (sessions.List). Capability: a [[channel]] entry naming
// that plugin and channel.
func Open(session uint64, pluginID, name string) (uint64, error) {
	return conv.Result(wc.Open(session, pluginID, name))
}
