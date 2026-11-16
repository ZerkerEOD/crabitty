package service

import (
	"bytes"
	"encoding/binary"
	"math"
	"strings"
	"testing"
)

func TestLEB128Examples(t *testing.T) {
	cases := []struct {
		f    func(*Encoder)
		want []byte
	}{
		{func(e *Encoder) { e.U32(300) }, []byte{0xac, 0x02}},
		{func(e *Encoder) { e.S32(-1) }, []byte{0x7f}},
		{func(e *Encoder) { e.S32(-129) }, []byte{0xff, 0x7e}},
		{func(e *Encoder) { e.S32(64) }, []byte{0xc0, 0x00}},
		{func(e *Encoder) { e.S32(63) }, []byte{0x3f}},
		{func(e *Encoder) { e.S32(-64) }, []byte{0x40}},
		{func(e *Encoder) { e.S32(-65) }, []byte{0xbf, 0x7f}},
		{func(e *Encoder) { e.U64(0) }, []byte{0x00}},
		{func(e *Encoder) { e.U64(math.MaxUint64) }, []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01}},
		{func(e *Encoder) { e.S64(math.MinInt64) }, []byte{0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x7f}},
		{func(e *Encoder) { e.S64(math.MaxInt64) }, []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00}},
		{func(e *Encoder) { e.S32(math.MinInt32) }, []byte{0x80, 0x80, 0x80, 0x80, 0x78}},
		{func(e *Encoder) { e.S32(math.MaxInt32) }, []byte{0xff, 0xff, 0xff, 0xff, 0x07}},
		{func(e *Encoder) { e.U16(math.MaxUint16) }, []byte{0xff, 0xff, 0x03}},
	}
	for i, c := range cases {
		if got := enc(c.f); !bytes.Equal(got, c.want) {
			t.Errorf("case %d: %x want %x", i, got, c.want)
		}
	}
}

func TestSignedRoundTrip(t *testing.T) {
	vals := []int64{0, 1, -1, 63, 64, -64, -65, 127, 128, -128, -129, 8191, 8192, -8192, -8193,
		math.MaxInt32, math.MinInt32, math.MaxInt64, math.MinInt64, 1 << 40, -(1 << 40)}
	for _, v := range vals {
		b := enc(func(e *Encoder) { e.S64(v) })
		got, err := NewDecoder(b).S64()
		if err != nil || got != v {
			t.Errorf("s64 %d: %d %v (%x)", v, got, err, b)
		}
		// Zigzag would differ: Go's binary.Varint must not decode these.
		if v == -1 {
			if zz, _ := binary.Varint(b); zz == v {
				t.Errorf("-1 decoded by zigzag: %x", b)
			}
		}
		if v >= math.MinInt32 && v <= math.MaxInt32 {
			b := enc(func(e *Encoder) { e.S32(int32(v)) })
			got, err := NewDecoder(b).S32()
			if err != nil || int64(got) != v {
				t.Errorf("s32 %d: %d %v", v, got, err)
			}
		}
	}
	for v := int64(-70000); v <= 70000; v += 7 {
		b := enc(func(e *Encoder) { e.S32(int32(v)) })
		if got, err := NewDecoder(b).S32(); err != nil || int64(got) != v {
			t.Fatalf("s32 %d", v)
		}
	}
}

