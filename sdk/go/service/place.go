package service

// API 1.4 (WIRE.md 5.7): where a pane runs (sessions3.pane-place). The
// encoding follows the WIT field and case order exactly and is pinned by
// the Rust crate's fixtures.

// NameSessions3PanePlace is sessions3.pane-place.
const NameSessions3PanePlace = "sessions3.pane-place"

// ServiceLink is sessions3.service-link: how the window reaches the
// service that runs a pane.
type ServiceLink uint32

// The cases of ServiceLink.
const (
	// LinkThisService is this computer's own service, of the account the
	// window runs as.
	LinkThisService ServiceLink = iota
	// LinkOtherComputer is a service on another computer.
	LinkOtherComputer
	// LinkOtherAccount is another account's service on this computer.
	LinkOtherAccount
)

// ServicePane is sessions3.service-pane: a pane in the ids of the service
// that runs it.
type ServicePane struct {
	Session, Pane uint64
	Link          ServiceLink
	ReadOnly      bool
	Tmux          bool
}

// PanePlace is sessions3.place: Session is nil for a pane of this process
// (here).
type PanePlace struct {
	Session *ServicePane
}

// Encode appends the value.
func (p *PanePlace) Encode(e *Encoder) {
	if p.Session == nil {
		e.Case(0)
		return
	}
	e.Case(1)
	e.U64(p.Session.Session)
	e.U64(p.Session.Pane)
	e.Case(uint32(p.Session.Link))
	e.Bool(p.Session.ReadOnly)
	e.Bool(p.Session.Tmux)
}

// DecodePanePlace reads a place.
func DecodePanePlace(d *Decoder) (PanePlace, error) {
	c, err := d.Case(2)
	if err != nil || c == 0 {
		return PanePlace{}, err
	}
	var s ServicePane
	if s.Session, err = d.U64(); err != nil {
		return PanePlace{}, err
	}
	if s.Pane, err = d.U64(); err != nil {
		return PanePlace{}, err
	}
	l, err := d.Case(3)
	if err != nil {
		return PanePlace{}, err
	}
	s.Link = ServiceLink(l)
	if s.ReadOnly, err = d.Bool(); err != nil {
		return PanePlace{}, err
	}
	if s.Tmux, err = d.Bool(); err != nil {
		return PanePlace{}, err
	}
	return PanePlace{Session: &s}, nil
}

// PanePlace says where a pane runs (sessions3.pane-place): here, or in a
// session of a background session service with that service's ids.
// Capability: terminal.info.
func (c *Conn) PanePlace(pane uint64) (PanePlace, error) {
	var e Encoder
	e.U64(pane)
	d, _, err := c.call(NameSessions3PanePlace, &e)
	if err != nil {
		return PanePlace{}, err
	}
	ok, err := d.Result()
	if err != nil {
		return PanePlace{}, err
	}
	if !ok {
		return PanePlace{}, errResult(d)
	}
	p, err := DecodePanePlace(d)
	if err != nil {
		return PanePlace{}, err
	}
	return p, d.Finish()
}
