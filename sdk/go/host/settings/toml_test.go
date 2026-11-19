package settings

import (
	"reflect"
	"testing"

	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
)

func TestParse(t *testing.T) {
	for raw, want := range map[string]int64{"42": 42, "-7": -7, "+1_000": 1000, "0x1f": 31, "0b101": 5, "0o17": 15, "-9223372036854775808": -9223372036854775808} {
		got, ok := ParseInt(raw)
		if !ok || got != want {
			t.Errorf("ParseInt(%q) = %d, %v; want %d", raw, got, ok, want)
		}
	}
	for _, raw := range []string{"", "x", "1__0", "_1", "9223372036854775808", "-0x1", "1.5"} {
		if _, ok := ParseInt(raw); ok {
			t.Errorf("ParseInt(%q) accepted", raw)
		}
	}
	for raw, want := range map[string]string{`"Failed"`: "Failed", `'C:\x'`: `C:\x`, `"a\"b\\c\n"`: "a\"b\\c\n", `"\u00e9"`: "é", ` "x" `: "x"} {
		got, ok := ParseString(raw)
		if !ok || got != want {
			t.Errorf("ParseString(%q) = %q, %v; want %q", raw, got, ok, want)
		}
	}
	for _, raw := range []string{`"open`, `x`, `"a" b`, `"\q"`, `"\ud800"`} {
		if _, ok := ParseString(raw); ok {
			t.Errorf("ParseString(%q) accepted", raw)
		}
	}
	l, ok := ParseStringList(`[ "a", 'b' ,"c",]`)
	if !ok || !reflect.DeepEqual(l, []string{"a", "b", "c"}) {
		t.Errorf("list: %q %v", l, ok)
	}
	if l, ok := ParseStringList(`[]`); !ok || len(l) != 0 {
		t.Errorf("empty list: %q %v", l, ok)
	}
	for _, raw := range []string{`["a" "b"]`, `["a"`, `"a"`, `[1]`} {
		if _, ok := ParseStringList(raw); ok {
			t.Errorf("ParseStringList(%q) accepted", raw)
		}
	}
	v := Values{{Key: "label", Value: `"Failed"`}, {Key: "on", Value: "true"}, {Key: "n", Value: "3"}, {Key: "l", Value: `["x"]`}}
	if v.String("label", "") != "Failed" || !v.Bool("on", false) || v.Int("n", 0) != 3 || v.StringList("l", nil)[0] != "x" {
		t.Errorf("typed getters")
	}
	if v.String("missing", "d") != "d" || v.Int("label", 9) != 9 {
		t.Errorf("defaults")
	}
	_ = types.KeyValue{}
}
