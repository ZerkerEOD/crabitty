package service

// API 1.8 (WIRE.md 5.11): the plugin's own program in a pane
// (own-program.open), the state of the repository a pane's folder is in
// (git.pane-state), and the icons of status items with branch
// (ui3.set-status-icon). The encoding follows the WIT field and case order
// exactly. A host older than API 1.8 answers each with *CallFailed
// (unknown function).

// Function names of API 1.8.
const (
	// NameOwnProgramOpen is own-program.open.
	NameOwnProgramOpen = "own-program.open"
	// NameGitPaneState is git.pane-state.
	NameGitPaneState = "git.pane-state"
	// NameUI3SetStatusIcon is ui3.set-status-icon.
	NameUI3SetStatusIcon = "ui3.set-status-icon"
)

// Placement is terminal.placement: where a new pane goes.
type Placement uint32

// The cases of Placement, in WIT order.
const (
	// PlaceNewTab is a new tab.
	PlaceNewTab Placement = iota
	// PlaceSplitRight is a split to the right of the focused pane.
	PlaceSplitRight
	// PlaceSplitDown is a split below the focused pane.
	PlaceSplitDown
	// PlaceNewWindow is a new window.
	PlaceNewWindow
)

// StatusIcon3 is ui3.status-icon: the icons of StatusIcon with the same
// indices, then Icon3Branch.
type StatusIcon3 uint32

// Icon3Branch is a line with a fork: the branch of a repository.
const Icon3Branch StatusIcon3 = 11

// RepositoryState is git.repository-state. The names in it come from the
// repository: untrusted text.
type RepositoryState struct {
	// Root is the top folder of the work tree.
	Root string
	// Branch is nil when none is checked out.
	Branch *string
	// Commit is the commit's first 12 characters, only without a branch.
	Commit *string
	// Follows is the branch it follows, such as origin/main.
	Follows *string
	// Ahead counts commits not pushed, Behind those behind as of the last
	// fetch; nil when it follows nothing.
	Ahead, Behind *uint32
	// Counts of files, and of stash entries.
	Staged, Changed, Untracked, Conflicts, Stashes uint32
	// StateRead is false when git was not asked or did not answer: then
	// only Root, Branch and Commit mean anything.
	StateRead bool
	// WhyNot says why: "settings", "no-git", "failed" or "timed-out".
	WhyNot *string
}

func (d *Decoder) optU32() (*uint32, error) {
	some, err := d.Option()
	if err != nil || !some {
		return nil, err
	}
	v, err := d.U32()
	if err != nil {
		return nil, err
	}
	return &v, nil
}

// DecodeRepositoryState reads a repository state.
func DecodeRepositoryState(d *Decoder) (RepositoryState, error) {
	var s RepositoryState
	var err error
	if s.Root, err = d.String(); err != nil {
		return RepositoryState{}, err
	}
	for _, p := range []**string{&s.Branch, &s.Commit, &s.Follows} {
		if *p, err = d.OptString(); err != nil {
			return RepositoryState{}, err
		}
	}
	for _, p := range []**uint32{&s.Ahead, &s.Behind} {
		if *p, err = d.optU32(); err != nil {
			return RepositoryState{}, err
		}
	}
	for _, p := range []*uint32{&s.Staged, &s.Changed, &s.Untracked, &s.Conflicts, &s.Stashes} {
		if *p, err = d.U32(); err != nil {
			return RepositoryState{}, err
		}
	}
	if s.StateRead, err = d.Bool(); err != nil {
		return RepositoryState{}, err
	}
	if s.WhyNot, err = d.OptString(); err != nil {
		return RepositoryState{}, err
	}
	return s, nil
}

// decodePaneState reads the ok value of git.pane-state: nil for a folder
// in no repository.
func decodePaneState(d *Decoder) (*RepositoryState, error) {
	some, err := d.Option()
	if err != nil {
		return nil, err
	}
	if !some {
		return nil, d.Finish()
	}
	s, err := DecodeRepositoryState(d)
	if err != nil {
		return nil, err
	}
	return &s, d.Finish()
}

// PaneState answers the state of the repository the folder of pane is in,
// nil when it is in none. Only for a folder of this computer. At most 4
// calls a second. Capabilities: process.spawn:git and terminal.info.
func (c *Conn) PaneState(pane uint64) (*RepositoryState, error) {
	var e Encoder
	e.U64(pane)
	d, _, err := c.call(NameGitPaneState, &e)
	if err != nil {
		return nil, err
	}
	ok, err := d.Result()
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, errResult(d)
	}
	return decodePaneState(d)
}

// encodeOpenOwnProgram appends the arguments of own-program.open.
func encodeOpenOwnProgram(e *Encoder, args []string, cwd *string, placement Placement, window *uint64) {
	e.Strings(args)
	e.OptString(cwd)
	e.Case(uint32(placement))
	e.OptU64(window)
}

// OpenOwnProgram starts the plugin's own program in a pane with args and
// answers the pane. The host finds the program from the manifest. It runs
// as the user, outside the plugin's sandbox. Only for plugins that come
// with the terminal. Capability: pane.open:<the program's file name>.
func (c *Conn) OpenOwnProgram(args []string, cwd *string, placement Placement, window *uint64) (uint64, error) {
	var e Encoder
	encodeOpenOwnProgram(&e, args, cwd, placement, window)
	d, _, err := c.call(NameOwnProgramOpen, &e)
	if err != nil {
		return 0, err
	}
	ok, err := d.Result()
	if err != nil {
		return 0, err
	}
	if !ok {
		return 0, errResult(d)
	}
	pane, err := d.U64()
	if err != nil {
		return 0, err
	}
	return pane, d.Finish()
}

// SetStatusIcon3 is SetStatusIcon with the icon Icon3Branch too (the other
// indices are those of StatusIcon). Capability: ui.status.
func (c *Conn) SetStatusIcon3(item string, window *uint64, icon *StatusIcon3, short *string) error {
	var e Encoder
	// The same layout with a longer list of cases.
	encodeSetStatusIcon(&e, item, window, (*StatusIcon)(icon), short)
	d, _, err := c.call(NameUI3SetStatusIcon, &e)
	if err != nil {
		return err
	}
	return unitResult(d)
}
