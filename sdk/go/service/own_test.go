package service

import (
	"bytes"
	"testing"
)

// Broken, a field of the state or an argument would be read or written out
// of the WIT's order: the bytes are those the Rust crate's own test pins
// (plugin_rpc::own).
func TestAPI18Layouts(t *testing.T) {
	state := []byte{
		2, '/', 'r', 1, 1, 'm', 0, 1, 1, 'o', 1, 1, 1, 2, 3, 4, 5, 6, 7, 1, 0,
	}
	s, err := decodePaneState(NewDecoder(append([]byte{1}, state...)))
	if err != nil {
		t.Fatal(err)
	}
	if s.Root != "/r" || *s.Branch != "m" || s.Commit != nil || *s.Follows != "o" ||
		*s.Ahead != 1 || *s.Behind != 2 || s.Staged != 3 || s.Changed != 4 ||
		s.Untracked != 5 || s.Conflicts != 6 || s.Stashes != 7 || !s.StateRead || s.WhyNot != nil {
		t.Errorf("got %+v", s)
	}
	if s, err := decodePaneState(NewDecoder([]byte{0})); err != nil || s != nil {
		t.Errorf("no repository: %+v, %v", s, err)
	}
	if _, err := decodePaneState(NewDecoder(state[:5])); err == nil {
		t.Error("a cut answer was read")
	}

	var e Encoder
	cwd, window := "/r", uint64(9)
	encodeOpenOwnProgram(&e, []string{"screen"}, &cwd, PlaceSplitDown, &window)
	want := []byte{1, 6, 's', 'c', 'r', 'e', 'e', 'n', 1, 2, '/', 'r', 2, 1, 9}
	if !bytes.Equal(e.Bytes(), want) {
		t.Errorf("got %x, want %x", e.Bytes(), want)
	}
	if uint32(Icon3Branch) != uint32(IconSearch)+1 {
		t.Error("branch does not follow the icons of ui2")
	}
}
