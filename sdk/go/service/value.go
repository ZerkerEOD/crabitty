package service

import (
	"errors"
	"unicode/utf8"
)

// ValueError is a malformed call payload (WIRE.md section 5).
type ValueError struct{ Reason string }

func (e *ValueError) Error() string { return "bad payload: " + e.Reason }

func verr(reason string) error { return &ValueError{Reason: reason} }

// Encoder builds a call payload in the component-model value encoding
// (WIRE.md section 5). The zero value is ready to use. Authors call
// functions of the plugin world the SDK has no typed wrapper for by
// encoding the arguments in declaration order and passing Bytes to
// Conn.Call.
type Encoder struct{ buf []byte }

// Bytes returns the encoded bytes.
func (e *Encoder) Bytes() []byte { return e.buf }

// Raw appends bytes unchanged.
func (e *Encoder) Raw(b []byte) { e.buf = append(e.buf, b...) }

// U8 appends one byte.
func (e *Encoder) U8(v uint8) { e.buf = append(e.buf, v) }

// Bool appends 0 or 1.
func (e *Encoder) Bool(v bool) {
	if v {
		e.buf = append(e.buf, 1)
	} else {
		e.buf = append(e.buf, 0)
	}
}

// ULEB appends an unsigned LEB128 value.
func (e *Encoder) ULEB(v uint64) {
	for {
		b := byte(v & 0x7f)
		v >>= 7
		if v == 0 {
			e.buf = append(e.buf, b)
			return
		}
		e.buf = append(e.buf, b|0x80)
	}
}

// SLEB appends a signed LEB128 value (two's complement, not zigzag).
func (e *Encoder) SLEB(v int64) {
	for {
		b := byte(v & 0x7f)
		v >>= 7 // arithmetic shift
		if (v == 0 && b&0x40 == 0) || (v == -1 && b&0x40 != 0) {
			e.buf = append(e.buf, b)
			return
		}
		e.buf = append(e.buf, b|0x80)
	}
}

// U16 appends a u16.
func (e *Encoder) U16(v uint16) { e.ULEB(uint64(v)) }

// U32 appends a u32.
func (e *Encoder) U32(v uint32) { e.ULEB(uint64(v)) }

// U64 appends a u64.
func (e *Encoder) U64(v uint64) { e.ULEB(v) }

// S32 appends an s32.
func (e *Encoder) S32(v int32) { e.SLEB(int64(v)) }

// S64 appends an s64.
func (e *Encoder) S64(v int64) { e.SLEB(v) }

// Len appends a list length or element count.
func (e *Encoder) Len(n int) { e.ULEB(uint64(n)) }

// String appends a string.
func (e *Encoder) String(s string) {
	e.Len(len(s))
	e.buf = append(e.buf, s...)
}

// ByteList appends a list<u8>.
func (e *Encoder) ByteList(b []byte) {
	e.Len(len(b))
	e.buf = append(e.buf, b...)
}

// Strings appends a list<string>.
func (e *Encoder) Strings(l []string) {
	e.Len(len(l))
	for _, s := range l {
		e.String(s)
	}
}

// Case appends a variant or enum case index.
func (e *Encoder) Case(i uint32) { e.U32(i) }

// None appends option none.
func (e *Encoder) None() { e.buf = append(e.buf, 0) }

// Some appends the option-some tag; the payload follows.
func (e *Encoder) Some() { e.buf = append(e.buf, 1) }

// OptString appends option<string>.
func (e *Encoder) OptString(s *string) {
	if s == nil {
		e.None()
		return
	}
	e.Some()
	e.String(*s)
}

// OptU64 appends option<u64>.
func (e *Encoder) OptU64(v *uint64) {
	if v == nil {
		e.None()
		return
	}
	e.Some()
	e.U64(*v)
}

// Ok appends the result-ok tag; the payload, if any, follows.
func (e *Encoder) Ok() { e.buf = append(e.buf, 0) }

// Err appends the result-err tag; the payload, if any, follows.
func (e *Encoder) Err() { e.buf = append(e.buf, 1) }

// Decoder reads a call payload. Every method fails rather than trusting a
// length beyond the bytes left.
type Decoder struct{ rest []byte }

// NewDecoder reads b.
func NewDecoder(b []byte) *Decoder { return &Decoder{rest: b} }

// Remaining is the number of unread bytes.
func (d *Decoder) Remaining() int { return len(d.rest) }

// Finish fails when bytes are left.
func (d *Decoder) Finish() error {
	if len(d.rest) != 0 {
		return verr("trailing bytes")
	}
	return nil
}

// Take reads n raw bytes.
func (d *Decoder) Take(n int) ([]byte, error) {
	if n < 0 || n > len(d.rest) {
		return nil, verr("truncated")
	}
	b := d.rest[:n:n]
	d.rest = d.rest[n:]
	return b, nil
}

// U8 reads one byte.
func (d *Decoder) U8() (uint8, error) {
	b, err := d.Take(1)
	if err != nil {
		return 0, err
	}
	return b[0], nil
}

// Bool reads 0 or 1; any other byte is an error.
func (d *Decoder) Bool() (bool, error) {
	b, err := d.U8()
	if err != nil {
		return false, err
	}
	switch b {
	case 0:
		return false, nil
	case 1:
		return true, nil
	}
	return false, verr("bool must be 0 or 1")
}

