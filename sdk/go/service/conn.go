package service

import (
	"errors"
	"io"
	"os"
	"sync"
	"sync/atomic"
	"time"
)

// ErrClosed is returned once the host closed the channel (end of stream).
var ErrClosed = errors.New("service: channel closed")

// transport is the byte channel under the frames (WIRE.md section 1).
type transport interface {
	// read fills p and returns descriptors received with those bytes.
	read(p []byte) (int, []*os.File, error)
	// write writes all of p.
	write(p []byte) error
	close() error
	// carriesHandles: a HANDLE frame must come with a descriptor (Unix
	// sockets); on streams it never does.
	carriesHandles() bool
}

type streamTransport struct {
	r io.Reader
	w io.Writer
	c []io.Closer
}

func (s *streamTransport) read(p []byte) (int, []*os.File, error) {
	n, err := s.r.Read(p)
	return n, nil, err
}

func (s *streamTransport) write(p []byte) error {
	_, err := s.w.Write(p)
	return err
}

func (s *streamTransport) close() error {
	var first error
	for _, c := range s.c {
		if err := c.Close(); err != nil && first == nil {
			first = err
		}
	}
	return first
}

func (s *streamTransport) carriesHandles() bool { return false }

// NewStreamConn makes a connection over a reader and a writer (tests, and
// the two pipes of Windows). Closers are closed by Close. Descriptors
// cannot travel over it. Call Handshake next.
func NewStreamConn(r io.Reader, w io.Writer, closers ...io.Closer) *Conn {
	return newConn(&streamTransport{r: r, w: w, c: closers})
}

// Incoming is what the host sent: a call of one of the plugin's exports,
// or Shutdown.
type Incoming struct {
	// Shutdown: the host asks the plugin to exit within 2 s.
	Shutdown bool
	// Channel to Reply on.
	Channel uint32
	// Name is the function, for example "guest.run-action".
	Name string
	// Args are the encoded arguments.
	Args []byte
}

type callResult struct {
	resp Response
	file *os.File
	err  error
}

// Conn is a connection to the host. A reader goroutine (started by
// Handshake) answers pings at once, also while a handler runs, and routes
// responses to Call; host calls are taken with Next. Call, Reply and the
// typed functions may be used from any goroutine.
type Conn struct {
	t transport

	// Reader state: only the reader goroutine (or Handshake before it
	// starts) touches these.
	dec     FrameDecoder
	handles []*os.File
	buf     []byte
	asm     *assembler
	files   map[uint32][]*os.File

	wmu sync.Mutex

	mu        sync.Mutex
	cond      *sync.Cond
	queue     []Incoming
	pending   map[uint32]chan callResult
	cancelled map[uint32]bool
	nextID    uint32
	err       error

	sem  chan struct{}
	hang atomic.Bool

	// Hello is the host's hello (set by Handshake).
	Hello Hello
	// FS is the brokered filesystem (capabilities fs.read:, fs.write:).
	FS FSClient
	// Process is the brokered process runner (process.spawn:).
	Process ProcessClient
}

func newConn(t transport) *Conn {
	c := &Conn{
		t:         t,
		buf:       make([]byte, 64*1024),
		asm:       newAssembler(),
		files:     map[uint32][]*os.File{},
		pending:   map[uint32]chan callResult{},
		cancelled: map[uint32]bool{},
		nextID:    2,
		sem:       make(chan struct{}, MaxOpenCalls),
	}
	c.cond = sync.NewCond(&c.mu)
	c.FS = FSClient{c}
	c.Process = ProcessClient{c}
	return c
}

// Adopt takes the channel the host passed (Open) and performs the
// handshake for APIVersion and SDKVersion.
func Adopt() (*Conn, error) {
	c, err := Open()
	if err != nil {
		return nil, err
	}
	if _, err := c.Handshake(APIVersion, SDKVersion); err != nil {
		c.Close()
		return nil, err
	}
	return c, nil
}

// recvFrame reads the next frame and, for a HANDLE frame, its descriptor.
func (c *Conn) recvFrame() (*Frame, *os.File, error) {
	for {
		f, err := c.dec.Next()
		if err != nil {
			return nil, nil, err
		}
		if f != nil {
			var h *os.File
			if f.Flags&FlagHandle != 0 {
				if len(c.handles) > 0 {
					h = c.handles[0]
					c.handles = c.handles[1:]
				} else if c.t.carriesHandles() {
					return nil, nil, perr("HANDLE frame without a descriptor")
				}
			}
			return f, h, nil
		}
		n, fds, err := c.t.read(c.buf)
		for _, fd := range fds {
			if len(c.handles) >= MaxQueuedHandles {
				fd.Close()
				err = perr("too many unclaimed descriptors")
				continue
			}
			c.handles = append(c.handles, fd)
		}
		if n > 0 {
			c.dec.Push(c.buf[:n])
		}
		if err != nil {
			if _, ok := err.(*ProtocolError); ok {
				return nil, nil, err
			}
			if n > 0 {
				continue
			}
			if errors.Is(err, io.EOF) {
				if c.dec.Empty() {
					return nil, nil, ErrClosed
				}
				return nil, nil, perr("channel ended inside a frame")
			}
			return nil, nil, err
		}
	}
}