func TestLEB128Limits(t *testing.T) {
	bad := []struct {
		name string
		b    []byte
		f    func(*Decoder) error
	}{
		{"u16 over range", []byte{0x80, 0x80, 0x04}, func(d *Decoder) error { _, e := d.U16(); return e }},
		{"u16 too long", []byte{0x80, 0x80, 0x80, 0x00}, func(d *Decoder) error { _, e := d.U16(); return e }},
		{"u32 over range", []byte{0xff, 0xff, 0xff, 0xff, 0x10}, func(d *Decoder) error { _, e := d.U32(); return e }},
		{"u32 too long", []byte{0x80, 0x80, 0x80, 0x80, 0x80, 0x00}, func(d *Decoder) error { _, e := d.U32(); return e }},
		{"u64 over range", []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02}, func(d *Decoder) error { _, e := d.U64(); return e }},
		{"u64 too long", bytes.Repeat([]byte{0x80}, 11), func(d *Decoder) error { _, e := d.U64(); return e }},
		{"s32 over max", []byte{0x80, 0x80, 0x80, 0x80, 0x08}, func(d *Decoder) error { _, e := d.S32(); return e }},
		{"s32 under min", []byte{0xff, 0xff, 0xff, 0xff, 0x77}, func(d *Decoder) error { _, e := d.S32(); return e }},
		{"s32 too long", []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0x7f}, func(d *Decoder) error { _, e := d.S32(); return e }},
		{"s64 over max", []byte{0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01}, func(d *Decoder) error { _, e := d.S64(); return e }},
		{"s64 under min", []byte{0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7e}, func(d *Decoder) error { _, e := d.S64(); return e }},
		{"truncated", []byte{0x80}, func(d *Decoder) error { _, e := d.U32(); return e }},
		{"empty", nil, func(d *Decoder) error { _, e := d.S64(); return e }},
		{"bool 2", []byte{2}, func(d *Decoder) error { _, e := d.Bool(); return e }},
		{"option 2", []byte{2}, func(d *Decoder) error { _, e := d.Option(); return e }},
		{"result 2", []byte{2}, func(d *Decoder) error { _, e := d.Result(); return e }},
		{"string past end", []byte{5, 'a', 'b'}, func(d *Decoder) error { _, e := d.String(); return e }},
		{"huge list", []byte{0xff, 0xff, 0xff, 0xff, 0x0f}, func(d *Decoder) error { _, e := d.Strings(); return e }},
		{"bad utf8", []byte{2, 0xc3, 0x28}, func(d *Decoder) error { _, e := d.String(); return e }},
		{"case out of range", []byte{8}, func(d *Decoder) error { _, e := DecodeError(d); return e }},
	}
	for _, c := range bad {
		if err := c.f(NewDecoder(c.b)); err == nil || !IsValueError(err) {
			t.Errorf("%s: %v", c.name, err)
		}
	}
	// Non-minimal encodings within the byte limit are accepted (as the
	// Rust decoder does).
	if v, err := NewDecoder([]byte{0x80, 0x00}).U32(); err != nil || v != 0 {
		t.Errorf("padded 0: %d %v", v, err)
	}
	if v, err := NewDecoder([]byte{0xff, 0x7f}).S32(); err != nil || v != -1 {
		t.Errorf("padded -1: %d %v", v, err)
	}
}

func TestFramesRejectedFromTheHeader(t *testing.T) {
	var d FrameDecoder
	h := binary.LittleEndian.AppendUint32(nil, MaxFrame+1)
	d.Push(append(h, 0, 0, 0, 0, 0))
	if _, err := d.Next(); err == nil {
		t.Error("oversized frame accepted")
	}
	d = FrameDecoder{}
	d.Push([]byte{0, 0, 0, 0, 1, 0, 0, 0, 0x10})
	if _, err := d.Next(); err == nil {
		t.Error("undefined flag accepted")
	}
	if _, err := (Frame{Flags: 0x80}).AppendTo(nil); err == nil {
		t.Error("encoder wrote an undefined flag")
	}
	if _, err := (Frame{Payload: make([]byte, MaxFrame+1)}).AppendTo(nil); err == nil {
		t.Error("encoder wrote an oversized frame")
	}
	// Byte by byte reassembly.
	var wire []byte
	wire, _ = (Frame{Channel: 7, Flags: FlagEnd | FlagHandle}).AppendTo(wire)
	wire, _ = (Frame{Channel: 0, Payload: []byte("hello")}).AppendTo(wire)
	d = FrameDecoder{}
	var got []Frame
	for _, b := range wire {
		d.Push([]byte{b})
		for {
			f, err := d.Next()
			if err != nil {
				t.Fatal(err)
			}
			if f == nil {
				break
			}
			got = append(got, *f)
		}
	}
	if len(got) != 2 || got[0].Channel != 7 || string(got[1].Payload) != "hello" || !d.Empty() {
		t.Errorf("%+v", got)
	}
}

