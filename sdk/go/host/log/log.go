// Package log writes to the plugin's own log (WIT interface `log`), shown
// on the plugin's details page. Capability: none. At most 100 lines per
// second; lines over 4 KiB are cut. Anything a plugin prints to standard
// output or standard error also ends up there.
package log

import (
	"fmt"

	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	wlog "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_log"
)

// Write writes one line at a level.
func Write(level types.LogLevel, message string) {
	wlog.Write(uint8(level), message)
}

// Trace writes at trace level.
func Trace(message string) { Write(types.Trace, message) }

// Debug writes at debug level.
func Debug(message string) { Write(types.Debug, message) }

// Info writes at info level.
func Info(message string) { Write(types.Info, message) }

// Warn writes at warn level.
func Warn(message string) { Write(types.Warn, message) }

// Error writes at error level.
func Error(message string) { Write(types.ErrorLevel, message) }

// Infof formats and writes at info level.
func Infof(format string, args ...any) { Info(fmt.Sprintf(format, args...)) }

// Warnf formats and writes at warn level.
func Warnf(format string, args ...any) { Warn(fmt.Sprintf(format, args...)) }

// Errorf formats and writes at error level.
func Errorf(format string, args ...any) { Error(fmt.Sprintf(format, args...)) }
