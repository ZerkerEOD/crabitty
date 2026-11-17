package service

import (
	"fmt"
	"strings"
	"testing"
)

func TestServiceDeliveryNeverPrintsItsSecret(t *testing.T) {
	secret := "123456:SECRET-token"
	d := Delivery{
		EventID: "01J", Channel: "phone", Kind: "telegram",
		OptionsJSON: `{"url":"https://h/TOKEN-in-url"}`, Secret: &secret, Attempt: 12,
	}
	for _, verb := range []string{"%v", "%+v", "%s", "%#v"} {
		for _, v := range []any{d, &d} {
			s := fmt.Sprintf(verb, v)
			if strings.Contains(s, "SECRET") || strings.Contains(s, "TOKEN") ||
				!strings.Contains(s, "<redacted>") || !strings.Contains(s, "Attempt:12") {
				t.Fatalf("%s: %s", verb, s)
			}
		}
	}
}
