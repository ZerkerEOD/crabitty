The status bar is a line along the top or the bottom of the window, off until you turn it on:
choose a place on the Status bar page of Settings, or write `[status_bar] show = "bottom"` (or
`"top"`) in the configuration file. It has three lists of items, on the left, in the middle and
on the right, and you choose what each holds:

- the session, the host and the tabs;
- the time and the date, in your own time zone;
- the processor, load, memory, a disk, the battery and how long the computer has been up;
- the folder and the program of your pane, and the output of a short command of your own.

In a session window the figures come from the computer where the session runs. A figure that
cannot be known shows a dash; Windows, for one, has no load average. When the bar is too narrow,
the least important items leave first. Click the session item for its menu, or a tab to show it.

The terminal client always has a status line made from the same lists, at the place
`client.status` sets. It follows a change to them while it is attached.
