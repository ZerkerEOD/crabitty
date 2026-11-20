package service

import (
	"errors"
	"fmt"
)

// Action is one run of a declared action.
type Action struct {
	// ID is the action's name as declared in the manifest.
	ID string
	// Argument is the action's argument, nil when it has none.
	Argument *string
	// Context says where the user invoked it.
	Context ActionContext
}

// Arg is the argument or "".
func (a Action) Arg() string {
	if a.Argument == nil {
		return ""
	}
	return *a.Argument
}

// ActionFunc runs an action; its error is shown on the plugin's page.
type ActionFunc func(c *Conn, a Action) error

// Handlers are a service plugin's exports. Every field may be nil.
type Handlers struct {
	// Activate is the first call of a process (guest.activate); an error
	// deactivates the plugin.
	Activate func(c *Conn, info Activation) error
	// Deactivate is called when the plugin is switched off or reloaded,
	// before the host stops the process. It is not called when the
	// application quits (Shutdown is), nor for a killed plugin.
	Deactivate func(c *Conn)
	// Actions by name.
	Actions map[string]ActionFunc
	// RunAction runs actions missing from Actions.
	RunAction ActionFunc
	// Other answers any other export (guest.on-events, guest.on-timer,
	// guest.on-ui, guest.save-state) from its encoded arguments; ok false
	// uses the default (on-* do nothing, save-state returns none).
	Other func(c *Conn, name string, args []byte) (r Response, ok bool)
	// Shutdown runs when the host asks the process to exit (2 s to do so).
	// It follows Deactivate, or comes alone when the application quits.
	Shutdown func(c *Conn)

	// API 1.1 exports (WIRE.md 5.5). A nil handler leaves the export
	// unimplemented: the call is answered `failed`, which the host treats as
	// "not provided" (no bus events, no decision for hooks, channels
	// refused, the channel kind unavailable).

	// OnBusEvents receives bus events; dropped counts losses since the
	// previous batch.
	OnBusEvents func(c *Conn, batch []BusEvent, dropped uint64)
	// OnHook answers a hook call; return HookReply{Kind: HookPending} and
	// call c.HookReplyLater or c.HookRelease to answer later.
	OnHook func(c *Conn, call HookCall) HookReply
	// OnChannel receives channel events.
	OnChannel func(c *Conn, ev ChannelEvent)
	// ValidateChannel checks a notification channel's options.
	ValidateChannel func(c *Conn, kind, optionsJSON string) error
	// Deliver delivers one event; return a *DeliveryError to choose whether
	// the core retries (any other error is not retried).
	Deliver func(c *Conn, d Delivery) (receipt *string, err error)
	// OnTerminalEvents receives the 1.1 terminal events.
	OnTerminalEvents func(c *Conn, batch []TerminalEvent)
}

// handleExt runs an API 1.1 export when its handler is set.
func (h *Handlers) handleExt(c *Conn, name string, d *Decoder) (Response, bool) {
	bad := func(err error) (Response, bool) { return FailedResponse(err.Error()), true }
	switch {
	case name == NameOnBusEvents && h.OnBusEvents != nil:
		n, err := d.Len(1)
		if err != nil {
			return bad(err)
		}
		batch := make([]BusEvent, 0, n)
		for i := 0; i < n; i++ {
			b, err := DecodeBusEvent(d)
			if err != nil {
				return bad(err)
			}
			batch = append(batch, b)
		}
		dropped, err := d.U64()
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return bad(err)
		}
		h.OnBusEvents(c, batch, dropped)
		return Returned(nil), true
	case name == NameOnHook && h.OnHook != nil:
		call, err := DecodeHookCall(d)
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return bad(err)
		}
		reply := h.OnHook(c, call)
		var e Encoder
		reply.Encode(&e)
		return Returned(e.Bytes()), true
	case name == NameOnChannel && h.OnChannel != nil:
		ev, err := DecodeChannelEvent(d)
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return bad(err)
		}
		h.OnChannel(c, ev)
		return Returned(nil), true
	case name == NameNotifyValidate && h.ValidateChannel != nil:
		kind, err := d.String()
		var options string
		if err == nil {
			options, err = d.String()
		}
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return bad(err)
		}
		return stringResult(h.ValidateChannel(c, kind, options)), true
	case name == NameNotifyDeliver && h.Deliver != nil:
		del, err := DecodeDelivery(d)
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return bad(err)
		}
		receipt, err := h.Deliver(c, del)
		var e Encoder
		if err == nil {
			e.Ok()
			e.OptString(receipt)
		} else {
			de := &DeliveryError{Message: err.Error()}
			errors.As(err, &de)
			e.Err()
			e.Bool(de.Retryable)
			e.String(de.Message)
		}
		return Returned(e.Bytes()), true
	case name == NameOnTerminalEvents && h.OnTerminalEvents != nil:
		n, err := d.Len(1)
		if err != nil {
			return bad(err)
		}
		batch := make([]TerminalEvent, 0, n)
		for i := 0; i < n; i++ {
			t, err := DecodeTerminalEvent(d)
			if err != nil {
				return bad(err)
			}
			batch = append(batch, t)
		}
		if err := d.Finish(); err != nil {
			return bad(err)
		}
		h.OnTerminalEvents(c, batch)
		return Returned(nil), true
	}
	return Response{}, false
}

