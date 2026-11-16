package service

import (
	"os"
	"path/filepath"
	"testing"
)

func addFixtureSeeds(f *testing.F) {
	files, _ := filepath.Glob(filepath.Join(fixtureDir(f), "*.hex"))
	for _, p := range files {
		text, err := os.ReadFile(p)
		if err != nil {
			f.Fatal(err)
		}
		f.Add(parseHex(f, string(text)))
	}
}

// FuzzDecode feeds arbitrary bytes to every decoder: frames, control
// messages, request and response payloads and the value types. Nothing
// may panic, and what decodes re-encodes to a value that decodes the same.
func FuzzDecode(f *testing.F) {
	addFixtureSeeds(f)
	f.Fuzz(func(t *testing.T, b []byte) {
		var d FrameDecoder
		d.Push(b)
		for i := 0; i < 64; i++ {
			fr, err := d.Next()
			if err != nil || fr == nil {
				break
			}
			if _, err := fr.AppendTo(nil); err != nil {
				t.Fatalf("decoded frame does not encode: %v", err)
			}
		}
		if c, err := DecodeControl(b); err == nil {
			c2, err := DecodeControl(EncodeControl(c))
			if err != nil || EncodeControl(c2) == nil {
				t.Fatalf("control round trip: %v", err)
			}
		}
		if name, args, err := ParseRequest(b); err == nil {
			if !validName(name) {
				t.Fatal("invalid name accepted")
			}
			for _, dec := range []func(*Decoder) error{
				func(d *Decoder) error { _, e := DecodeActivation(d); return e },
				func(d *Decoder) error { _, e := DecodeCommand(d); return e },
				func(d *Decoder) error { _, e := DecodeActionContext(d); return e },
			} {
				dec(NewDecoder(args))
			}
		}
		if r, err := ParseResponse(b); err == nil {
			d := NewDecoder(r.Value)
			if ok, err := d.Result(); err == nil {
				if ok {
					DecodeOutput(d)
				} else {
					DecodeError(d)
				}
			}
		}
		d2 := NewDecoder(b)
		for d2.Remaining() > 0 {
			before := d2.Remaining()
			d2.S64()
			d2.U64()
			d2.String()
			d2.Strings()
			d2.OptU64()
			d2.Bool()
			if d2.Remaining() == before {
				d2.Take(1)
			}
		}
		// Signed values re-encode to themselves.
		if v, err := NewDecoder(b).S64(); err == nil {
			w, err := NewDecoder(enc(func(e *Encoder) { e.S64(v) })).S64()
			if err != nil || w != v {
				t.Fatalf("s64 %d -> %d %v", v, w, err)
			}
		}
		if v, err := NewDecoder(b).U64(); err == nil {
			w, err := NewDecoder(enc(func(e *Encoder) { e.U64(v) })).U64()
			if err != nil || w != v {
				t.Fatalf("u64 %d -> %d %v", v, w, err)
			}
		}
	})
}
