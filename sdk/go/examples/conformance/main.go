// Command conformance is the Go WIT conformance plugin (plugins spec
// 14.3), the twin of sdk/rust/conformance: both write every result as a
// log line `C <step> <result>` in the same text form, and the testkit's
// conformance test checks that the two logs are identical and right.
//
// Forms: `ok`, `ok <value>`, `err <error>`; lists joined with `|`; a
// missing option is `-`; panes are
// `<id>:<title>:<cwd>:<foreground>:<rows>x<cols>:<focused>:<opened-by-caller>`.
package main

import (
	"fmt"
	"sort"
	"strconv"
	"strings"

	"github.com/ZerkerEOD/crabitty/sdk/go/host/clipboard"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/events"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/files"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/log"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/net"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/palette"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/profiles"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/secrets"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/settings"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/storage"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/terminal"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/timers"
	"github.com/ZerkerEOD/crabitty/sdk/go/host/ui"
	"github.com/ZerkerEOD/crabitty/sdk/go/plugin"
)

var (
	lastPrompt ui.PromptID
	state      []byte
)

func emit(step, s string) { log.Info("C " + step + " " + s) }

func res(v string, err error) string {
	if err != nil {
		return "err " + err.Error()
	}
	if v == "" {
		return "ok"
	}
	return "ok " + v
}

func unit(err error) string { return res("", err) }

func o(s *string) string {
	if s == nil {
		return "-"
	}
	return *s
}

func pane(p terminal.PaneInfo) string {
	return fmt.Sprintf("%d:%s:%s:%s:%dx%d:%t:%t", p.ID, p.Title, o(p.Cwd), o(p.Foreground), p.Rows, p.Cols, p.Focused, p.OpenedByCaller)
}

func kinds(spec string) events.Kinds {
	var k events.Kinds
	for _, name := range strings.Split(spec, ",") {
		switch name {
		case "panes":
			k |= events.Panes
		case "pane-state":
			k |= events.PaneState
		case "commands":
			k |= events.Commands
		case "output":
			k |= events.Output
		case "bell":
			k |= events.Bell
		case "settings":
			k |= events.Settings
		case "appearance":
			k |= events.Appearance
		case "recording":
			k |= events.Recording
		}
	}
	return k
}

func optInt[T int32 | uint64](p *T) string {
	if p == nil {
		return "-"
	}
	return fmt.Sprint(*p)
}

func event(e events.Event) string {
	switch e := e.(type) {
	case events.PaneOpened:
		return fmt.Sprintf("pane-opened %d", e.Pane.ID)
	case events.PaneClosed:
		return fmt.Sprintf("pane-closed %d", e.Pane)
	case events.PaneFocused:
		return fmt.Sprintf("pane-focused %d", e.Pane)
	case events.TitleChanged:
		return fmt.Sprintf("title %d %s", e.Pane, e.Title)
	case events.CwdChanged:
		return fmt.Sprintf("cwd %d %s", e.Pane, e.Cwd)
	case events.CommandFinished:
		c := e.Command
		return fmt.Sprintf("command %d %s %s %s %s", c.Pane, o(c.CommandLine), o(c.Cwd), optInt(c.ExitCode), optInt(c.DurationMs))
	case events.OutputLines:
		return fmt.Sprintf("output %d %s", e.Pane, strings.Join(e.Lines, "|"))
	case events.BellRang:
		return fmt.Sprintf("bell %d", e.Pane)
	case events.SettingsChanged:
		return "settings"
	case events.AppearanceChanged:
		return fmt.Sprintf("appearance %t", e.Dark)
	case events.Lost:
		return fmt.Sprintf("lost %d %d", e.Kinds, e.Count)
	case events.Recorded:
		return fmt.Sprintf("recorded %d %d", e.Pane, len(e.Data))
	case events.RecordingChanged:
		return fmt.Sprintf("recording %d %d %d %t", e.Pane, e.Rows, e.Cols, e.On)
	}
	return "unknown"
}

