// Package sessions lists and opens panes in sessions of the session daemon
// (WIT interface `sessions`, API 1.1; remote-sessions spec 5 and 16.2): in
// the daemon its sessions, in the GUI the sessions it is attached to.
package sessions

import (
	"github.com/ZerkerEOD/hermitty/sdk/go/host/terminal"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	ws "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_sessions"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
)

// Session is one session.
type Session struct {
	ID uint64
	// Name is user-chosen or generated (untrusted).
	Name string
	// Host is the host's label.
	Host string
	// Created is the wall clock of creation or resurrection.
	Created types.TimestampMs
	// Panes in tab order, parked panes last.
	Panes []types.PaneID
	// Clients attached now.
	Clients uint32
}

// Details is a pane with where it lives.
type Details struct {
	Info terminal.PaneInfo
	// Session is nil for a local pane of the GUI.
	Session *uint64
	// Host is the host's label for a session pane; nil for a local pane.
	Host *string
	// Pid of the pane's program on its host; nil without
	// terminal.processes or when unknown.
	Pid *uint32
}

// List returns every session. Capability: terminal.info.
func List() ([]Session, error) {
	ss, err := conv.Result(ws.ListSessions())
	if err != nil {
		return nil, err
	}
	out := make([]Session, len(ss))
	for i, s := range ss {
		out[i] = Session{ID: s.Id, Name: s.Name, Host: s.Host, Created: s.Created, Panes: s.Panes, Clients: s.Clients}
	}
	return out, nil
}

// PaneDetails returns a pane with its session, host and (with
// terminal.processes) process id. Capability: terminal.info.
func PaneDetails(pane types.PaneID) (Details, error) {
	d, err := conv.Result(ws.PaneInfo2(pane))
	if err != nil {
		return Details{}, err
	}
	return Details{Info: terminal.FromWIT(d.Info), Session: conv.Ptr(d.Session), Host: conv.Ptr(d.Host), Pid: conv.Ptr(d.Pid)}, nil
}

// OpenArgv opens a new tab in a session running argv (never through a
// shell), in cwd (absolute) when not nil. Capability: pane.open:<executable>.
func OpenArgv(session uint64, argv []string, cwd *string) (types.PaneID, error) {
	return conv.Result(ws.OpenInSession(session, ws.MakeLaunchArgv(argv), conv.Opt(cwd)))
}

// OpenProfile opens a new tab in a session with a profile of its host.
// Capability: pane.open.
func OpenProfile(session uint64, profile string, cwd *string) (types.PaneID, error) {
	return conv.Result(ws.OpenInSession(session, ws.MakeLaunchProfile(profile), conv.Opt(cwd)))
}
