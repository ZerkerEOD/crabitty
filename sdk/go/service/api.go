package service

import "os"

// FSClient is the brokered filesystem of the service world (fs in
// service.wit). The host checks every path against the granted globs and
// opens the file itself. A WIT error comes back as *Error, a call the host
// could not run as *CallFailed.
type FSClient struct{ c *Conn }

// Open opens a file through the host. Capability: fs.read:<glob> or
// fs.write:<glob> matching the canonical path. The caller owns the file.
func (f FSClient) Open(path string, mode OpenMode) (*os.File, error) {
	var e Encoder
	e.String(path)
	e.Case(uint32(mode))
	d, file, err := f.c.call(NameFSOpen, &e)
	if err != nil {
		return nil, err
	}
	fail := func(err error) (*os.File, error) {
		if file != nil {
			file.Close()
		}
		return nil, err
	}
	ok, err := d.Result()
	if err != nil {
		return fail(err)
	}
	if !ok {
		return fail(errResult(d))
	}
	v, err := d.U32()
	if err != nil {
		return fail(err)
	}
	if err := d.Finish(); err != nil {
		return fail(err)
	}
	if file != nil {
		return file, nil
	}
	return fileFromValue(v, path)
}

// Stat reads a file's size, modification time (ms) and kind.
// Capability: fs.read:<glob>.
func (f FSClient) Stat(path string) (Stat, error) {
	var e Encoder
	e.String(path)
	d, _, err := f.c.call(NameFSStat, &e)
	if err != nil {
		return Stat{}, err
	}
	ok, err := d.Result()
	if err != nil {
		return Stat{}, err
	}
	if !ok {
		return Stat{}, errResult(d)
	}
	var s Stat
	if s.Size, err = d.U64(); err != nil {
		return Stat{}, err
	}
	if s.ModifiedMS, err = d.U64(); err != nil {
		return Stat{}, err
	}
	if s.IsDir, err = d.Bool(); err != nil {
		return Stat{}, err
	}
	return s, d.Finish()
}

// Replace atomically replaces a file's contents (at most 16 MiB).
// Capability: fs.write:<glob>.
func (f FSClient) Replace(path string, contents []byte) error {
	var e Encoder
	e.String(path)
	e.ByteList(contents)
	d, _, err := f.c.call(NameFSReplace, &e)
	if err != nil {
		return err
	}
	return unitResult(d)
}

// ListDir returns the names in a directory that match the last component of
// an fs.read glob whose directory it is, sorted (at most 4096).
// Capability: fs.read:<dir>/<pattern>.
func (f FSClient) ListDir(path string) ([]string, error) {
	var e Encoder
	e.String(path)
	d, _, err := f.c.call(NameFSListDir, &e)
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
	names, err := d.Strings()
	if err != nil {
		return nil, err
	}
	return names, d.Finish()
}

// ReplaceIf replaces a file only when its current contents have the
// SHA-256 expectedSHA256 (64 lower-case hex digits; "" = it must not exist).
// It returns false, writing nothing, when they differ.
// Capability: fs.write:<glob>.
func (f FSClient) ReplaceIf(path string, contents []byte, expectedSHA256 string) (bool, error) {
	var e Encoder
	e.String(path)
	e.ByteList(contents)
	e.String(expectedSHA256)
	d, _, err := f.c.call(NameFSReplaceIf, &e)
	if err != nil {
		return false, err
	}
	ok, err := d.Result()
	if err != nil {
		return false, err
	}
	if !ok {
		return false, errResult(d)
	}
	b, err := d.Bool()
	if err != nil {
		return false, err
	}
	return b, d.Finish()
}

// ProcessClient runs programs through the host (process in service.wit).
type ProcessClient struct{ c *Conn }

// Run runs a program on the manifest's process.spawn list to completion.
// Capability: process.spawn:<program>.
func (p ProcessClient) Run(cmd Command) (Output, error) {
	var e Encoder
	cmd.Encode(&e)
	d, _, err := p.c.call(NameProcessRun, &e)
	if err != nil {
		return Output{}, err
	}
	ok, err := d.Result()
	if err != nil {
		return Output{}, err
	}
	if !ok {
		return Output{}, errResult(d)
	}
	o, err := DecodeOutput(d)
	if err != nil {
		return Output{}, err
	}
	return o, d.Finish()
}

// HasAskpass reports whether programs this plugin runs can ask the user
// for a passphrase through the host's prompt (capability: none).
func (p ProcessClient) HasAskpass() (bool, error) {
	var e Encoder
	d, _, err := p.c.call(NameProcessAskpass, &e)
	if err != nil {
		return false, err
	}
	b, err := d.Bool()
	if err != nil {
		return false, err
	}
	return b, d.Finish()
}

// Log writes a line to the plugin's log (log.write; capability: none).
func (c *Conn) Log(level LogLevel, message string) error {
	var e Encoder
	e.Case(uint32(level))
	e.String(message)
	d, _, err := c.call(NameLogWrite, &e)
	if err != nil {
		return err
	}
	return d.Finish()
}

// Notify shows a desktop notification (ui.notify; capability: ui.notify).
func (c *Conn) Notify(title, body string, urgency Urgency) error {
	var e Encoder
	e.String(title)
	e.String(body)
	e.Case(uint32(urgency))
	d, _, err := c.call(NameUINotify, &e)
	if err != nil {
		return err
	}
	return unitResult(d)
}
