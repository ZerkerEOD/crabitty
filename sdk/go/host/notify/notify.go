// Package notify holds the types of notification channel kinds (WIT
// interface `notify-channel`, API 1.1; remote-sessions spec 14). A plugin
// declaring [[channel_kind]] sets the ValidateChannel and Deliver handlers
// of plugin.Handlers.
package notify

// Delivery is one delivery of one event to one configured channel.
type Delivery struct {
	// EventID is the event's ULID, the same on every retry.
	EventID string
	// Channel is the configured channel's name.
	Channel string
	// Kind is one of the manifest's [[channel_kind]] ids.
	Kind string
	// OptionsJSON is the channel's options as a JSON object.
	OptionsJSON string
	// Secret is the secret the channel names, resolved by the core; nil
	// when it names none. Never log it.
	Secret *string
	// Text is rendered per the channel's template. It contains untrusted
	// text: never render it as markup.
	Text string
	// EnvelopeJSON is the spec 12.1 envelope.
	EnvelopeJSON string
	// Attempt is 1 for the first attempt.
	Attempt uint32
}

// Delivered is a successful delivery.
type Delivered struct {
	// Receipt identifies the message at the service, for the event log (at
	// most 256 bytes), if anything.
	Receipt *string
}

// Error is a failed delivery; return it from Deliver. Any other error is
// treated as Retryable false.
type Error struct {
	// Retryable: the core retries with backoff (up to 24 hours).
	Retryable bool
	// Message is for the event log (at most 1 KiB; never the secret).
	Message string
}

func (e *Error) Error() string { return e.Message }

// Retry is a failure the core retries.
func Retry(message string) *Error { return &Error{Retryable: true, Message: message} }

// Fatal is a failure that retrying cannot fix.
func Fatal(message string) *Error { return &Error{Message: message} }

// String leaves the secret and the text out, so printing a Delivery (%v,
// %+v, %s) never leaks the channel's token.
func (d Delivery) String() string {
	secret := "none"
	if d.Secret != nil {
		secret = "<redacted>"
	}
	return "Delivery{EventID:" + d.EventID + " Channel:" + d.Channel + " Kind:" + d.Kind +
		" Secret:" + secret + " Attempt:" + uitoa(d.Attempt) + "}"
}

// GoString is String, for %#v.
func (d Delivery) GoString() string { return "notify." + d.String() }

func uitoa(n uint32) string {
	if n == 0 {
		return "0"
	}
	var b [10]byte
	i := len(b)
	for n > 0 {
		i--
		b[i] = byte('0' + n%10)
		n /= 10
	}
	return string(b[i:])
}
