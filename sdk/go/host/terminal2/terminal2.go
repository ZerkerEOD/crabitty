// Package terminal2 holds the terminal additions of API 1.1 (WIT interfaces
// `terminal2` and `terminal2-guest`; plugins spec 12.2.1): switching the
// recording of a pane, command-started and recording-resize events, losses
// with their reason and the capability-use summary. Events arrive through
// the OnTerminalEvents handler of plugin.Handlers.
package terminal2

import (
	"github.com/ZerkerEOD/hermitty/sdk/go/host/events"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	wt "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal2"
	wtg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal2_guest"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
)

// Kinds is a set of the 1.1 event kinds (combine with |).
type Kinds uint8

// The kinds and the capability each needs.
const (
	// CommandStarted (OSC 133 C) with the command line.
	// Capability: terminal.commands (high risk).
	CommandStarted Kinds = 1 << iota
	// RecordingResized: a recorded pane changed size.
	// Capability: terminal.record.
	RecordingResized
	// DetailedLoss: every loss, of the 1.0 kinds too, arrives as Lost here
	// with its reason instead of events.Lost. Capability: none.
	DetailedLoss
	// CapabilityUse: CapabilitySummary events.
	// Capability: plugins.capability-log (high risk).
	CapabilityUse
)

// SetRecording switches recording of a pane on or off (the pane shows its
// mark; its output reaches subscribers of events.Recording).
// Capability: terminal.record (high risk).
func SetRecording(pane types.PaneID, on bool) error {
	return conv.Unit(wt.SetRecording(pane, on))
}

// Subscribe replaces the subscription to the 1.1 kinds; panes limits the
// pane-scoped kinds (nil: every pane). A kind without its capability fails
// the whole call with Denied.
func Subscribe(kinds Kinds, panes []types.PaneID) error {
	return conv.Unit(wt.Subscribe(uint8(kinds), conv.Opt(ptrIfNotNil(panes))))
}

func ptrIfNotNil(p []types.PaneID) *[]types.PaneID {
	if p == nil {
		return nil
	}
	return &p
}

// LossReason says why events were dropped.
type LossReason uint8

// The reasons, in WIT order.
const (
	// QueueFull: the plugin did not keep up.
	QueueFull LossReason = iota
	// PluginInactive: the plugin was disabled, unloaded or restarting.
	PluginInactive
	// HostLimit: the host could not produce them.
	HostLimit
)

// Event is one of CommandStart, RecordingResize, Lost and CapabilitySummary.
type Event interface{ isEvent() }

// CommandStart: a command started (untrusted, from the program side).
type CommandStart struct {
	Pane        types.PaneID
	Tab         types.TabID
	Window      types.WindowID
	CommandLine *string
	Cwd         *string
	Started     types.TimestampMs
}

// RecordingResize: a recorded pane changed size, at OffsetMs since its
// recording started (the clock of events.Recorded).
type RecordingResize struct {
	Pane       types.PaneID
	OffsetMs   uint64
	Rows, Cols uint16
}

// Lost: events were dropped.
type Lost struct {
	Kinds  events.Kinds
	Kinds2 Kinds
	Count  uint64
	Reason LossReason
}

// Use is one plugin's use of one capability since the previous summary.
type Use struct {
	Plugin, Capability string
	Used, Denied       uint32
	First, Last        types.TimestampMs
}

// CapabilitySummary lists capability use of every plugin.
type CapabilitySummary struct{ Uses []Use }

func (CommandStart) isEvent()      {}
func (RecordingResize) isEvent()   {}
func (Lost) isEvent()              {}
func (CapabilitySummary) isEvent() {}

// FromWIT converts the generated variant (used by package plugin).
func FromWIT(e wtg.TerminalEvent) Event {
	switch e.Tag() {
	case wtg.TerminalEvent_CommandStarted:
		c := e.CommandStarted()
		return CommandStart{Pane: c.Pane, Tab: c.Tab, Window: c.Window, CommandLine: conv.Ptr(c.CommandLine), Cwd: conv.Ptr(c.Cwd), Started: c.Started}
	case wtg.TerminalEvent_RecordingResized:
		r := e.RecordingResized()
		return RecordingResize{Pane: r.Pane, OffsetMs: r.OffsetMs, Rows: r.Rows, Cols: r.Cols}
	case wtg.TerminalEvent_Lost:
		l := e.Lost()
		return Lost{Kinds: events.Kinds(l.Kinds), Kinds2: Kinds(l.Kinds2), Count: l.Count, Reason: LossReason(l.Reason)}
	case wtg.TerminalEvent_CapabilitySummary:
		var uses []Use
		for _, u := range e.CapabilitySummary() {
			uses = append(uses, Use{Plugin: u.Plugin, Capability: u.Capability, Used: u.Used, Denied: u.Denied, First: u.First, Last: u.Last})
		}
		return CapabilitySummary{Uses: uses}
	}
	return nil
}
