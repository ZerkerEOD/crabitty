// Package types holds the plugin API's shared types (WIT interface
// `types`): ids, the error every host call can return, key-value pairs and
// log levels.
package types

// PaneID names a pane. Process-unique, never reused while the process runs.
type PaneID = uint64

// TabID names a tab.
type TabID = uint64

// WindowID names a window.
type WindowID = uint64

// TimestampMs is wall-clock time in milliseconds since the Unix epoch, for
// display and logs only.
type TimestampMs = uint64

// ErrorKind says why a host call failed.
type ErrorKind uint8

// The cases of the WIT `error` variant, in declaration order.
const (
	// Denied: the capability the call needs is not granted (Message names it).
	Denied ErrorKind = iota
	// Invalid: an argument is malformed or over a limit (Message says what).
	Invalid
	// Gone: the pane, tab, window, prompt or panel no longer exists.
	Gone
	// Limited: a rate limit was hit; the call may be retried later.
	Limited
	// Quota: a storage quota is full.
	Quota
	// Cancelled: the user declined.
	Cancelled
	// Unsupported: not available on this platform, build or trust level
	// (Message says why).
	Unsupported
	// Other: anything else (a message for the plugin's log).
	Other
)

var kindNames = [...]string{"denied", "invalid", "gone", "limited", "quota", "cancelled", "unsupported", "other"}

// String is the case's WIT name.
func (k ErrorKind) String() string {
	if int(k) < len(kindNames) {
		return kindNames[k]
	}
	return "unknown"
}

// HasMessage reports whether the case carries a string.
func (k ErrorKind) HasMessage() bool {
	switch k {
	case Denied, Invalid, Unsupported, Other:
		return true
	}
	return false
}

// Error is a failed host call. Every host function of the SDK returns it
// (as an `error`) when the host answers with the WIT `error`.
type Error struct {
	Kind ErrorKind
	// Message is the case's string for denied, invalid, unsupported and
	// other; empty for the others.
	Message string
}

// Error formats the error as `<case>` or `<case>: <message>`, the same text
// the Rust SDK's Display gives.
func (e *Error) Error() string {
	if e.Kind.HasMessage() {
		return e.Kind.String() + ": " + e.Message
	}
	return e.Kind.String()
}

// Is lets errors.Is compare by kind: errors.Is(err, &types.Error{Kind: types.Denied}).
func (e *Error) Is(target error) bool {
	t, ok := target.(*Error)
	return ok && t.Kind == e.Kind && (t.Message == "" || t.Message == e.Message)
}

// KindOf returns the kind of a host error, and false for any other error
// (and nil).
func KindOf(err error) (ErrorKind, bool) {
	for err != nil {
		if e, ok := err.(*Error); ok {
			return e.Kind, true
		}
		u, ok := err.(interface{ Unwrap() error })
		if !ok {
			break
		}
		err = u.Unwrap()
	}
	return 0, false
}

// IsDenied reports whether err is a host error of kind Denied.
func IsDenied(err error) bool {
	k, ok := KindOf(err)
	return ok && k == Denied
}

// KeyValue is a string pair.
type KeyValue struct {
	Key   string
	Value string
}

// LogLevel is a log line's severity.
type LogLevel uint8

// Log levels, in declaration order.
const (
	Trace LogLevel = iota
	Debug
	Info
	Warn
	ErrorLevel
)
