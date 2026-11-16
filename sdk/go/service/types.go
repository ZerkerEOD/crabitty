package service

import "unicode/utf8"

func validUTF8(b []byte) bool { return utf8.Valid(b) }

// Function names of WIRE.md section 5.4 and the plugin-world functions
// with typed wrappers here.
const (
	NameFSOpen          = "fs.open"
	NameFSStat          = "fs.stat"
	NameFSReplace       = "fs.replace"
	NameFSListDir       = "fs.list-dir"
	NameFSReplaceIf     = "fs.replace-if"
	NameProcessRun      = "process.run"
	NameProcessAskpass  = "process.has-askpass"
	NameLogWrite        = "log.write"
	NameUINotify        = "ui.notify"
	NameGuestActivate   = "guest.activate"
	NameGuestDeactivate = "guest.deactivate"
	NameGuestRunAction  = "guest.run-action"
)

// ErrorKind is the case of the WIT `error` variant (types.wit).
type ErrorKind uint32

// The cases, in declaration order.
const (
	KindDenied ErrorKind = iota
	KindInvalid
	KindGone
	KindLimited
	KindQuota
	KindCancelled
	KindUnsupported
	KindOther
)

func (k ErrorKind) hasMessage() bool {
	switch k {
	case KindDenied, KindInvalid, KindUnsupported, KindOther:
		return true
	}
	return false
}

func (k ErrorKind) String() string {
	switch k {
	case KindDenied:
		return "denied"
	case KindInvalid:
		return "invalid"
	case KindGone:
		return "gone"
	case KindLimited:
		return "limited"
	case KindQuota:
		return "quota"
	case KindCancelled:
		return "cancelled"
	case KindUnsupported:
		return "unsupported"
	case KindOther:
		return "other"
	}
	return "unknown"
}

// Error is the WIT `error` a host function returned: the function ran and
// refused. Message is the capability name for KindDenied, the reason for
// KindInvalid, KindUnsupported and KindOther, and empty otherwise.
type Error struct {
	Kind    ErrorKind
	Message string
}

// Error is the canonical text: "denied: <capability>", "invalid: <why>",
// "gone", "limited", "quota", "cancelled", "unsupported: <why>",
// "other: <message>".
func (e *Error) Error() string {
	if e.Kind.hasMessage() {
		return e.Kind.String() + ": " + e.Message
	}
	return e.Kind.String()
}

// Encode appends the error's value encoding.
func (e *Error) Encode(enc *Encoder) {
	enc.Case(uint32(e.Kind))
	if e.Kind.hasMessage() {
		enc.String(e.Message)
	}
}

// DecodeError reads a WIT `error`.
func DecodeError(d *Decoder) (*Error, error) {
	c, err := d.Case(8)
	if err != nil {
		return nil, err
	}
	e := &Error{Kind: ErrorKind(c)}
	if e.Kind.hasMessage() {
		if e.Message, err = d.String(); err != nil {
			return nil, err
		}
	}
	return e, nil
}

// OpenMode is fs.open-mode.
type OpenMode uint32

// The modes, in declaration order.
const (
	OpenRead OpenMode = iota
	OpenWrite
	OpenAppend
)

// KeyValue is types.key-value.
type KeyValue struct{ Key, Value string }

func encodeKeyValues(e *Encoder, l []KeyValue) {
	e.Len(len(l))
	for _, kv := range l {
		e.String(kv.Key)
		e.String(kv.Value)
	}
}

func decodeKeyValues(d *Decoder) ([]KeyValue, error) {
	n, err := d.Len(2)
	if err != nil {
		return nil, err
	}
	out := make([]KeyValue, 0, n)
	for i := 0; i < n; i++ {
		var kv KeyValue
		if kv.Key, err = d.String(); err != nil {
			return nil, err
		}
		if kv.Value, err = d.String(); err != nil {
			return nil, err
		}
		out = append(out, kv)
	}
	return out, nil
}

// Command is process.command.
type Command struct {
	Program   string
	Args      []string
	Env       []KeyValue
	Stdin     []byte
	TimeoutMS uint32
}

