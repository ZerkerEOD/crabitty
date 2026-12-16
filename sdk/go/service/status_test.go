package service

import "testing"

// Broken, the arguments would leave the WIT's order, an icon would travel
// under another case index than the Rust crate's (plugin_rpc::status), or
// a nil icon or text would not be the option's none.
func TestSetStatusIconArguments(t *testing.T) {
	var e Encoder
	w := uint64(2)
	icon := IconRobot
	short := "15"
	encodeSetStatusIcon(&e, "n", &w, &icon, &short)
	want := []byte{1, 'n', 1, 2, 1, 2, 1, 2, '1', '5'}
	if string(e.Bytes()) != string(want) {
		t.Errorf("got %x, want %x", e.Bytes(), want)
	}
	var none Encoder
	encodeSetStatusIcon(&none, "n", nil, nil, nil)
	if string(none.Bytes()) != string([]byte{1, 'n', 0, 0, 0}) {
		t.Errorf("none: %x", none.Bytes())
	}
	if IconCheck != 0 || IconShield != 3 || IconRecord != 4 || IconSearch != 10 {
		t.Error("case indices differ from the WIT")
	}
}
