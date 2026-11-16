package service

// Response statuses (WIRE.md 4.3).
const (
	StatusReturned uint8 = 0
	StatusFailed   uint8 = 1
)

// RequestPayload builds a request message: the function name, then the
// encoded arguments.
func RequestPayload(name string, args []byte) []byte {
	var e Encoder
	e.String(name)
	e.Raw(args)
	return e.Bytes()
}

func validName(name string) bool {
	if len(name) == 0 || len(name) > MaxName {
		return false
	}
	for i := 0; i < len(name); i++ {
		c := name[i]
		if !(c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '-' || c == '.') {
			return false
		}
	}
	return true
}

// ParseRequest splits a request message into the function name and the
// encoded arguments.
func ParseRequest(payload []byte) (string, []byte, error) {
	d := NewDecoder(payload)
	name, err := d.String()
	if err != nil {
		return "", nil, err
	}
	if !validName(name) {
		return "", nil, verr("bad function name")
	}
	return name, payload[len(payload)-d.Remaining():], nil
}

// Response is a response message. A function that ran returns its result
// value (Failed false, Value); a callee that could not run the call at all
// (unknown function, malformed arguments) answers Failed with a Reason.
// A WIT result whose error case was returned is still a returned value.
type Response struct {
	Failed bool
	Value  []byte
	Reason string
}

// Returned is a response carrying an encoded result value.
func Returned(value []byte) Response { return Response{Value: value} }

// FailedResponse is a response saying the call could not run.
func FailedResponse(reason string) Response { return Response{Failed: true, Reason: reason} }

// Payload encodes the response message.
func (r Response) Payload() []byte {
	var e Encoder
	if r.Failed {
		e.U8(StatusFailed)
		e.String(r.Reason)
	} else {
		e.U8(StatusReturned)
		e.Raw(r.Value)
	}
	return e.Bytes()
}

// ParseResponse decodes a response message.
func ParseResponse(payload []byte) (Response, error) {
	d := NewDecoder(payload)
	st, err := d.U8()
	if err != nil {
		return Response{}, err
	}
	switch st {
	case StatusReturned:
		return Response{Value: append([]byte(nil), payload[1:]...)}, nil
	case StatusFailed:
		why, err := d.String()
		if err != nil {
			return Response{}, err
		}
		if err := d.Finish(); err != nil {
			return Response{}, err
		}
		return Response{Failed: true, Reason: why}, nil
	}
	return Response{}, verr("unknown response status")
}

// CallFailed is the error of a call the callee could not run (status 1).
type CallFailed struct{ Reason string }

func (e *CallFailed) Error() string { return "the host could not run the call: " + e.Reason }

// SplitFrames cuts a message into frames of at most MaxFrame bytes: the
// first carries first (FlagOpen for a request), the last FlagEnd.
func SplitFrames(channel uint32, first uint8, payload []byte) []Frame {
	if len(payload) == 0 {
		return []Frame{{Channel: channel, Flags: first | FlagEnd}}
	}
	var out []Frame
	fl := first
	for len(payload) > 0 {
		n := min(len(payload), MaxFrame)
		f := Frame{Channel: channel, Flags: fl, Payload: payload[:n]}
		payload = payload[n:]
		if len(payload) == 0 {
			f.Flags |= FlagEnd
		}
		out = append(out, f)
		fl = 0
	}
	return out
}

// isHostChannel: odd ids are host-initiated.
func isHostChannel(ch uint32) bool { return ch%2 == 1 }

type partial struct {
	payload []byte
	handles int
	request bool
}

// message is a reassembled call message.
type message struct {
	channel uint32
	payload []byte
	handles int
	request bool
}

// assembler reassembles messages from frames on the plugin side: requests
// arrive on odd (host) channels, responses on even channels the plugin
// waits for.
type assembler struct {
	open     map[uint32]*partial
	lastHost uint32
}

func newAssembler() *assembler { return &assembler{open: map[uint32]*partial{}} }

// push returns a complete message, a reset channel (reset true), or
// neither.
func (a *assembler) push(f *Frame, awaiting func(uint32) bool) (msg *message, reset bool, err error) {
	ch := f.Channel
	if ch == 0 {
		return nil, false, perr("control frame in a call")
	}
	if f.Flags&FlagReset != 0 {
		delete(a.open, ch)
		return &message{channel: ch}, true, nil
	}
	p, ok := a.open[ch]
	if f.Flags&FlagOpen != 0 {
		if !isHostChannel(ch) || ch <= a.lastHost {
			return nil, false, perr("request on a channel the host may not open")
		}
		if len(a.open) >= MaxOpenCalls {
			return nil, false, perr("too many calls in flight")
		}
		a.lastHost = ch
		p = &partial{request: true}
		a.open[ch] = p
	} else if !ok {
		if isHostChannel(ch) || !awaiting(ch) {
			return nil, false, perr("frame on a channel that is not open")
		}
		if len(a.open) >= MaxOpenCalls {
			return nil, false, perr("too many calls in flight")
		}
		p = &partial{}
		a.open[ch] = p
	}
	if len(p.payload)+len(f.Payload) > MaxMessage {
		return nil, false, perr("message of %d bytes over the limit", len(p.payload)+len(f.Payload))
	}
	p.payload = append(p.payload, f.Payload...)
	if f.Flags&FlagHandle != 0 {
		p.handles++
	}
	if f.Flags&FlagEnd == 0 {
		return nil, false, nil
	}
	delete(a.open, ch)
	return &message{channel: ch, payload: p.payload, handles: p.handles, request: p.request}, false, nil
}
