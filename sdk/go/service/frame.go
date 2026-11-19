// Package service is the Go SDK for service-tier plugins: native processes
// the host starts in an OS sandbox and talks to over one inherited channel
// (docs/specs/plugins.md section 8). It implements the wire protocol of
// crates/plugin-rpc/WIRE.md (frames, control messages, the handshake, calls
// and the value encoding) with the standard library only.
//
// Most plugins need only Run:
//
//	func main() {
//		err := service.Run(service.Handlers{
//			Actions: map[string]service.ActionFunc{
//				"hello": func(c *service.Conn, a service.Action) error {
//					return c.Notify("Hello", "Hello from Go", service.UrgencyNormal)
//				},
//			},
//		})
//		if err != nil {
//			os.Exit(1)
//		}
//	}
package service

import (
	"encoding/binary"
	"fmt"
)

// Constants of the protocol (WIRE.md).
const (
	// EnvPrefix is the brand's environment prefix: the channel is named by
	// EnvPrefix+"_RPC_FD" (Unix) or EnvPrefix+"_RPC_HANDLES" (Windows).
	EnvPrefix = "CRABITTY"
	// ProtocolVersion is the wire protocol version; both sides require
	// equality.
	ProtocolVersion uint16 = 1
	// APIVersion is the WIT package version this SDK was built for.
	APIVersion = "1.0.0-draft.1"
	// SDKVersion is sent in Ready for the host's logs.
	SDKVersion = "go/0.1.0"

	// MaxFrame is the largest frame payload.
	MaxFrame = 1 << 20
	// HeaderLen is the size of a frame header.
	HeaderLen = 9
	// MaxControl is the largest control message.
	MaxControl = 64 * 1024
	// MaxControlString is the longest string in a control message.
	MaxControlString = 1024
	// MaxGrants is the most capabilities a Hello carries.
	MaxGrants = 256
	// MaxMessage is the largest call message (all frames together).
	MaxMessage = 17 << 20
	// MaxOpenCalls is the most calls open in each direction.
	MaxOpenCalls = 64
	// MaxName is the longest function name.
	MaxName = 64
	// MaxQueuedHandles is the most received descriptors waiting for their
	// frame.
	MaxQueuedHandles = 8
)

// Frame flags.
const (
	FlagOpen   uint8 = 0x01
	FlagEnd    uint8 = 0x02
	FlagReset  uint8 = 0x04
	FlagHandle uint8 = 0x08
	flagsAll         = FlagOpen | FlagEnd | FlagReset | FlagHandle
)

// ProtocolError is a violation of the wire protocol. The host kills a
// plugin on any; a plugin ends its connection.
type ProtocolError struct{ Reason string }

func (e *ProtocolError) Error() string { return "protocol error: " + e.Reason }

func perr(format string, args ...any) error {
	return &ProtocolError{Reason: fmt.Sprintf(format, args...)}
}

// Frame is one unit on the channel.
type Frame struct {
	Channel uint32
	Flags   uint8
	Payload []byte
}

// AppendTo appends the encoded frame to b.
func (f Frame) AppendTo(b []byte) ([]byte, error) {
	if len(f.Payload) > MaxFrame {
		return b, perr("frame of %d bytes over the limit", len(f.Payload))
	}
	if f.Flags&^flagsAll != 0 {
		return b, perr("undefined frame flags %#02x", f.Flags)
	}
	b = binary.LittleEndian.AppendUint32(b, uint32(len(f.Payload)))
	b = binary.LittleEndian.AppendUint32(b, f.Channel)
	b = append(b, f.Flags)
	return append(b, f.Payload...), nil
}

// FrameDecoder splits a byte stream into frames. Push bytes as they
// arrive and call Next until it returns nil.
type FrameDecoder struct{ buf []byte }

// Push appends received bytes.
func (d *FrameDecoder) Push(b []byte) { d.buf = append(d.buf, b...) }

// Empty reports whether no partial frame is buffered.
func (d *FrameDecoder) Empty() bool { return len(d.buf) == 0 }

// Next returns the next complete frame, nil when more bytes are needed,
// or an error for an oversized length or undefined flags (checked from the
// header alone, before the payload is buffered).
func (d *FrameDecoder) Next() (*Frame, error) {
	if len(d.buf) < HeaderLen {
		return nil, nil
	}
	n := binary.LittleEndian.Uint32(d.buf[0:4])
	ch := binary.LittleEndian.Uint32(d.buf[4:8])
	fl := d.buf[8]
	if n > MaxFrame {
		return nil, perr("frame of %d bytes over the limit", n)
	}
	if fl&^flagsAll != 0 {
		return nil, perr("undefined frame flags %#02x", fl)
	}
	if len(d.buf) < HeaderLen+int(n) {
		return nil, nil
	}
	p := append([]byte(nil), d.buf[HeaderLen:HeaderLen+int(n)]...)
	rest := copy(d.buf, d.buf[HeaderLen+int(n):])
	d.buf = d.buf[:rest]
	return &Frame{Channel: ch, Flags: fl, Payload: p}, nil
}

// Control is a message on channel 0: Hello, Ready, Ping, Pong, Cancel or
// Shutdown.
type Control interface{ controlTag() byte }

// Hello is the host's first message.
type Hello struct {
	Protocol uint16
	API      string
	Granted  []string
	Nonce    uint64
}

