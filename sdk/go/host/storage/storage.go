// Package storage is the plugin's own storage (WIT interface `storage`,
// spec 6.7): a key-value store and files in the plugin's data directory,
// 16 MiB in all. Capability: none. It is the only filesystem a component
// sees (besides files the user picked, package files).
package storage

import (
	ws "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_storage"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// Get returns a key's value; ok is false when the key does not exist.
// Keys are 1 to 256 bytes.
func Get(key string) (value []byte, ok bool, err error) {
	o, err := conv.Result(ws.Get(key))
	if err != nil || o.IsNone() {
		return nil, false, err
	}
	return o.Some(), true, nil
}

// GetString is Get for text values ("" when absent).
func GetString(key string) (string, bool, error) {
	v, ok, err := Get(key)
	return string(v), ok, err
}

// Set stores a value (at most 64 KiB), atomically per key. Fails with
// Quota when the plugin's store is full.
func Set(key string, value []byte) error {
	if value == nil {
		value = []byte{}
	}
	return conv.Unit(ws.Set(key, value))
}

// SetString is Set for text values.
func SetString(key, value string) error { return Set(key, []byte(value)) }

// Delete removes a key.
func Delete(key string) error { return conv.Unit(ws.Delete(key)) }

// Keys lists keys starting with prefix, sorted, at most 10000.
func Keys(prefix string) ([]string, error) { return conv.Result(ws.Keys(prefix)) }

// ReadFile reads a file of the plugin's directory. path is relative, `/`
// separated, without `.`, `..`, empty or hidden components; at most 8 MiB.
func ReadFile(path string) ([]byte, error) { return conv.Result(ws.ReadFile(path)) }

// WriteFile replaces a file atomically, creating parent directories.
func WriteFile(path string, contents []byte) error {
	if contents == nil {
		contents = []byte{}
	}
	return conv.Unit(ws.WriteFile(path, contents))
}

// AppendFile appends to a file.
func AppendFile(path string, contents []byte) error {
	if contents == nil {
		contents = []byte{}
	}
	return conv.Unit(ws.AppendFile(path, contents))
}

// Remove deletes a file or an empty directory.
func Remove(path string) error { return conv.Unit(ws.Remove(path)) }

// ListDir lists the names in a directory ("" = the root).
func ListDir(path string) ([]string, error) { return conv.Result(ws.ListDir(path)) }
