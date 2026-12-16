package service

// API 1.7 (WIRE.md 5.10): an icon from a fixed list and a short text for a
// status item (ui2.set-status-icon). The encoding follows the WIT field and
// case order exactly.

// NameUI2SetStatusIcon is ui2.set-status-icon.
const NameUI2SetStatusIcon = "ui2.set-status-icon"

// StatusShortMax is the most characters of the short text beside an icon;
// the host cuts a longer one.
const StatusShortMax = 12

// StatusIcon is ui2.status-icon: the icons a plugin may name for a status
// item. The terminal draws them itself, tinted by the theme.
type StatusIcon uint32

// The cases of StatusIcon, in WIT order.
const (
	// IconCheck is a check mark: something finished, or all is well.
	IconCheck StatusIcon = iota
	// IconCross is a cross: something failed or is switched off.
	IconCross
	// IconRobot is a robot's head: agents or automatic helpers.
	IconRobot
	// IconShield is a shield: protection or a record kept safe.
	IconShield
	// IconRecord is a recording dot: something records right now.
	IconRecord
	// IconPlug is a plug: a connection or a link to another program.
	IconPlug
	// IconPeople is two people: sharing, or others who take part.
	IconPeople
	// IconLock is a padlock: something locked or private.
	IconLock
	// IconAlert is an attention triangle: something needs the person.
	IconAlert
	// IconBell is a bell: notifications waiting.
	IconBell
	// IconSearch is a magnifier: a search or a watch on something.
	IconSearch
)

// encodeSetStatusIcon appends the arguments of ui2.set-status-icon. A nil
// icon takes the icon away (short is then ignored by the host).
func encodeSetStatusIcon(e *Encoder, item string, window *uint64, icon *StatusIcon, short *string) {
	e.String(item)
	e.OptU64(window)
	if icon == nil {
		e.None()
	} else {
		e.Some()
		e.Case(uint32(*icon))
	}
	e.OptString(short)
}

// SetStatusIcon shows icon and the short text beside it (a count or a word
// or two, at most StatusShortMax characters) for the status item item the
// manifest declares, in window (nil: every window), where the person chose
// icons; a nil icon takes it away again. The choice is kept beside the
// item's status value and independently of it, and shares its limit of 10
// updates a second. A host older than API 1.7 answers with *CallFailed
// (unknown function): go on with the words alone then.
// Capability: ui.status.
func (c *Conn) SetStatusIcon(item string, window *uint64, icon *StatusIcon, short *string) error {
	var e Encoder
	encodeSetStatusIcon(&e, item, window, icon, short)
	d, _, err := c.call(NameUI2SetStatusIcon, &e)
	if err != nil {
		return err
	}
	return unitResult(d)
}