func num(s string) uint64 {
	n, _ := strconv.ParseUint(s, 10, 64)
	return n
}

func prompt(id ui.PromptID, err error) string {
	if err == nil {
		lastPrompt = id
	}
	return res(strconv.FormatUint(id, 10), err)
}

func joinPanes(ps []terminal.PaneInfo) string {
	s := make([]string, len(ps))
	for i, p := range ps {
		s[i] = pane(p)
	}
	return strings.Join(s, "|")
}

func step(name, arg string) error {
	var out string
	switch name {
	case "log":
		log.Trace("trace line")
		log.Debug("debug line")
		log.Info("info line")
		log.Warn("warn line")
		log.Error("error line")
		out = "ok"
	case "list-panes":
		ps, err := terminal.ListPanes()
		out = res(joinPanes(ps), err)
	case "pane":
		p, err := terminal.Pane(num(arg))
		if err != nil {
			out = res("", err)
		} else {
			out = res(pane(p), nil)
		}
	case "focused":
		p, ok, err := terminal.FocusedPane()
		v := "-"
		if ok {
			v = strconv.FormatUint(p.ID, 10)
		}
		out = res(v, err)
	case "focus":
		out = unit(terminal.Focus(num(arg)))
	case "read-rows":
		rows, err := terminal.ReadRows(num(arg), 0, 2)
		out = res(strings.Join(rows, "|"), err)
	case "send-text":
		out = unit(terminal.SendText(num(arg), "echo hi\n", terminal.Typed))
	case "open":
		id, err := terminal.Open(terminal.OpenRequest{Argv: []string{"ssh", "--", "host"}, Placement: terminal.SplitRight})
		out = res(strconv.FormatUint(id, 10), err)
	case "open-sh":
		id, err := terminal.Open(terminal.OpenRequest{Argv: []string{"sh"}})
		out = res(strconv.FormatUint(id, 10), err)
	case "profiles":
		out = unit(profiles.Set([]profiles.Profile{{Name: "web1", Argv: []string{"ssh", "--", "web1"}}}))
	case "subscribe":
		out = unit(events.Subscribe(kinds(arg), nil))
	case "unsubscribe":
		out = unit(events.Subscribe(0, nil))
	case "notify":
		out = unit(ui.Notify("Title", "Body", ui.Critical))
	case "status":
		out = unit(ui.SetStatus("count", nil, ui.Status{Text: "3 failed", Tooltip: "tip", Action: "other", Tone: ui.Warning}))
	case "status-hide":
		out = unit(ui.HideStatus("count", nil))
	case "status-undeclared":
		out = unit(ui.SetStatus("nope", nil, ui.Status{Text: "x"}))
	case "confirm":
		out = prompt(ui.Confirm{Title: "Sure?", Detail: "detail", AcceptLabel: "Yes", Destructive: true}.Open())
	case "text":
		out = prompt(ui.TextPrompt{Label: "Name", Initial: "x"}.Open())
	case "pick":
		out = prompt(ui.Pick{Items: []ui.PickItem{{ID: "a", Title: "Alpha", Detail: "first"}, {ID: "b", Title: "Beta", Keywords: "second"}}}.Open())
	case "close-prompt":
		out = unit(ui.ClosePrompt(lastPrompt))
	case "panel-text":
		out = unit(ui.TextPanel{ID: "main", Title: "Report", Text: "line 1\nline 2", Buttons: []ui.Button{{ID: "ok", Label: "OK"}}}.Show())
	case "panel-list":
		out = unit(ui.ListPanel{
			ID: "main", Title: "Hosts",
			Rows: []ui.Row{
				{ID: "r1", Title: "one", Detail: "d", Group: "g", Badges: []string{"b"}},
				{ID: "r2", Title: "two", Tone: ui.ErrorTone},
			},
			RowActions: []ui.Button{{ID: "open", Label: "Open"}},
			Buttons:    []ui.Button{{ID: "close", Label: "Close"}},
		}.Show())
	case "panel-form":
		out = unit(ui.FormPanel{
			ID: "main", Title: "Form",
			Fields: []ui.Field{
				{ID: "name", Label: "Name", Value: "x", Help: "h"},
				{ID: "pw", Label: "Password", Kind: ui.SecretKind()},
				{ID: "notes", Label: "Notes", Kind: ui.MultilineKind(), Value: "a\nb"},
				{ID: "on", Label: "On", Kind: ui.ToggleKind(), Value: "true"},
				{ID: "n", Label: "N", Kind: ui.IntegerKind(1, 9), Value: "5"},
				{ID: "c", Label: "C", Kind: ui.ChoiceKind(ui.Choice{Value: "a", Label: "A"}, ui.Choice{Value: "b", Label: "B"}), Value: "a", Error: "e"},
			},
			Buttons: []ui.Button{{ID: "save", Label: "Save"}},
		}.Show())
	case "panel-undeclared":
		out = unit(ui.TextPanel{ID: "nope", Title: "x"}.Show())
	case "close-panel":
		out = unit(ui.ClosePanel("main"))
	case "choose-file":
		id, err := ui.ChooseFile(ui.OpenFile, "Pick a file", "a.txt")
		out = res(strconv.FormatUint(id, 10), err)
	case "files-bad":
		b, err := files.Read(999)
		out = res(strconv.Itoa(len(b)), err)
	case "palette":
		out = unit(palette.Set([]palette.Entry{{Action: "other", Argument: "x", Title: "Other x"}}))
	case "palette-foreign":
		out = unit(palette.Set([]palette.Entry{{Action: "dev.other.plugin.x", Title: "foreign"}}))
	case "storage":
		get := func(k string) string {
			v, ok, err := storage.GetString(k)
			if !ok {
				return res("-", err)
			}
			return res(v, err)
		}
		readLen := func(p string) string {
			b, err := storage.ReadFile(p)
			return res(strconv.Itoa(len(b)), err)
		}
		lines := []struct{ sub, r string }{
			{"set", unit(storage.SetString("k1", "v1"))},
			{"set2", unit(storage.Set("k2", []byte("v2")))},
			{"get", get("k1")},
			{"keys", func() string { k, err := storage.Keys("k"); return res(strings.Join(k, "|"), err) }()},
			{"delete", unit(storage.Delete("k2"))},
			{"get-missing", get("k2")},
			{"write", unit(storage.WriteFile("dir/a.txt", []byte("one")))},
			{"append", unit(storage.AppendFile("dir/a.txt", []byte("+two")))},
			{"read", func() string { b, err := storage.ReadFile("dir/a.txt"); return res(string(b), err) }()},
			{"list-root", func() string { l, err := storage.ListDir(""); return res(strings.Join(l, "|"), err) }()},
			{"list-dir", func() string { l, err := storage.ListDir("dir"); return res(strings.Join(l, "|"), err) }()},
			{"remove", unit(storage.Remove("dir/a.txt"))},
			{"read-missing", readLen("dir/a.txt")},
			{"escape", readLen("../x")},
			{"bad-key", unit(storage.SetString("", "x"))},
		}
		for _, l := range lines {
			emit("storage."+l.sub, l.r)
		}
		out = "ok"
	case "secrets":
		get := func() string {
			v, ok, err := secrets.Get("token")
			if !ok {
				return res("-", err)
			}
			return res(v, err)
		}
		emit("secrets.set", unit(secrets.Set("token", "s3cret")))
		emit("secrets.get", get())
		emit("secrets.delete", unit(secrets.Delete("token")))
		out = get()
	case "net":
		url := arg
		if url == "" {
			url = "https://api.example.com/x"
		}
		r, err := net.Fetch(net.Request{URL: url, Headers: []net.KeyValue{{Key: "x-test", Value: "1"}}, TimeoutMs: 5000})
		ct, ok := r.Header("Content-Type")
		if !ok {
			ct = "-"
		}
		out = res(fmt.Sprintf("%d %s %s", r.Status, r.Body, ct), err)
	case "clip-write":
		out = unit(clipboard.WriteText("copied"))
	case "clip-read":
		out = res(clipboard.ReadText())
	case "timer":
		id, err := timers.After(100)
		out = res(strconv.FormatUint(id, 10), err)
	case "timer-cancel":
		id, err := timers.Every(100)
		if err == nil {
			timers.Cancel(id)
		}
		out = res(strconv.FormatUint(id, 10), err)
	case "settings":
		s, err := settings.GetAll()
		raw := make([]string, len(s))
		for i, kv := range s {
			raw[i] = kv.Key + "=" + kv.Value
		}
		out = res(fmt.Sprintf("%s label=%s limit=%d", strings.Join(raw, "|"), s.String("label", ""), s.Int("limit", -1)), err)
	case "fail":
		return fmt.Errorf("boom")
	default:
		out = "unknown step " + name
	}
	emit(name, out)
	return nil
}

