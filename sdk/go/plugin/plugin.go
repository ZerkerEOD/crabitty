// Package plugin is the entry point of a Go component plugin
// (docs/plugins; the WIT world `plugin-ext`, which is `plugin` plus the API
// 1.1 interfaces of remote sessions). Register the handlers you need
// in an init function; every export has a default:
//
//	package main
//
//	import (
//		"github.com/ZerkerEOD/hermitty/sdk/go/host/ui"
//		"github.com/ZerkerEOD/hermitty/sdk/go/plugin"
//	)
//
//	func init() {
//		plugin.Register(plugin.Handlers{
//			Actions: map[string]plugin.ActionFunc{
//				"greet": func(arg *string, _ plugin.ActionContext) error {
//					who := "world"
//					if arg != nil {
//						who = *arg
//					}
//					return ui.Notify("Hello", "Hello, "+who+"!", ui.NormalUrgency)
//				},
//			},
//		})
//	}
//
//	func main() {}
//
// Build with componentize-go (see sdk/go/README.md). Host functions live in
// the packages under host/, one per WIT interface; each names the
// capability it needs. Every call into the plugin is synchronous: under
// standard Go, goroutines run inside a call but are frozen between calls,
// so use host/timers for anything periodic.
package plugin

import (
	"errors"

	witTypes "go.bytecodealliance.org/pkg/wit/types"

	"github.com/ZerkerEOD/hermitty/sdk/go/host/bus"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/channels"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/events"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/hooks"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/notify"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/terminal2"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/types"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/ui"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/conv"
	"github.com/ZerkerEOD/hermitty/sdk/go/internal/registry"

	wcg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_channels_guest"
	we "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events"
	weg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_events2_guest"
	wg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_guest"
	whg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_hooks_guest"
	wn "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_notify_channel"
	wtg "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_terminal2_guest"
	wu "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/imports/hermitty_plugin_ui"

	// The generated export glue: linking this package makes the
	// component export the `guest` interface.
	_ "github.com/ZerkerEOD/hermitty/sdk/go/internal/bindings/exports/wit_exports"
)

// APIVersion is the WIT package version these bindings were generated
// from.
const APIVersion = "1.0.0-draft.1"

// Activation says why the plugin is being activated.
type Activation struct {
	// Reason is the activation event as written in the manifest
	// (`onCommand:<name>`, `onStartupFinished`, ...).
	Reason string
	// APIVersion is the host's API version.
	APIVersion string
	// HostVersion is the application's version.
	HostVersion string
	// Granted lists the capabilities granted for this activation.
	Granted []string
	// RestoredState is what SaveState returned before a developer-mode
	// reload (nil when there is none).
	RestoredState []byte
}

// Has reports whether a capability (a manifest string such as
// "ui.notify") is granted.
func (a Activation) Has(capability string) bool {
	for _, g := range a.Granted {
		if g == capability {
			return true
		}
	}
	return false
}

// ActionContext says where an action was invoked from.
type ActionContext struct {
	Window *types.WindowID
	Pane   *types.PaneID
}

// ActionFunc runs one action; arg is nil when the action ran without an
// argument. A returned error is shown to the user as a banner.
type ActionFunc func(arg *string, ctx ActionContext) error

// Handlers are the plugin's exports. Leave a field nil for the default.
type Handlers struct {
	// Activate is the first call of an instance: subscribe to events and set
	// up here. An error deactivates the plugin and is shown on its page.
	Activate func(Activation) error
	// Deactivate is the last call of an instance (not guaranteed: a crashed
	// or killed plugin gets none).
	Deactivate func()
	// Actions run the manifest's actions, keyed by action name (the
	// `name` of [[actions]], without the plugin id).
	Actions map[string]ActionFunc
	// RunAction runs actions that are not in Actions (default: an error).
	RunAction func(name string, arg *string, ctx ActionContext) error
	// OnEvents receives subscribed events, oldest first.
	OnEvents func([]events.Event)
	// OnTimer reports a fired timer.
	OnTimer func(id uint64)
	// OnUI reports prompt answers and panel use.
	OnUI func(ui.Event)
	// SaveState returns state for the next instance after a developer-mode
	// reload (at most 1 MiB; nil = nothing to keep).
	SaveState func() []byte
	// OnURI receives a link with one of the plugin's `onUri:<scheme>`
	// schemes that the user opened (untrusted text from a program's output,
	// at most 2048 bytes). A returned error is shown as a banner. Default:
	// the link is refused, so a plugin declaring `onUri:` must set it.
	OnURI func(uri string) error

	// API 1.1 (remote sessions). Defaults: nothing happens, hooks get no
	// decision, channel kinds are refused.

	// OnBusEvents receives bus events of bus.Subscribe, oldest first;
	// dropped counts events lost since the previous batch.
	OnBusEvents func(batch []bus.Event, dropped uint64)
	// OnHook answers a hook call (session daemon; [[hook]]).
	OnHook func(hooks.Call) hooks.Answer
	// OnChannel receives channel events.
	OnChannel func(channels.Event)
	// ValidateChannel checks a notification channel's options for one of
	// the manifest's [[channel_kind]]s.
	ValidateChannel func(kind, optionsJSON string) error
	// Deliver delivers one event to one configured channel; return a
	// *notify.Error to say whether to retry.
	Deliver func(notify.Delivery) (notify.Delivered, error)
	// OnTerminalEvents receives events of terminal2.Subscribe.
	OnTerminalEvents func([]terminal2.Event)
}

