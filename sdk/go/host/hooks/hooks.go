// Package hooks answers hook calls (WIT interfaces `hooks` and
// `hooks-guest`, API 1.1; remote-sessions spec 16.3). A program ran
// `<launcher> hook <plugin-id> <name> ...`; the OnHook handler of
// plugin.Handlers answers at once (Done, NoDecision) or returns Pending and
// answers later with Reply or Release, before the hook's declared timeout.
// Session daemon only; only hooks the manifest declares ([[hook]]).
package hooks

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	wh "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_hooks"
	whg "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_hooks_guest"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Call is one hook call. Everything in it came from the program that ran
// the hook and is untrusted.
type Call struct {
	// ID names the call for Reply and Release.
	ID uint64
	// Hook is the hook's name (one of the manifest's [[hook]] names).
	Hook string
	// Args are the remaining arguments (at most 16, each at most 4 KiB).
	Args []string
	// Payload is the hook program's standard input (at most 1 MiB).
	Payload []byte
	// Pane is the pane the program says it runs in, if any.
	Pane *types.PaneID
	// Verified: the daemon found the caller below that pane's shell. Never
	// hold a decision for an unverified call.
	Verified bool
}

// FromWIT converts the generated record (used by package plugin).
func FromWIT(c whg.HookCall) Call {
	return Call{ID: c.CallId, Hook: c.Hook, Args: c.Args, Payload: c.Payload, Pane: conv.Ptr(c.Pane), Verified: c.Verified}
}

// Answer is what OnHook returns. The zero Answer is NoDecision.
type Answer struct {
	kind answerKind
	data []byte
}

type answerKind uint8

const (
	noDecision answerKind = iota
	done
	pending
)

// Done answers with the bytes the hook program prints (at most 1 MiB).
func Done(output []byte) Answer { return Answer{kind: done, data: output} }

// Pending answers later, with Reply or Release.
func Pending() Answer { return Answer{kind: pending} }

// NoDecision answers with nothing: the program sees no output.
func NoDecision() Answer { return Answer{} }

// ToWIT converts the answer (used by package plugin).
func (a Answer) ToWIT() whg.HookReply {
	switch a.kind {
	case done:
		return whg.MakeHookReplyDone(a.data)
	case pending:
		return whg.MakeHookReplyPending()
	}
	return whg.MakeHookReplyNone()
}

// Reply answers a pending call: output becomes the hook program's standard
// output (at most 1 MiB). Gone after the hook's timeout.
func Reply(callID uint64, output []byte) error {
	return conv.Unit(wh.Reply(callID, output))
}

// Release ends a pending call with no decision.
func Release(callID uint64) { wh.Release(callID) }
