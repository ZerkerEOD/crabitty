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
