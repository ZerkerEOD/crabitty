// A minimal service plugin: a native process the host starts in its OS
// sandbox. Everything privileged goes through the host (the brokered fs and
// process interfaces), checked against the capabilities in plugin.toml.
package main

import (
	"fmt"
	"os"

	"github.com/ZerkerEOD/hermitty/sdk/go/service"
)

func main() {
	err := service.Run(service.Handlers{
		Activate: func(c *service.Conn, info service.Activation) error {
			return c.Log(service.LevelInfo, "activated by "+info.Reason)
		},
		Actions: map[string]service.ActionFunc{
			"greet": func(c *service.Conn, a service.Action) error {
				who := a.Arg()
				if who == "" {
					who = "world"
				}
				return c.Notify("Hello", "Hello, "+who+"!", service.UrgencyNormal)
			},
			"size": func(c *service.Conn, a service.Action) error {
				st, err := c.FS.Stat("~/.bashrc")
				if err != nil {
					return err
				}
				return c.Notify("~/.bashrc", fmt.Sprintf("%d bytes", st.Size), service.UrgencyLow)
			},
		},
	})
	if err != nil {
		// Standard error goes to the plugin's log.
		fmt.Fprintln(os.Stderr, "hello-service:", err)
		os.Exit(1)
	}
}
