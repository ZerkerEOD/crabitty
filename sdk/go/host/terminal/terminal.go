// Package terminal reads and drives panes (WIT interface `terminal`, spec
// 6.4). Everything that comes from a pane (titles, working directories,
// text) is program-supplied and untrusted.
package terminal

import (
	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	wt "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
)

// PaneInfo is what a plugin may know about a pane.
type PaneInfo struct {
	ID     types.PaneID
	Tab    types.TabID
	Window types.WindowID
	// Title is the tab title as shown (untrusted).
	Title string
	// Cwd is the OSC 7 working directory as reported (untrusted), if any.
	Cwd *string
	// Foreground is the basename of the foreground process, if the
	// platform tells.
	Foreground *string
	// Profile is the profile the pane was opened with.
	Profile *string
	Rows    uint16
	Cols    uint16
	// Focused: the pane has keyboard focus in the focused window.
	Focused bool
	// Integrated: shell integration (OSC 133) is active.
	Integrated bool
	// OpenedByCaller: this plugin opened the pane.
	OpenedByCaller bool
}

// FromWIT converts the generated record (used by the events package).
func FromWIT(p wt.PaneInfo) PaneInfo {
	return PaneInfo{
		ID: p.Id, Tab: p.Tab, Window: p.Window, Title: p.Title,
		Cwd: conv.Ptr(p.Cwd), Foreground: conv.Ptr(p.Foreground), Profile: conv.Ptr(p.Profile),
		Rows: p.Rows, Cols: p.Cols, Focused: p.Focused, Integrated: p.Integrated,
		OpenedByCaller: p.OpenedByCaller,
	}
}

// ListPanes returns every open pane in window, tab and split order.
// Capability: terminal.info.
func ListPanes() ([]PaneInfo, error) {
	ps, err := conv.Result(wt.ListPanes())
	if err != nil {
		return nil, err
	}
	out := make([]PaneInfo, len(ps))
	for i, p := range ps {
		out[i] = FromWIT(p)
	}
	return out, nil
}

// Pane returns one pane. Capability: terminal.info.
func Pane(id types.PaneID) (PaneInfo, error) {
	p, err := conv.Result(wt.Pane(id))
	if err != nil {
		return PaneInfo{}, err
	}
	return FromWIT(p), nil
}

// FocusedPane returns the focused pane, or (PaneInfo{}, false, nil) when
// no pane has focus. Capability: terminal.info.
func FocusedPane() (PaneInfo, bool, error) {
	ps, err := ListPanes()
	if err != nil {
		return PaneInfo{}, false, err
	}
	for _, p := range ps {
		if p.Focused {
			return p, true, nil
		}
	}
	return PaneInfo{}, false, nil
}

// ReadRows returns the text of count rows of a pane, starting start rows
// above the bottom of the screen (0 = the last screen row). Wrapped rows
// are joined; at most 1000 rows and 1 MiB per call.
// Capability: scrollback.read (high risk).
func ReadRows(pane types.PaneID, start, count uint32) ([]string, error) {
	return conv.Result(wt.ReadRows(pane, start, count))
}

// SendMode says how SendText delivers text.
type SendMode uint8

const (
	// Paste: bracketed when the program enabled it; the paste
	// confirmation policy applies.
	Paste SendMode = iota
	// Typed: passed literally (no shell, no key translation).
	Typed
)

// SendText writes text to a pane's program (at most 64 KiB).
// Capability: pty.write (own panes) or pty.write:any (high risk).
func SendText(pane types.PaneID, text string, mode SendMode) error {
	return conv.Unit(wt.SendText(pane, text, uint8(mode)))
}

// Placement says where Open puts the new pane.
type Placement uint8

// Placements, in declaration order.
const (
	NewTab Placement = iota
	SplitRight
	SplitDown
	NewWindow
)

// OpenRequest describes a pane to open. Set Profile or Argv.
type OpenRequest struct {
	// Profile is a profile name (a user profile, a detected one or one this
	// plugin contributed).
	Profile string
	// Argv is an explicit program and arguments, never run through a shell;
	// only executables on the manifest's pane.open:<names> list.
	Argv []string
	// Cwd is an absolute starting directory ("" = the profile's or the
	// inherited one).
	Cwd       string
	Placement Placement
	// Window is the target window (nil = the most recently focused one).
	Window *types.WindowID
}

// Open opens a tab, split or window and returns its pane.
// Capability: pane.open (with Argv: pane.open:<executable>).
func Open(r OpenRequest) (types.PaneID, error) {
	req := wt.OpenRequest{
		Profile:   conv.OptStr(r.Profile),
		Cwd:       conv.OptStr(r.Cwd),
		Placement: uint8(r.Placement),
		Window:    conv.Opt(r.Window),
	}
	if r.Argv != nil {
		req.Argv = conv.Opt(&r.Argv)
	} else {
		req.Argv = conv.Opt[[]string](nil)
	}
	return conv.Result(wt.Open(req))
}

// Focus focuses a pane (raises its window, selects its tab).
// Capability: terminal.info.
func Focus(pane types.PaneID) error {
	return conv.Unit(wt.Focus(pane))
}
