Drag to select text, double-click for a word and triple-click for a line. Hold Alt (Option on
a Mac) while you drag to select a block of columns, and Shift+click to make a selection longer.
With `clipboard.copy_on_select` on, what you select is copied at once.

A right-click opens the menu. Programs such as editors and coding assistants use the mouse
themselves, and in their panes `mouse.right_click` decides who gets a right-click: with `ask`,
the default, the menu opens and the first time you are asked which you prefer; with `menu` the
menu always opens; with `program` the click goes to the program. Shift with the right-click does
the other one, and Shift while you drag selects text there. When the menu opened instead,
its first item, `action:send_right_click`, passes the click on.

With `splits.focus_follows_mouse` on, the default, the pane under the pointer takes the focus
when you move the pointer. After you move the focus with a key, the pane under the pointer does
not take it back until you move the pointer a little. A press in a pane without the focus gives
it the focus and acts at once: drag to select there without clicking first.

On a Mac, Control+click counts as a right-click. Hover over the session's name in the tab strip or on the status
bar to read all of it, and click it for a menu of what you can do with the session.