// Run adopts the channel, performs the handshake and serves the host
// until Shutdown or the end of the stream. Handlers run one at a time on
// the calling goroutine; pings are answered by the reader goroutine
// meanwhile. A nil error means an orderly end: exit with status 0.
func Run(h Handlers) error {
	c, err := Adopt()
	if err != nil {
		return err
	}
	defer c.Close()
	return Serve(c, h)
}

// Serve serves the host on a connection after its handshake.
func Serve(c *Conn, h Handlers) error {
	for {
		in, err := c.Next()
		if errors.Is(err, ErrClosed) {
			return nil
		}
		if err != nil {
			return err
		}
		if in.Shutdown {
			if h.Shutdown != nil {
				h.Shutdown(c)
			}
			return nil
		}
		if err := c.Reply(in.Channel, h.handle(c, in.Name, in.Args)); err != nil {
			return err
		}
	}
}

func stringResult(err error) Response {
	var e Encoder
	if err == nil {
		e.Ok()
	} else {
		e.Err()
		e.String(err.Error())
	}
	return Returned(e.Bytes())
}

// handle runs one export; a panicking handler becomes a failed response.
func (h *Handlers) handle(c *Conn, name string, args []byte) (r Response) {
	defer func() {
		if p := recover(); p != nil {
			r = FailedResponse(fmt.Sprintf("%s panicked: %v", name, p))
		}
	}()
	d := NewDecoder(args)
	switch name {
	case NameGuestActivate:
		info, err := DecodeActivation(d)
		if err == nil {
			err = d.Finish()
		}
		if err != nil {
			return FailedResponse(err.Error())
		}
		if h.Activate == nil {
			return stringResult(nil)
		}
		return stringResult(h.Activate(c, info))
	case NameGuestDeactivate:
		if h.Deactivate != nil {
			h.Deactivate(c)
		}
		return Returned(nil)
	case NameGuestRunAction:
		var a Action
		var err error
		if a.ID, err = d.String(); err == nil {
			if a.Argument, err = d.OptString(); err == nil {
				if a.Context, err = DecodeActionContext(d); err == nil {
					err = d.Finish()
				}
			}
		}
		if err != nil {
			return FailedResponse(err.Error())
		}
		f := h.Actions[a.ID]
		if f == nil {
			f = h.RunAction
		}
		if f == nil {
			return stringResult(fmt.Errorf("action %s is not implemented", a.ID))
		}
		return stringResult(f(c, a))
	}
	if r, ok := h.handleExt(c, name, d); ok {
		return r
	}
	if h.Other != nil {
		if r, ok := h.Other(c, name, args); ok {
			return r
		}
	}
	switch name {
	case "guest.on-events", "guest.on-timer", "guest.on-ui":
		return Returned(nil)
	case "guest.save-state":
		return Returned([]byte{0})
	}
	return FailedResponse("no export " + name)
}