// Encode appends the command's value encoding.
func (c *Command) Encode(e *Encoder) {
	e.String(c.Program)
	e.Strings(c.Args)
	encodeKeyValues(e, c.Env)
	e.ByteList(c.Stdin)
	e.U32(c.TimeoutMS)
}

// DecodeCommand reads a process.command.
func DecodeCommand(d *Decoder) (Command, error) {
	var c Command
	var err error
	if c.Program, err = d.String(); err != nil {
		return c, err
	}
	if c.Args, err = d.Strings(); err != nil {
		return c, err
	}
	if c.Env, err = decodeKeyValues(d); err != nil {
		return c, err
	}
	if c.Stdin, err = d.ByteList(); err != nil {
		return c, err
	}
	c.TimeoutMS, err = d.U32()
	return c, err
}

// Output is process.output.
type Output struct {
	// Code is the exit code; nil when killed by a signal or the timeout.
	Code     *int32
	Stdout   []byte
	Stderr   []byte
	TimedOut bool
}

// Encode appends the output's value encoding.
func (o *Output) Encode(e *Encoder) {
	if o.Code == nil {
		e.None()
	} else {
		e.Some()
		e.S32(*o.Code)
	}
	e.ByteList(o.Stdout)
	e.ByteList(o.Stderr)
	e.Bool(o.TimedOut)
}

// DecodeOutput reads a process.output.
func DecodeOutput(d *Decoder) (Output, error) {
	var o Output
	some, err := d.Option()
	if err != nil {
		return o, err
	}
	if some {
		c, err := d.S32()
		if err != nil {
			return o, err
		}
		o.Code = &c
	}
	if o.Stdout, err = d.ByteList(); err != nil {
		return o, err
	}
	if o.Stderr, err = d.ByteList(); err != nil {
		return o, err
	}
	o.TimedOut, err = d.Bool()
	return o, err
}

// Stat is the result of fs.stat.
type Stat struct {
	Size       uint64
	ModifiedMS uint64
	IsDir      bool
}

// Activation is guest.activation.
type Activation struct {
	Reason      string
	APIVersion  string
	HostVersion string
	Granted     []string
	// RestoredState is the state of save-state before a developer-mode
	// reload; nil when there is none.
	RestoredState *[]byte
}

// Encode appends the activation's value encoding.
func (a *Activation) Encode(e *Encoder) {
	e.String(a.Reason)
	e.String(a.APIVersion)
	e.String(a.HostVersion)
	e.Strings(a.Granted)
	if a.RestoredState == nil {
		e.None()
	} else {
		e.Some()
		e.ByteList(*a.RestoredState)
	}
}

// DecodeActivation reads a guest.activation.
func DecodeActivation(d *Decoder) (Activation, error) {
	var a Activation
	var err error
	if a.Reason, err = d.String(); err != nil {
		return a, err
	}
	if a.APIVersion, err = d.String(); err != nil {
		return a, err
	}
	if a.HostVersion, err = d.String(); err != nil {
		return a, err
	}
	if a.Granted, err = d.Strings(); err != nil {
		return a, err
	}
	some, err := d.Option()
	if err != nil {
		return a, err
	}
	if some {
		b, err := d.ByteList()
		if err != nil {
			return a, err
		}
		a.RestoredState = &b
	}
	return a, nil
}

// ActionContext is guest.action-context: where an action was invoked.
type ActionContext struct {
	Window *uint64
	Pane   *uint64
}

// Encode appends the context's value encoding.
func (c *ActionContext) Encode(e *Encoder) {
	e.OptU64(c.Window)
	e.OptU64(c.Pane)
}

// DecodeActionContext reads a guest.action-context.
func DecodeActionContext(d *Decoder) (ActionContext, error) {
	var c ActionContext
	var err error
	if c.Window, err = d.OptU64(); err != nil {
		return c, err
	}
	c.Pane, err = d.OptU64()
	return c, err
}

// LogLevel is types.log-level.
type LogLevel uint32

// The levels, in declaration order.
const (
	LevelTrace LogLevel = iota
	LevelDebug
	LevelInfo
	LevelWarn
	LevelError
)

// Urgency is ui.urgency.
type Urgency uint32

// The urgencies, in declaration order.
const (
	UrgencyLow Urgency = iota
	UrgencyNormal
	UrgencyCritical
)