// RecvHello reads the host's Hello without answering it (for tests of
// the host's handshake checks; plugins use Handshake).
func (c *Conn) RecvHello() (Hello, error) {
	f, h, err := c.recvFrame()
	if h != nil {
		h.Close()
	}
	if err != nil {
		return Hello{}, err
	}
	if f.Channel != 0 || f.Flags != 0 {
		return Hello{}, perr("expected hello")
	}
	m, err := DecodeControl(f.Payload)
	if err != nil {
		return Hello{}, err
	}
	hello, ok := m.(Hello)
	if !ok {
		return Hello{}, perr("expected hello")
	}
	return hello, nil
}

// Handshake reads Hello, answers Ready with the same nonce, and starts
// the reader goroutine. It refuses a host speaking another protocol
// version without answering.
func (c *Conn) Handshake(api, sdk string) (Hello, error) {
	hello, err := c.RecvHello()
	if err != nil {
		return hello, err
	}
	if hello.Protocol != ProtocolVersion {
		return hello, perr("protocol version %d, this SDK speaks %d", hello.Protocol, ProtocolVersion)
	}
	c.Hello = hello
	ready := Ready{Protocol: ProtocolVersion, API: api, SDK: sdk, Nonce: hello.Nonce}
	if err := c.SendControl(ready); err != nil {
		return hello, err
	}
	go c.readLoop()
	return hello, nil
}

// Granted lists the capabilities the host granted for this process.
func (c *Conn) Granted() []string { return c.Hello.Granted }

// SendControl sends a control message.
func (c *Conn) SendControl(m Control) error { return c.send(ControlFrame(m)) }

// WriteRaw writes bytes to the channel unframed (tests of the host only).
func (c *Conn) WriteRaw(b []byte) error {
	c.wmu.Lock()
	defer c.wmu.Unlock()
	return c.t.write(b)
}

func (c *Conn) send(frames ...Frame) error {
	var b []byte
	for _, f := range frames {
		var err error
		if b, err = f.AppendTo(b); err != nil {
			return err
		}
	}
	c.wmu.Lock()
	defer c.wmu.Unlock()
	return c.t.write(b)
}

// Hang stops the reader goroutine before the next frame it receives, so
// pings go unanswered and the host kills the process: for tests of the
// host's supervisor only.
func (c *Conn) Hang() { c.hang.Store(true) }

// Close closes the channel.
func (c *Conn) Close() error { return c.t.close() }

func (c *Conn) fail(err error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.err == nil {
		c.err = err
	}
	for ch, p := range c.pending {
		p <- callResult{err: c.err}
		delete(c.pending, ch)
	}
	c.cond.Broadcast()
}

func (c *Conn) readLoop() {
	for {
		f, h, err := c.recvFrame()
		if err != nil {
			c.fail(err)
			return
		}
		for c.hang.Load() {
			time.Sleep(time.Hour)
		}
		if err := c.dispatch(f, h); err != nil {
			c.fail(err)
			return
		}
	}
}

func (c *Conn) dispatch(f *Frame, h *os.File) error {
	if f.Channel == 0 {
		if h != nil {
			h.Close()
		}
		if f.Flags != 0 {
			return perr("undefined control frame flags %#02x", f.Flags)
		}
		m, err := DecodeControl(f.Payload)
		if err != nil {
			return err
		}
		switch m := m.(type) {
		case Ping:
			return c.SendControl(Pong(m))
		case Shutdown:
			c.mu.Lock()
			c.queue = append(c.queue, Incoming{Shutdown: true})
			c.cond.Broadcast()
			c.mu.Unlock()
			return nil
		case Cancel:
			c.abandon(m.Channel, "call cancelled by the host")
			return nil
		default:
			return perr("unexpected control message from the host")
		}
	}
	if h != nil {
		c.files[f.Channel] = append(c.files[f.Channel], h)
	}
	awaiting := func(ch uint32) bool {
		c.mu.Lock()
		defer c.mu.Unlock()
		_, ok := c.pending[ch]
		return ok
	}
	msg, reset, err := c.asm.push(f, awaiting)
	if err != nil {
		return err
	}
	if msg == nil {
		return nil
	}
	files := c.files[msg.channel]
	delete(c.files, msg.channel)
	if reset {
		closeAll(files)
		c.abandon(msg.channel, "call reset by the host")
		return nil
	}
	if msg.request {
		closeAll(files) // plugins never receive descriptors with requests
		name, args, err := ParseRequest(msg.payload)
		if err != nil {
			return perr("malformed request: %v", err)
		}
		c.mu.Lock()
		defer c.mu.Unlock()
		if len(c.queue) >= MaxOpenCalls+1 {
			return perr("too many calls in flight")
		}
		c.queue = append(c.queue, Incoming{Channel: msg.channel, Name: name, Args: args})
		c.cond.Broadcast()
		return nil
	}
	resp, err := ParseResponse(msg.payload)
	if err != nil {
		closeAll(files)
		return perr("malformed response: %v", err)
	}
	var file *os.File
	if len(files) > 0 {
		file = files[0]
		closeAll(files[1:])
	}
	c.mu.Lock()
	p := c.pending[msg.channel]
	delete(c.pending, msg.channel)
	c.mu.Unlock()
	if p == nil {
		if file != nil {
			file.Close()
		}
		return nil
	}
	p <- callResult{resp: resp, file: file}
	return nil
}

