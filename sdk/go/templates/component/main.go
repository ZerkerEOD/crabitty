// A minimal component plugin: one action that shows a notification.
package main

import (
	"github.com/ZerkerEOD/hermitty/sdk/go/host/log"
	"github.com/ZerkerEOD/hermitty/sdk/go/host/ui"
	"github.com/ZerkerEOD/hermitty/sdk/go/plugin"
)

func init() {
	plugin.Register(plugin.Handlers{
		Activate: func(info plugin.Activation) error {
			log.Info("activated by " + info.Reason)
			return nil
		},
		Actions: map[string]plugin.ActionFunc{
			"greet": func(arg *string, _ plugin.ActionContext) error {
				who := "world"
				if arg != nil {
					who = *arg
				}
				return ui.Notify("Hello", "Hello, "+who+"!", ui.NormalUrgency)
			},
		},
	})
}

// main is never called for a plugin; Go requires it.
func main() {}