func TestControlRejected(t *testing.T) {
	long := strings.Repeat("x", MaxControlString+1)
	bad := map[string][]byte{
		"empty":         nil,
		"unknown tag":   {9},
		"tag 0":         {0},
		"trailing":      append(EncodeControl(Shutdown{}), 0),
		"truncated":     EncodeControl(Ping{1})[:5],
		"long string":   EncodeControl(Ready{API: long}),
		"many grants":   EncodeControl(Hello{Granted: make([]string, MaxGrants+1)}),
		"not utf8":      {tagReady, 1, 0, 1, 0, 0, 0, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0},
		"string length": {tagReady, 1, 0, 0xff, 0xff, 0xff, 0xff},
		"oversized":     make([]byte, MaxControl+1),
	}
	for name, b := range bad {
		if _, err := DecodeControl(b); err == nil {
			t.Errorf("%s accepted", name)
		}
	}
}

func TestCallPayloads(t *testing.T) {
	for _, n := range []string{"", "Fs.open", "fs open", strings.Repeat("a", MaxName+1)} {
		if _, _, err := ParseRequest(RequestPayload(n, nil)); err == nil {
			t.Errorf("name %q accepted", n)
		}
	}
	if _, err := ParseResponse([]byte{2}); err == nil {
		t.Error("status 2 accepted")
	}
	if _, err := ParseResponse(append(FailedResponse("x").Payload(), 0)); err == nil {
		t.Error("trailing bytes after a failure accepted")
	}
	// Large messages split at MaxFrame and reassemble.
	big := bytes.Repeat([]byte{7}, 2*MaxFrame+5)
	frames := SplitFrames(3, FlagOpen, RequestPayload("fs.replace", big))
	if len(frames) != 3 || frames[0].Flags != FlagOpen || frames[2].Flags != FlagEnd {
		t.Fatalf("%d frames", len(frames))
	}
	a := newAssembler()
	var msg *message
	for i := range frames {
		m, _, err := a.push(&frames[i], func(uint32) bool { return false })
		if err != nil {
			t.Fatal(err)
		}
		msg = m
	}
	name, args, err := ParseRequest(msg.payload)
	if err != nil || name != "fs.replace" || !bytes.Equal(args, big) {
		t.Fatal("reassembly")
	}
	// Channel rules.
	a = newAssembler()
	push := func(ch uint32, fl uint8, awaiting bool) error {
		_, _, err := a.push(&Frame{Channel: ch, Flags: fl}, func(uint32) bool { return awaiting })
		return err
	}
	if push(2, FlagOpen|FlagEnd, false) == nil {
		t.Error("host opened an even channel")
	}
	if push(5, FlagOpen|FlagEnd, false) != nil {
		t.Error("host call refused")
	}
	if push(3, FlagOpen|FlagEnd, false) == nil {
		t.Error("host reused a lower channel")
	}
	if push(9, FlagEnd, false) == nil {
		t.Error("frame on a channel never opened")
	}
	if push(4, FlagEnd, false) == nil {
		t.Error("response nobody waits for")
	}
	if push(4, FlagEnd, true) != nil {
		t.Error("awaited response refused")
	}
	for ch := uint32(7); ch < 7+2*MaxOpenCalls; ch += 2 {
		if err := push(ch, FlagOpen, false); err != nil {
			t.Fatalf("channel %d: %v", ch, err)
		}
	}
	if push(7+2*MaxOpenCalls, FlagOpen, false) == nil {
		t.Error("more than 64 calls in flight")
	}
	// Message size cap.
	a = newAssembler()
	chunk := make([]byte, MaxFrame)
	var err2 error
	for i := 0; i < 18 && err2 == nil; i++ {
		fl := uint8(0)
		if i == 0 {
			fl = FlagOpen
		}
		_, _, err2 = a.push(&Frame{Channel: 1, Flags: fl, Payload: chunk}, func(uint32) bool { return false })
	}
	if err2 == nil {
		t.Error("message over 17 MiB accepted")
	}
}

func TestErrorText(t *testing.T) {
	want := map[ErrorKind]string{
		KindDenied: "denied: m", KindInvalid: "invalid: m", KindGone: "gone", KindLimited: "limited",
		KindQuota: "quota", KindCancelled: "cancelled", KindUnsupported: "unsupported: m", KindOther: "other: m",
	}
	for k, w := range want {
		e := &Error{Kind: k, Message: "m"}
		if e.Error() != w {
			t.Errorf("%v: %q", k, e.Error())
		}
		var en Encoder
		e.Encode(&en)
		d := NewDecoder(en.Bytes())
		got, err := DecodeError(d)
		if err != nil || got.Kind != k || d.Finish() != nil {
			t.Errorf("%v round trip", k)
		}
	}
}
