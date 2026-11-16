// Package events subscribes to terminal events (WIT interface `events`,
// spec 6.5). Events arrive in batches through the OnEvents handler of
// plugin.Handlers. A plugin that does not keep up loses events and is told
// so with a Lost event, never silently.
package events

import (
	"github.com/ZerkerEOD/hermitty/sdk/go/host/terminal"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	we "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
)

// Kinds is a set of event kinds (combine with |).
type Kinds uint8

// The event kinds and the capability each needs.
const (
	// Panes: opened and closed. Capability: terminal.info.
	Panes Kinds = 1 << iota
	// PaneState: focus, title and working-directory changes.
	// Capability: terminal.info.
	PaneState
	// Commands: finished commands (OSC 133), including the command line.
	// Capability: terminal.commands (high risk).
	Commands
	// Output: completed output lines. Capability: scrollback.read (high risk).
	Output
	// Bell. Capability: terminal.info.
	Bell
	// Settings: this plugin's settings changed. Capability: none.
	Settings
	// Appearance: theme or light/dark changed. Capability: none.
	Appearance
	// Recording: raw output of panes the user records.
	// Capability: terminal.record (high risk).
	Recording
)

// Subscribe replaces this plugin's subscription. panes limits the
// pane-scoped kinds to these panes (nil = all panes). A kind without its
// capability fails the whole call with Denied.
func Subscribe(kinds Kinds, panes []types.PaneID) error {
	return conv.Unit(we.Subscribe(uint8(kinds), conv.Opt(ptrIfNotNil(panes))))
}

func ptrIfNotNil(p []types.PaneID) *[]types.PaneID {
	if p == nil {
		return nil
	}
	return &p
}

// Event is one event; switch on its concrete type.
type Event interface{ isEvent() }

// PaneOpened: a pane opened.
type PaneOpened struct{ Pane terminal.PaneInfo }

// PaneClosed: a pane closed.
type PaneClosed struct{ Pane types.PaneID }

// PaneFocused: a pane got focus.
type PaneFocused struct{ Pane types.PaneID }

// TitleChanged: a pane's title changed (untrusted text).
type TitleChanged struct {
	Pane  types.PaneID
	Title string
}

// CwdChanged: a pane's OSC 7 directory changed (untrusted text).
type CwdChanged struct {
	Pane types.PaneID
	Cwd  string
}

// Command is a finished command. Everything here came from the program
// side and is untrusted.
type Command struct {
	Pane   types.PaneID
	Tab    types.TabID
	Window types.WindowID
	// CommandLine as shown between OSC 133 B and C, at most 4 KiB.
	CommandLine *string
	// Cwd when it started (OSC 7).
	Cwd *string
	// ExitCode from OSC 133 D.
	ExitCode *int32
	// Started: wall clock at C, if seen.
	Started *types.TimestampMs
	// Finished: wall clock at D.
	Finished types.TimestampMs
	// DurationMs: monotonic C-to-D duration, if C was seen.
	DurationMs *uint64
}

// CommandFinished: a command finished.
type CommandFinished struct{ Command Command }

// OutputLines: completed lines of one pane, oldest first (each at most
// 4 KiB).
type OutputLines struct {
	Pane  types.PaneID
	Lines []string
}

// BellRang: the bell rang in a pane.
type BellRang struct{ Pane types.PaneID }

// SettingsChanged: this plugin's settings changed.
type SettingsChanged struct{}

// AppearanceChanged: the effective appearance changed.
type AppearanceChanged struct{ Dark bool }

// Lost: events of these kinds were dropped.
type Lost struct {
	Kinds Kinds
	Count uint64
}

// Recorded: raw output of a recorded pane (untrusted bytes, at most 64 KiB).
type Recorded struct {
	Pane types.PaneID
	// OffsetMs: monotonic milliseconds since recording of the pane started.
	OffsetMs uint64
	Data     []byte
}

// RecordingChanged: recording of a pane started or stopped.
type RecordingChanged struct {
	Pane       types.PaneID
	Rows, Cols uint16
	On         bool
}

func (PaneOpened) isEvent()        {}
func (PaneClosed) isEvent()        {}
func (PaneFocused) isEvent()       {}
func (TitleChanged) isEvent()      {}
func (CwdChanged) isEvent()        {}
func (CommandFinished) isEvent()   {}
func (OutputLines) isEvent()       {}
func (BellRang) isEvent()          {}
func (SettingsChanged) isEvent()   {}
func (AppearanceChanged) isEvent() {}
func (Lost) isEvent()              {}
func (Recorded) isEvent()          {}
func (RecordingChanged) isEvent()  {}

// FromWIT converts a generated event (used by package plugin).
func FromWIT(e we.Event) Event {
	switch e.Tag() {
	case we.Event_PaneOpened:
		return PaneOpened{terminal.FromWIT(e.PaneOpened())}
	case we.Event_PaneClosed:
		return PaneClosed{e.PaneClosed()}
	case we.Event_PaneFocused:
		return PaneFocused{e.PaneFocused()}
	case we.Event_TitleChanged:
		t := e.TitleChanged()
		return TitleChanged{t.F0, t.F1}
	case we.Event_CwdChanged:
		t := e.CwdChanged()
		return CwdChanged{t.F0, t.F1}
	case we.Event_CommandFinished:
		c := e.CommandFinished()
		return CommandFinished{Command{
			Pane: c.Pane, Tab: c.Tab, Window: c.Window,
			CommandLine: conv.Ptr(c.CommandLine), Cwd: conv.Ptr(c.Cwd),
			ExitCode: conv.Ptr(c.ExitCode), Started: conv.Ptr(c.Started),
			Finished: c.Finished, DurationMs: conv.Ptr(c.DurationMs),
		}}
	case we.Event_Output:
		o := e.Output()
		return OutputLines{o.Pane, o.Lines}
	case we.Event_Bell:
		return BellRang{e.Bell()}
	case we.Event_SettingsChanged:
		return SettingsChanged{}
	case we.Event_AppearanceChanged:
		return AppearanceChanged{e.AppearanceChanged()}
	case we.Event_Lost:
		l := e.Lost()
		return Lost{Kinds(l.Kinds), l.Count}
	case we.Event_Recorded:
		r := e.Recorded()
		return Recorded{r.Pane, r.OffsetMs, r.Data}
	case we.Event_RecordingChanged:
		r := e.RecordingChanged()
		return RecordingChanged{r.F0, r.F1, r.F2, r.F3}
	}
	return nil
}
