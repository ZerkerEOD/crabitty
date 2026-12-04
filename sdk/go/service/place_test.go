package service

import "testing"

// The API 1.4 fixtures (WIRE.md 5.7).
func placeFixtures() map[string][]byte {
	p := PanePlace{Session: &ServicePane{Session: 5, Pane: 31, Link: LinkThisService}}
	return map[string][]byte{
		"request-sessions3-pane-place":  req(NameSessions3PanePlace, func(e *Encoder) { e.U64(31) }),
		"response-sessions3-pane-place": ret(func(e *Encoder) { e.Ok(); p.Encode(e) }),
	}
}

func TestPlaceFixtures(t *testing.T) {
	for name, want := range placeFixtures() {
		if got := fixture(t, name); string(got) != string(want) {
			t.Errorf("%s: fixture %x, Go encoder %x", name, got, want)
		}
	}
	r, _ := ParseResponse(fixture(t, "response-sessions3-pane-place"))
	d := NewDecoder(r.Value)
	if ok, err := d.Result(); !ok || err != nil {
		t.Fatalf("not ok: %v", err)
	}
	p, err := DecodePanePlace(d)
	if err != nil || p.Session == nil || p.Session.Pane != 31 || p.Session.Link != LinkThisService || d.Finish() != nil {
		t.Errorf("place %+v %v", p, err)
	}
	// Here, an unknown link and a bool other than 0 or 1 are refused or read.
	if p, err := DecodePanePlace(NewDecoder([]byte{0})); err != nil || p.Session != nil {
		t.Errorf("here: %+v %v", p, err)
	}
	if _, err := DecodePanePlace(NewDecoder([]byte{1, 1, 2, 3, 0, 0})); err == nil {
		t.Error("unknown link accepted")
	}
	if _, err := DecodePanePlace(NewDecoder([]byte{1, 1, 2, 0, 2, 0})); err == nil {
		t.Error("bool 2 accepted")
	}
}