func closeAll(fs []*os.File) {
	for _, f := range fs {
		f.Close()
	}
}

// abandon handles RESET or Cancel on a channel: a call of the plugin's
// fails; a queued host call is dropped; a host call being handled gets
// no reply.
func (c *Conn) abandon(ch uint32, why string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if p, ok := c.pending[ch]; ok {
		delete(c.pending, ch)
		p <- callResult{resp: FailedResponse(why)}
		return
	}
	if !isHostChannel(ch) {
		return
	}
	for i, in := range c.queue {
		if !in.Shutdown && in.Channel == ch {
			c.queue = append(c.queue[:i], c.queue[i+1:]...)
			return
		}
	}
	c.cancelled[ch] = true
}

// Next waits for the next host call or Shutdown. It returns ErrClosed at
// the end of the stream and any protocol error the reader met.
func (c *Conn) Next() (Incoming, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for len(c.queue) == 0 && c.err == nil {
		c.cond.Wait()
	}
	if len(c.queue) > 0 {
		in := c.queue[0]
		c.queue = c.queue[1:]
		return in, nil
	}
	return Incoming{}, c.err
}

// Reply answers a host call. A call the host abandoned meanwhile gets no
// reply.
func (c *Conn) Reply(channel uint32, r Response) error {
	c.mu.Lock()
	if c.cancelled[channel] {
		delete(c.cancelled, channel)
		c.mu.Unlock()
		return nil
	}
	c.mu.Unlock()
	return c.send(SplitFrames(channel, 0, r.Payload())...)
}

// Call calls a host function with encoded arguments and waits for the
// response. The descriptor the host passed with the response (fs.open on
// Unix), if any, is returned; the caller owns it.
func (c *Conn) Call(name string, args []byte) (Response, *os.File, error) {
	if !validName(name) {
		return Response{}, nil, verr("bad function name")
	}
	c.sem <- struct{}{}
	defer func() { <-c.sem }()
	c.mu.Lock()
	if c.err != nil {
		err := c.err
		c.mu.Unlock()
		return Response{}, nil, err
	}
	id := c.nextID
	if id == 0 || id > ^uint32(0)-2 {
		c.mu.Unlock()
		return Response{}, nil, perr("channel ids used up")
	}
	c.nextID += 2
	ch := make(chan callResult, 1)
	c.pending[id] = ch
	c.mu.Unlock()
	if err := c.send(SplitFrames(id, FlagOpen, RequestPayload(name, args))...); err != nil {
		c.mu.Lock()
		delete(c.pending, id)
		c.mu.Unlock()
		return Response{}, nil, err
	}
	r := <-ch
	return r.resp, r.file, r.err
}

// call runs a function and returns a decoder over its returned value.
func (c *Conn) call(name string, e *Encoder) (*Decoder, *os.File, error) {
	resp, file, err := c.Call(name, e.Bytes())
	if err != nil {
		return nil, nil, err
	}
	if resp.Failed {
		if file != nil {
			file.Close()
		}
		return nil, nil, &CallFailed{Reason: resp.Reason}
	}
	return NewDecoder(resp.Value), file, nil
}

// unitResult decodes result<_, error>.
func unitResult(d *Decoder) error {
	ok, err := d.Result()
	if err != nil {
		return err
	}
	if !ok {
		e, err := DecodeError(d)
		if err != nil {
			return err
		}
		if err := d.Finish(); err != nil {
			return err
		}
		return e
	}
	return d.Finish()
}

// errResult decodes the error case after a result tag said err.
func errResult(d *Decoder) error {
	e, err := DecodeError(d)
	if err != nil {
		return err
	}
	if err := d.Finish(); err != nil {
		return err
	}
	return e
}
