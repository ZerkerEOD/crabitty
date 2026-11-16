package ui

import (
	wu "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_ui"
)

// Event is something the user did in this plugin's UI; switch on its
// concrete type.
type Event interface{ isEvent() }

// Confirmed answers a Confirm prompt.
type Confirmed struct {
	Prompt PromptID
	Yes    bool
}

// TextEntered answers a TextPrompt.
type TextEntered struct {
	Prompt PromptID
	Text   string
}

// Picked answers a Pick prompt with the chosen item's ID.
type Picked struct {
	Prompt PromptID
	Item   string
}

// Cancelled: a prompt or file dialog was dismissed without an answer.
type Cancelled struct{ Prompt PromptID }

// ButtonPressed: a panel button was pressed.
type ButtonPressed struct {
	Panel  string
	Button string
}

// RowActivated: a list row was activated, with a row action's id or ""
// for Enter or double-click.
type RowActivated struct {
	Panel  string
	Row    string
	Action string
}

// FieldValue is one submitted form field.
type FieldValue struct{ ID, Value string }

// FormSubmitted: a form was submitted with a button.
type FormSubmitted struct {
	Panel  string
	Button string
	// Values in field order.
	Values []FieldValue
}

// Value returns a submitted field's value and whether it was present.
func (f FormSubmitted) Value(id string) (string, bool) {
	for _, v := range f.Values {
		if v.ID == id {
			return v.Value, true
		}
	}
	return "", false
}

// PanelClosed: the user closed a panel.
type PanelClosed struct{ Panel string }

// FileChosen answers ChooseFile; Handle names the file in package files.
type FileChosen struct {
	Prompt PromptID
	Handle uint64
}

func (Confirmed) isEvent()     {}
func (TextEntered) isEvent()   {}
func (Picked) isEvent()        {}
func (Cancelled) isEvent()     {}
func (ButtonPressed) isEvent() {}
func (RowActivated) isEvent()  {}
func (FormSubmitted) isEvent() {}
func (PanelClosed) isEvent()   {}
func (FileChosen) isEvent()    {}

// FromWIT converts a generated UI event (used by package plugin).
func FromWIT(e wu.UiEvent) Event {
	switch e.Tag() {
	case wu.UiEvent_Confirmed:
		t := e.Confirmed()
		return Confirmed{t.F0, t.F1}
	case wu.UiEvent_Text:
		t := e.Text()
		return TextEntered{t.F0, t.F1}
	case wu.UiEvent_Picked:
		t := e.Picked()
		return Picked{t.F0, t.F1}
	case wu.UiEvent_Cancelled:
		return Cancelled{e.Cancelled()}
	case wu.UiEvent_Button:
		t := e.Button()
		return ButtonPressed{t.F0, t.F1}
	case wu.UiEvent_Row:
		r := e.Row()
		return RowActivated{r.Panel, r.Row, r.Action}
	case wu.UiEvent_Submitted:
		f := e.Submitted()
		vals := make([]FieldValue, len(f.Values))
		for i, v := range f.Values {
			vals[i] = FieldValue{v.F0, v.F1}
		}
		return FormSubmitted{f.Panel, f.Button, vals}
	case wu.UiEvent_PanelClosed:
		return PanelClosed{e.PanelClosed()}
	case wu.UiEvent_FileChosen:
		t := e.FileChosen()
		return FileChosen{t.F0, t.F1}
	}
	return nil
}