func (d *Decoder) uleb(bits uint, maxBytes int) (uint64, error) {
	var v uint64
	for i := 0; i < maxBytes; i++ {
		b, err := d.U8()
		if err != nil {
			return 0, err
		}
		shift := uint(7 * i)
		group := uint64(b & 0x7f)
		if shift > 0 && group>>(64-shift) != 0 {
			// Bits beyond 64: over every type's range.
			return 0, verr("integer overflow")
		}
		v |= group << shift
		if b&0x80 == 0 {
			if bits < 64 && v>>bits != 0 {
				return 0, verr("integer overflow")
			}
			return v, nil
		}
	}
	return 0, verr("integer too long")
}

func (d *Decoder) sleb(bits uint, maxBytes int) (int64, error) {
	// Accumulate in 128 bits (hi:lo) so 10 groups of 7 bits fit.
	var lo, hi uint64
	for i := 0; i < maxBytes; i++ {
		b, err := d.U8()
		if err != nil {
			return 0, err
		}
		shift := uint(7 * i)
		group := uint64(b & 0x7f)
		if shift < 64 {
			lo |= group << shift
			if shift > 57 {
				hi |= group >> (64 - shift)
			}
		} else {
			hi |= group << (shift - 64)
		}
		if b&0x80 == 0 {
			used := shift + 7
			if b&0x40 != 0 {
				// Sign-extend from bit `used`.
				if used < 64 {
					lo |= ^uint64(0) << used
					hi = ^uint64(0)
				} else {
					hi |= ^uint64(0) << (used - 64)
				}
			}
			// The value fits int64 when hi is the sign extension of lo.
			v := int64(lo)
			if (v < 0 && hi != ^uint64(0)) || (v >= 0 && hi != 0) {
				return 0, verr("integer overflow")
			}
			if bits < 64 {
				min := -(int64(1) << (bits - 1))
				max := int64(1)<<(bits-1) - 1
				if v < min || v > max {
					return 0, verr("integer overflow")
				}
			}
			return v, nil
		}
	}
	return 0, verr("integer too long")
}

// U16 reads a u16 (at most 3 bytes).
func (d *Decoder) U16() (uint16, error) {
	v, err := d.uleb(16, 3)
	return uint16(v), err
}

// U32 reads a u32 (at most 5 bytes).
func (d *Decoder) U32() (uint32, error) {
	v, err := d.uleb(32, 5)
	return uint32(v), err
}

// U64 reads a u64 (at most 10 bytes).
func (d *Decoder) U64() (uint64, error) { return d.uleb(64, 10) }

// S32 reads an s32 (at most 5 bytes).
func (d *Decoder) S32() (int32, error) {
	v, err := d.sleb(32, 5)
	return int32(v), err
}

// S64 reads an s64 (at most 10 bytes).
func (d *Decoder) S64() (int64, error) { return d.sleb(64, 10) }

// Len reads a length or count of elements that each take at least
// minSize bytes, refusing counts the remaining bytes cannot hold.
func (d *Decoder) Len(minSize int) (int, error) {
	n, err := d.U32()
	if err != nil {
		return 0, err
	}
	if minSize < 1 {
		minSize = 1
	}
	if uint64(n)*uint64(minSize) > uint64(len(d.rest)) {
		return 0, verr("length beyond the payload")
	}
	return int(n), nil
}

// String reads a UTF-8 string.
func (d *Decoder) String() (string, error) {
	n, err := d.Len(1)
	if err != nil {
		return "", err
	}
	b, err := d.Take(n)
	if err != nil {
		return "", err
	}
	if !utf8.Valid(b) {
		return "", verr("string is not UTF-8")
	}
	return string(b), nil
}

// ByteList reads a list<u8> (a copy).
func (d *Decoder) ByteList() ([]byte, error) {
	n, err := d.Len(1)
	if err != nil {
		return nil, err
	}
	b, err := d.Take(n)
	if err != nil {
		return nil, err
	}
	return append([]byte(nil), b...), nil
}

// Strings reads a list<string>.
func (d *Decoder) Strings() ([]string, error) {
	n, err := d.Len(1)
	if err != nil {
		return nil, err
	}
	out := make([]string, 0, n)
	for i := 0; i < n; i++ {
		s, err := d.String()
		if err != nil {
			return nil, err
		}
		out = append(out, s)
	}
	return out, nil
}

// Case reads a case index below cases.
func (d *Decoder) Case(cases uint32) (uint32, error) {
	c, err := d.U32()
	if err != nil {
		return 0, err
	}
	if c >= cases {
		return 0, verr("unknown case")
	}
	return c, nil
}

// Option reads an option tag: true for some.
func (d *Decoder) Option() (bool, error) {
	b, err := d.U8()
	if err != nil {
		return false, err
	}
	switch b {
	case 0:
		return false, nil
	case 1:
		return true, nil
	}
	return false, verr("option tag must be 0 or 1")
}

// Result reads a result tag: true for ok.
func (d *Decoder) Result() (bool, error) {
	b, err := d.U8()
	if err != nil {
		return false, err
	}
	switch b {
	case 0:
		return true, nil
	case 1:
		return false, nil
	}
	return false, verr("result tag must be 0 or 1")
}

// OptString reads option<string>.
func (d *Decoder) OptString() (*string, error) {
	some, err := d.Option()
	if err != nil || !some {
		return nil, err
	}
	s, err := d.String()
	if err != nil {
		return nil, err
	}
	return &s, nil
}

// OptU64 reads option<u64>.
func (d *Decoder) OptU64() (*uint64, error) {
	some, err := d.Option()
	if err != nil || !some {
		return nil, err
	}
	v, err := d.U64()
	if err != nil {
		return nil, err
	}
	return &v, nil
}

// IsValueError reports whether err is a payload decoding error.
func IsValueError(err error) bool {
	var v *ValueError
	return errors.As(err, &v)
}
