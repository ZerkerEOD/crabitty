// Package ui shows things without native UI code (WIT interface `ui`,
// spec 6.6): notifications, status items, prompts, panels and the file
// dialog. The host draws all of it; plugins send plain text only. Strings
// over their limits are cut, control and bidirectional-formatting
// characters are removed, and everything carries the plugin's name.
//
// Answers to prompts and panel interactions arrive as Event values through
// the OnUI handler of plugin.Handlers.
package ui

import (
	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	wu "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_ui"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Tone is a visual weight.
type Tone uint8

// Tones, in declaration order.
const (
	Normal Tone = iota
	Accent
	Warning
	ErrorTone
)

// Urgency is a desktop notification's urgency.
type Urgency uint8

// Urgencies, in declaration order.
const (
	Low Urgency = iota
	NormalUrgency
	Critical
)

// PromptID identifies an open prompt or file dialog.
type PromptID = uint64

// Notify shows a desktop notification through the core's notification
// policy and rate limits (title at most 64 characters, body 256).
// Capability: ui.notify.
func Notify(title, body string, urgency Urgency) error {
	return conv.Unit(wu.Notify(title, body, uint8(urgency)))
}

// Status is a status-bar segment's content.
type Status struct {
	// Text: at most 48 characters.
	Text string
	// Tooltip: at most 256 characters ("" = none).
	Tooltip string
	// Action: one of this plugin's actions run on click, with an optional
	// `:argument` ("" = none).
	Action string
	Tone   Tone
}

// SetStatus sets a status item the manifest declares, in one window or
// (window nil) every window. At most 10 updates per second per item; more
// are coalesced. Capability: ui.status.
func SetStatus(item string, window *types.WindowID, s Status) error {
	st := wu.Status{Text: s.Text, Tooltip: conv.OptStr(s.Tooltip), Action: conv.OptStr(s.Action), Tone: uint8(s.Tone)}
	return conv.Unit(wu.SetStatus(item, conv.Opt(window), witTypes.Some(st)))
}

// HideStatus hides a status item in one window or (nil) every window.
// Capability: ui.status.
func HideStatus(item string, window *types.WindowID) error {
	return conv.Unit(wu.SetStatus(item, conv.Opt(window), witTypes.None[wu.Status]()))
}

// Confirm asks a yes/no question in a native dialog. The answer arrives as
// Confirmed (or Cancelled). Capability: ui.prompt.
type Confirm struct {
	Title       string
	Detail      string
	AcceptLabel string
	Destructive bool
	// Window: where to ask (nil = the focused window).
	Window *types.WindowID
}

// Open opens the prompt. At most one prompt per plugin per window; opening
// another cancels the first.
func (c Confirm) Open() (PromptID, error) {
	p := wu.MakePromptConfirm(wu.ConfirmPrompt{Title: c.Title, Detail: c.Detail, AcceptLabel: c.AcceptLabel, Destructive: c.Destructive})
	return conv.Result(wu.OpenPrompt(conv.Opt(c.Window), p))
}

// TextPrompt asks for one line of text in the palette's prompt line. The
// answer arrives as TextEntered (or Cancelled). Capability: ui.prompt.
type TextPrompt struct {
	Label   string
	Initial string
	// Secret: not echoed and never logged.
	Secret bool
	Window *types.WindowID
}

// Open opens the prompt.
func (t TextPrompt) Open() (PromptID, error) {
	p := wu.MakePromptText(wu.TextPrompt{Label: t.Label, Initial: t.Initial, Secret: t.Secret})
	return conv.Result(wu.OpenPrompt(conv.Opt(t.Window), p))
}

// PickItem is one choice of a Pick prompt.
type PickItem struct {
	// ID is returned in Picked; at most 256 bytes.
	ID string
	// Title: at most 128 characters.
	Title string
	// Detail is shown dimmed ("" = none).
	Detail string
	// Keywords are matched by the filter but not shown.
	Keywords string
}

// Pick asks the user to choose one of at most 10000 items (the palette,
// fuzzy-filtered). The answer arrives as Picked (or Cancelled).
// Capability: ui.prompt.
type Pick struct {
	Items  []PickItem
	Window *types.WindowID
}

// Open opens the prompt.
func (p Pick) Open() (PromptID, error) {
	items := make([]wu.PickItem, len(p.Items))
	for i, it := range p.Items {
		items[i] = wu.PickItem{Id: it.ID, Title: it.Title, Detail: conv.OptStr(it.Detail), Keywords: it.Keywords}
	}
	return conv.Result(wu.OpenPrompt(conv.Opt(p.Window), wu.MakePromptPick(items)))
}

// ClosePrompt closes a prompt that has not been answered (the plugin then
// gets Cancelled). Capability: ui.prompt.
func ClosePrompt(id PromptID) error {
	return conv.Unit(wu.ClosePrompt(id))
}

// Button is a button under a panel (or a row action of a list panel).
type Button struct {
	// ID is returned in events; at most 64 bytes.
	ID string
	// Label: at most 32 characters.
	Label string
	Tone  Tone
}

func buttons(in []Button) []wu.Button {
	out := make([]wu.Button, len(in))
	for i, b := range in {
		out[i] = wu.Button{Id: b.ID, Label: b.Label, Tone: uint8(b.Tone)}
	}
	return out
}

// TextPanel is plain text shown in the terminal font (up to 1 MiB): a
// diff, a log, a report. Capability: ui.panel, for a panel the manifest
// declares.
type TextPanel struct {
	// ID: the panel's id in the manifest's [[panels]].
	ID      string
	Window  *types.WindowID
	Title   string
	Text    string
	Buttons []Button
}

// Show opens the panel or replaces its content.
func (p TextPanel) Show() error {
	return conv.Unit(wu.ShowTextPanel(p.ID, conv.Opt(p.Window), p.Title, p.Text, buttons(p.Buttons)))
}

// Row is a row of a list panel.
type Row struct {
	// ID is returned in RowActivated; unique in the list, at most 256 bytes.
	ID     string
	Title  string
	Detail string
	// Group: rows of a group are shown together under this heading.
	Group string
	// Badges: at most 4, 16 characters each.
	Badges []string
	Tone   Tone
}

// ListPanel is a filterable, grouped list (at most 10000 rows) with row
// actions. Capability: ui.panel.
type ListPanel struct {
	ID     string
	Window *types.WindowID
	Title  string
	Rows   []Row
	// RowActions are offered for every row; their ids come back in
	// RowActivated.Action.
	RowActions []Button
	Buttons    []Button
}

// Show opens the panel or replaces its content.
func (p ListPanel) Show() error {
	rows := make([]wu.ListRow, len(p.Rows))
	for i, r := range p.Rows {
		b := r.Badges
		if b == nil {
			b = []string{}
		}
		rows[i] = wu.ListRow{Id: r.ID, Title: r.Title, Detail: conv.OptStr(r.Detail), Group: conv.OptStr(r.Group), Badges: b, Tone: uint8(r.Tone)}
	}
	return conv.Unit(wu.ShowListPanel(p.ID, conv.Opt(p.Window), p.Title, rows, buttons(p.RowActions), buttons(p.Buttons)))
}

// FieldKind is the widget of a form field; build one with TextKind,
// SecretKind, MultilineKind, ToggleKind, IntegerKind or ChoiceKind.
type FieldKind struct {
	k   wu.FieldKind
	set bool
}

// TextKind is one line of text.
func TextKind() FieldKind { return FieldKind{wu.MakeFieldKindText(false), true} }

// SecretKind is one line of hidden text.
func SecretKind() FieldKind { return FieldKind{wu.MakeFieldKindText(true), true} }

// MultilineKind is several lines of text.
func MultilineKind() FieldKind { return FieldKind{wu.MakeFieldKindMultiline(), true} }

// ToggleKind is on/off (values "true" and "false").
func ToggleKind() FieldKind { return FieldKind{wu.MakeFieldKindToggle(), true} }

// IntegerKind is a whole number in min..=max.
func IntegerKind(min, max int64) FieldKind {
	return FieldKind{wu.MakeFieldKindInteger(witTypes.Tuple2[int64, int64]{F0: min, F1: max}), true}
}

// Choice is one value of a ChoiceKind.
type Choice struct{ Value, Label string }

// ChoiceKind is one of these values.
func ChoiceKind(choices ...Choice) FieldKind {
	c := make([]witTypes.Tuple2[string, string], len(choices))
	for i, ch := range choices {
		c[i] = witTypes.Tuple2[string, string]{F0: ch.Value, F1: ch.Label}
	}
	return FieldKind{wu.MakeFieldKindChoice(c), true}
}

// Field is a form field.
type Field struct {
	// ID is the key in FormSubmitted.Values; at most 64 bytes.
	ID    string
	Label string
	Help  string
	// Kind defaults to TextKind.
	Kind FieldKind
	// Value is the current value as text ("true"/"false" for toggles).
	Value string
	// Error is a validation message shown under the field.
	Error string
}

// FormPanel is a form (at most 64 fields); a button submits it as
// FormSubmitted with every field's value. Capability: ui.panel.
type FormPanel struct {
	ID      string
	Window  *types.WindowID
	Title   string
	Fields  []Field
	Buttons []Button
}

// Show opens the panel or replaces its content.
func (p FormPanel) Show() error {
	fields := make([]wu.Field, len(p.Fields))
	for i, f := range p.Fields {
		k := f.Kind.k
		if !f.Kind.set {
			k = wu.MakeFieldKindText(false)
		}
		fields[i] = wu.Field{Id: f.ID, Label: f.Label, Help: conv.OptStr(f.Help), Kind: k, Value: f.Value, Error: conv.OptStr(f.Error)}
	}
	return conv.Unit(wu.ShowFormPanel(p.ID, conv.Opt(p.Window), p.Title, fields, buttons(p.Buttons)))
}

// ClosePanel closes a panel. Capability: ui.panel.
func ClosePanel(id string) error {
	return conv.Unit(wu.ClosePanel(id))
}

// FileDialogMode says what a file dialog is for.
type FileDialogMode uint8

// File dialog modes.
const (
	OpenFile FileDialogMode = iota
	SaveFile
)

// ChooseFile asks the user for a file with the platform's dialog. The answer
// (FileChosen) grants access to that one file through package files, for
// this session. suggestedName is a file name without directories ("" =
// none). Capability: ui.file-dialog.
func ChooseFile(mode FileDialogMode, title, suggestedName string) (PromptID, error) {
	return conv.Result(wu.ChooseFile(uint8(mode), title, conv.OptStr(suggestedName)))
}