// Ready is the plugin's answer to Hello.
type Ready struct {
	Protocol uint16
	API      string
	SDK      string
	Nonce    uint64
}

// Ping asks for a Pong with the same value.
type Ping struct{ Value uint64 }

// Pong answers a Ping.
type Pong struct{ Value uint64 }

// Cancel abandons a call channel.
type Cancel struct{ Channel uint32 }

// Shutdown asks the plugin to exit within 2 s.
type Shutdown struct{}

const (
	tagHello    = 1
	tagReady    = 2
	tagPing     = 3
	tagPong     = 4
	tagCancel   = 5
	tagShutdown = 6
)

func (Hello) controlTag() byte    { return tagHello }
func (Ready) controlTag() byte    { return tagReady }
func (Ping) controlTag() byte     { return tagPing }
func (Pong) controlTag() byte     { return tagPong }
func (Cancel) controlTag() byte   { return tagCancel }
func (Shutdown) controlTag() byte { return tagShutdown }

func appendCString(b []byte, s string) []byte {
	b = binary.LittleEndian.AppendUint32(b, uint32(len(s)))
	return append(b, s...)
}

// EncodeControl encodes a control message's payload.
func EncodeControl(c Control) []byte {
	b := []byte{c.controlTag()}
	switch m := c.(type) {
	case Hello:
		b = binary.LittleEndian.AppendUint16(b, m.Protocol)
		b = appendCString(b, m.API)
		b = binary.LittleEndian.AppendUint32(b, uint32(len(m.Granted)))
		for _, g := range m.Granted {
			b = appendCString(b, g)
		}
		b = binary.LittleEndian.AppendUint64(b, m.Nonce)
	case Ready:
		b = binary.LittleEndian.AppendUint16(b, m.Protocol)
		b = appendCString(b, m.API)
		b = appendCString(b, m.SDK)
		b = binary.LittleEndian.AppendUint64(b, m.Nonce)
	case Ping:
		b = binary.LittleEndian.AppendUint64(b, m.Value)
	case Pong:
		b = binary.LittleEndian.AppendUint64(b, m.Value)
	case Cancel:
		b = binary.LittleEndian.AppendUint32(b, m.Channel)
	case Shutdown:
	}
	return b
}

// ControlFrame wraps a control message in its frame (channel 0, flags 0).
func ControlFrame(c Control) Frame {
	return Frame{Channel: 0, Flags: 0, Payload: EncodeControl(c)}
}

type creader struct{ rest []byte }

func (r *creader) take(n int) ([]byte, error) {
	if n > len(r.rest) {
		return nil, perr("bad control message: truncated")
	}
	b := r.rest[:n]
	r.rest = r.rest[n:]
	return b, nil
}

func (r *creader) u16() (uint16, error) {
	b, err := r.take(2)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint16(b), nil
}

func (r *creader) u32() (uint32, error) {
	b, err := r.take(4)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint32(b), nil
}

func (r *creader) u64() (uint64, error) {
	b, err := r.take(8)
	if err != nil {
		return 0, err
	}
	return binary.LittleEndian.Uint64(b), nil
}

func (r *creader) str() (string, error) {
	n, err := r.u32()
	if err != nil {
		return "", err
	}
	if n > MaxControlString {
		return "", perr("bad control message: string over 1 KiB")
	}
	b, err := r.take(int(n))
	if err != nil {
		return "", err
	}
	if !validUTF8(b) {
		return "", perr("bad control message: not UTF-8")
	}
	return string(b), nil
}

// DecodeControl decodes a control message's payload.
func DecodeControl(b []byte) (Control, error) {
	if len(b) > MaxControl {
		return nil, perr("control message of %d bytes over the limit", len(b))
	}
	r := &creader{rest: b}
	tag, err := r.take(1)
	if err != nil {
		return nil, err
	}
	var c Control
	switch tag[0] {
	case tagHello:
		var m Hello
		if m.Protocol, err = r.u16(); err != nil {
			return nil, err
		}
		if m.API, err = r.str(); err != nil {
			return nil, err
		}
		n, err := r.u32()
		if err != nil {
			return nil, err
		}
		if n > MaxGrants {
			return nil, perr("bad control message: too many capabilities")
		}
		m.Granted = make([]string, 0, n)
		for i := uint32(0); i < n; i++ {
			s, err := r.str()
			if err != nil {
				return nil, err
			}
			m.Granted = append(m.Granted, s)
		}
		if m.Nonce, err = r.u64(); err != nil {
			return nil, err
		}
		c = m
	case tagReady:
		var m Ready
		if m.Protocol, err = r.u16(); err != nil {
			return nil, err
		}
		if m.API, err = r.str(); err != nil {
			return nil, err
		}
		if m.SDK, err = r.str(); err != nil {
			return nil, err
		}
		if m.Nonce, err = r.u64(); err != nil {
			return nil, err
		}
		c = m
	case tagPing:
		v, err := r.u64()
		if err != nil {
			return nil, err
		}
		c = Ping{v}
	case tagPong:
		v, err := r.u64()
		if err != nil {
			return nil, err
		}
		c = Pong{v}
	case tagCancel:
		v, err := r.u32()
		if err != nil {
			return nil, err
		}
		c = Cancel{v}
	case tagShutdown:
		c = Shutdown{}
	default:
		return nil, perr("bad control message: unknown tag")
	}
	if len(r.rest) != 0 {
		return nil, perr("bad control message: trailing bytes")
	}
	return c, nil
}
