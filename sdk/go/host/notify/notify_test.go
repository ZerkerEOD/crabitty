package notify

import (
	"fmt"
	"strings"
	"testing"
)

func TestDeliveryNeverPrintsItsSecret(t *testing.T) {
	secret := "123456:SECRET-token"
	d := Delivery{EventID: "01J", Channel: "phone", Kind: "telegram", Secret: &secret, Attempt: 12}
	for _, verb := range []string{"%v", "%+v", "%s", "%#v"} {
		s := fmt.Sprintf(verb, d)
		if strings.Contains(s, "SECRET") || !strings.Contains(s, "<redacted>") || !strings.Contains(s, "Attempt:12") {
			t.Fatalf("%s: %s", verb, s)
		}
	}
	p := fmt.Sprintf("%v", &d)
	if strings.Contains(p, "SECRET") {
		t.Fatalf("pointer: %s", p)
	}
}
