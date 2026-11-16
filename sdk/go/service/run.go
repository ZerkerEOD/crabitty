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
	// Deactivate is called before the host stops the process (not
	// guaranteed: a killed plugin gets none).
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
	Shutdown func(c *Conn)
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