func init() {
	plugin.Register(plugin.Handlers{
		Activate: func(info plugin.Activation) error {
			granted := append([]string(nil), info.Granted...)
			sort.Strings(granted)
			restored := "-"
			if info.RestoredState != nil {
				restored = string(info.RestoredState)
			}
			state = []byte("conformance-state")
			emit("activate", fmt.Sprintf("%s api=%s granted=%s restored=%s has-notify=%t",
				info.Reason, info.APIVersion, strings.Join(granted, ","), restored, info.Has("ui.notify")))
			return nil
		},
		Deactivate: func() { emit("deactivate", "ok") },
		Actions: map[string]plugin.ActionFunc{
			"step": func(arg *string, _ plugin.ActionContext) error {
				a := ""
				if arg != nil {
					a = *arg
				}
				name, rest, _ := strings.Cut(a, ":")
				return step(name, rest)
			},
			"other": func(_ *string, ctx plugin.ActionContext) error {
				emit("other", fmt.Sprintf("window=%s pane=%s", optInt(ctx.Window), optInt(ctx.Pane)))
				return nil
			},
		},
		OnEvents: func(batch []events.Event) {
			for _, e := range batch {
				emit("event", event(e))
			}
		},
		OnTimer: func(id uint64) { emit("timer-fired", strconv.FormatUint(id, 10)) },
		OnUI: func(e ui.Event) {
			var s string
			switch e := e.(type) {
			case ui.Confirmed:
				s = fmt.Sprintf("confirmed %d %t", e.Prompt, e.Yes)
			case ui.TextEntered:
				s = fmt.Sprintf("text %d %s", e.Prompt, e.Text)
			case ui.Picked:
				s = fmt.Sprintf("picked %d %s", e.Prompt, e.Item)
			case ui.Cancelled:
				s = fmt.Sprintf("cancelled %d", e.Prompt)
			case ui.ButtonPressed:
				s = fmt.Sprintf("button %s %s", e.Panel, e.Button)
			case ui.RowActivated:
				s = fmt.Sprintf("row %s %s %s", e.Panel, e.Row, e.Action)
			case ui.FormSubmitted:
				vals := make([]string, len(e.Values))
				for i, v := range e.Values {
					vals[i] = v.ID + "=" + v.Value
				}
				name, ok := e.Value("name")
				if !ok {
					name = "-"
				}
				s = fmt.Sprintf("submitted %s %s %s name=%s", e.Panel, e.Button, strings.Join(vals, "|"), name)
			case ui.PanelClosed:
				s = "panel-closed " + e.Panel
			case ui.FileChosen:
				b, err := files.Read(e.Handle)
				emit("file-read", res(string(b), err))
				emit("file-write", unit(files.Write(e.Handle, []byte("written"))))
				s = fmt.Sprintf("file-chosen %d", e.Prompt)
			}
			emit("ui", s)
		},
		SaveState: func() []byte { return state },
	})
}

func main() {}
