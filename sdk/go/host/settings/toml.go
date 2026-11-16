package settings

import (
	"strconv"
	"strings"
	"unicode/utf8"
)

// The host sends each value as the TOML text of one value of the declared
// type (bool, integer, string, choice = string, string_list). These parse
// exactly those forms; anything else reports false.

func trimSpace(s string) string { return strings.Trim(s, " \t\r\n") }

// ParseInt parses a TOML integer (decimal with optional sign and `_`
// separators, or 0x/0o/0b).
func ParseInt(raw string) (int64, bool) {
	s := trimSpace(raw)
	if s == "" {
		return 0, false
	}
	neg := false
	switch s[0] {
	case '+':
		s = s[1:]
	case '-':
		neg = true
		s = s[1:]
	}
	base := 10
	if len(s) > 2 && s[0] == '0' {
		switch s[1] {
		case 'x':
			base = 16
		case 'o':
			base = 8
		case 'b':
			base = 2
		}
		if base != 10 {
			if neg {
				return 0, false
			}
			s = s[2:]
		}
	}
	if s == "" || strings.HasPrefix(s, "_") || strings.HasSuffix(s, "_") || strings.Contains(s, "__") {
		return 0, false
	}
	s = strings.ReplaceAll(s, "_", "")
	u, err := strconv.ParseUint(s, base, 64)
	if err != nil {
		return 0, false
	}
	if neg {
		if u > 1<<63 {
			return 0, false
		}
		return -int64(u), true
	}
	if u > 1<<63-1 {
		return 0, false
	}
	return int64(u), true
}

// ParseString parses a TOML basic ("...") or literal ('...') string.
func ParseString(raw string) (string, bool) {
	s, rest, ok := parseString(trimSpace(raw))
	return s, ok && trimSpace(rest) == ""
}

func parseString(s string) (string, string, bool) {
	if s == "" {
		return "", "", false
	}
	switch s[0] {
	case '\'':
		end := strings.IndexByte(s[1:], '\'')
		if end < 0 {
			return "", "", false
		}
		return s[1 : 1+end], s[2+end:], true
	case '"':
	default:
		return "", "", false
	}
	var b strings.Builder
	i := 1
	for i < len(s) {
		c := s[i]
		switch {
		case c == '"':
			return b.String(), s[i+1:], true
		case c == '\\':
			if i+1 >= len(s) {
				return "", "", false
			}
			e := s[i+1]
			i += 2
			switch e {
			case 'b':
				b.WriteByte('\b')
			case 't':
				b.WriteByte('\t')
			case 'n':
				b.WriteByte('\n')
			case 'f':
				b.WriteByte('\f')
			case 'r':
				b.WriteByte('\r')
			case 'e':
				b.WriteByte(0x1b)
			case '"':
				b.WriteByte('"')
			case '\\':
				b.WriteByte('\\')
			case 'u', 'U':
				n := 4
				if e == 'U' {
					n = 8
				}
				if i+n > len(s) {
					return "", "", false
				}
				v, err := strconv.ParseUint(s[i:i+n], 16, 32)
				if err != nil || !utf8.ValidRune(rune(v)) {
					return "", "", false
				}
				b.WriteRune(rune(v))
				i += n
			default:
				return "", "", false
			}
		default:
			b.WriteByte(c)
			i++
		}
	}
	return "", "", false
}

// ParseStringList parses a TOML array of strings.
func ParseStringList(raw string) ([]string, bool) {
	s := trimSpace(raw)
	if !strings.HasPrefix(s, "[") {
		return nil, false
	}
	s = trimSpace(s[1:])
	out := []string{}
	for {
		if strings.HasPrefix(s, "]") {
			return out, trimSpace(s[1:]) == ""
		}
		v, rest, ok := parseString(s)
		if !ok {
			return nil, false
		}
		out = append(out, v)
		s = trimSpace(rest)
		if strings.HasPrefix(s, ",") {
			s = trimSpace(s[1:])
		} else if !strings.HasPrefix(s, "]") {
			return nil, false
		}
	}
}
