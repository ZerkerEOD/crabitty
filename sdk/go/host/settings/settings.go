// Package settings reads this plugin's settings (WIT interface
// `settings`): the manifest's [[settings]] with the user's values from
// `[plugin."<id>"]` in the config file. Capability: none. Values arrive as
// TOML text of the declared type; Values parses them.
package settings

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	ws "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_settings"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// GetAll returns every declared setting with its effective value (the
// user's, or the default), as TOML text.
func GetAll() (Values, error) {
	kv, err := conv.Result(ws.GetAll())
	if err != nil {
		return nil, err
	}
	return Values(conv.FromKVs(kv)), nil
}

// Values are settings as the host sends them: key and TOML text.
type Values []types.KeyValue

// Raw returns a setting's TOML text.
func (v Values) Raw(key string) (string, bool) {
	for _, kv := range v {
		if kv.Key == key {
			return kv.Value, true
		}
	}
	return "", false
}

// String returns a string setting, or def when it is missing or not a
// string.
func (v Values) String(key, def string) string {
	raw, ok := v.Raw(key)
	if !ok {
		return def
	}
	s, ok := ParseString(raw)
	if !ok {
		return def
	}
	return s
}

// Bool returns a bool setting, or def.
func (v Values) Bool(key string, def bool) bool {
	raw, ok := v.Raw(key)
	if !ok {
		return def
	}
	switch trimSpace(raw) {
	case "true":
		return true
	case "false":
		return false
	}
	return def
}

// Int returns an integer setting, or def.
func (v Values) Int(key string, def int64) int64 {
	raw, ok := v.Raw(key)
	if !ok {
		return def
	}
	n, ok := ParseInt(raw)
	if !ok {
		return def
	}
	return n
}

// StringList returns a string_list setting, or def.
func (v Values) StringList(key string, def []string) []string {
	raw, ok := v.Raw(key)
	if !ok {
		return def
	}
	l, ok := ParseStringList(raw)
	if !ok {
		return def
	}
	return l
}