var unit = witTypes.Unit{}

func result(err error) witTypes.Result[witTypes.Unit, string] {
	if err != nil {
		return witTypes.Err[witTypes.Unit, string](err.Error())
	}
	return witTypes.Ok[witTypes.Unit, string](unit)
}

// Register installs the handlers. Call it once, from an init function.
func Register(h Handlers) {
	registry.Current = &registry.Exports{
		Activate: func(info wg.Activation) witTypes.Result[witTypes.Unit, string] {
			if h.Activate == nil {
				return result(nil)
			}
			var restored []byte
			if info.RestoredState.IsSome() {
				restored = info.RestoredState.Some()
			}
			return result(h.Activate(Activation{
				Reason: info.Reason, APIVersion: info.ApiVersion, HostVersion: info.HostVersion,
				Granted: info.Granted, RestoredState: restored,
			}))
		},
		Deactivate: h.Deactivate,
		RunAction: func(id string, arg witTypes.Option[string], c wg.ActionContext) witTypes.Result[witTypes.Unit, string] {
			ctx := ActionContext{Window: conv.Ptr(c.Window), Pane: conv.Ptr(c.Pane)}
			a := conv.Ptr(arg)
			if f, ok := h.Actions[id]; ok {
				return result(f(a, ctx))
			}
			if h.RunAction != nil {
				return result(h.RunAction(id, a, ctx))
			}
			return witTypes.Err[witTypes.Unit, string]("action " + id + " is not implemented")
		},
		OnEvents: func(batch []we.Event) {
			if h.OnEvents == nil {
				return
			}
			out := make([]events.Event, 0, len(batch))
			for _, e := range batch {
				if ev := events.FromWIT(e); ev != nil {
					out = append(out, ev)
				}
			}
			h.OnEvents(out)
		},
		OnTimer: h.OnTimer,
		OnUi: func(e wu.UiEvent) {
			if h.OnUI == nil {
				return
			}
			if ev := ui.FromWIT(e); ev != nil {
				h.OnUI(ev)
			}
		},
		OnUri: func(uri string) witTypes.Result[witTypes.Unit, string] {
			if h.OnURI == nil {
				return witTypes.Err[witTypes.Unit, string]("this plugin does not open links")
			}
			return result(h.OnURI(uri))
		},
		SaveState: func() witTypes.Option[[]uint8] {
			if h.SaveState == nil {
				return witTypes.None[[]uint8]()
			}
			s := h.SaveState()
			if s == nil {
				return witTypes.None[[]uint8]()
			}
			return witTypes.Some(s)
		},
	}
	registerExt(registry.Current, h)
}

// registerExt installs the API 1.1 handlers.
func registerExt(r *registry.Exports, h Handlers) {
	if h.OnBusEvents != nil {
		r.OnBusEvents = func(batch []weg.BusEvent, dropped uint64) {
			out := make([]bus.Event, len(batch))
			for i, e := range batch {
				out[i] = bus.FromWIT(e)
			}
			h.OnBusEvents(out, dropped)
		}
	}
	if h.OnHook != nil {
		r.OnHook = func(c whg.HookCall) whg.HookReply { return h.OnHook(hooks.FromWIT(c)).ToWIT() }
	}
	if h.OnChannel != nil {
		r.OnChannel = func(e wcg.ChannelEvent) {
			if ev := channels.FromWIT(e); ev != nil {
				h.OnChannel(ev)
			}
		}
	}
	if h.ValidateChannel != nil {
		r.ValidateChannel = func(kind, options string) witTypes.Result[witTypes.Unit, string] {
			return result(h.ValidateChannel(kind, options))
		}
	}
	if h.Deliver != nil {
		r.Deliver = func(d wn.Delivery) witTypes.Result[wn.Delivered, wn.DeliveryError] {
			got, err := h.Deliver(notify.Delivery{
				EventID: d.EventId, Channel: d.Channel, Kind: d.Kind, OptionsJSON: d.OptionsJson,
				Secret: conv.Ptr(d.Secret), Text: d.Text, EnvelopeJSON: d.EnvelopeJson, Attempt: d.Attempt,
			})
			if err != nil {
				e := wn.DeliveryError{Message: err.Error()}
				var ne *notify.Error
				if errors.As(err, &ne) {
					e.Retryable = ne.Retryable
				}
				return witTypes.Err[wn.Delivered, wn.DeliveryError](e)
			}
			return witTypes.Ok[wn.Delivered, wn.DeliveryError](wn.Delivered{Receipt: conv.Opt(got.Receipt)})
		}
	}
	if h.OnTerminalEvents != nil {
		r.OnTerminalEvents = func(batch []wtg.TerminalEvent) {
			out := make([]terminal2.Event, 0, len(batch))
			for _, e := range batch {
				if ev := terminal2.FromWIT(e); ev != nil {
					out = append(out, ev)
				}
			}
			h.OnTerminalEvents(out)
		}
	}
}
