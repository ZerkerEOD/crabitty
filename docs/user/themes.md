# Themes

A theme sets the colours of the terminal and of the tab strip around it. Thirty-four themes
come with the application: seven of our own and twenty-seven well-known ones from other
projects.

## Choosing a theme

- In the command palette, run "Choose Theme…". It opens the theme chooser, described below.
- In Settings, under Appearance, the Theme row shows the theme in use. "Choose…" opens the
  theme chooser.
- In the command palette, run "Change Theme…". Moving through the list shows each theme in
  the window before you pick it. This choice lasts until you close the application.
- In the configuration file, set `theme` to the name from the tables below:

```toml
theme = "tidepool"
```

To follow the light or dark mode of your system, name one theme for each:

```toml
theme = { dark = "catppuccin-mocha", light = "catppuccin-latte" }
```

Colours you set yourself under `[colors]` in the configuration file win over the theme.

## The theme chooser

The theme chooser is a window with every theme on the left and sample terminal output on the
right.

- The list has our own themes first, then the themes of other projects by family, then your
  own theme files. Each row shows the theme's main colours. A check mark is on the theme in
  use.
- Type to search. "All", "Dark" and "Light" narrow the list. The arrow keys move through it.
- Selecting a theme draws the sample in its colours: a prompt, a file listing, a change
  summary, an error and a warning, the sixteen colours, selected text, search matches, a
  line of text close to the background colour and the cursor. Nothing changes in your
  terminals yet.
- When some of the theme's colours are hard to read on its background, a line under the
  sample names them, such as "blue, bright blue". While the minimum contrast is on, the
  line also says that they are drawn lighter or darker.
- "Use this theme" saves the theme. Enter and a double click do the same. Open windows change
  at once.

To follow the dark and light mode of your system, turn on "Follow the system's dark and
light mode". The theme in use stays for its own mode, and the other mode gets the matching
theme of the same family, or one of ours when the family has none. Select a theme and press
"Use for dark mode" or "Use for light mode" to change either one. Turning the switch off
saves the selected theme as the only one.

Below that, "Window style" and "Background opacity" set how the window is drawn. They are
the same two settings as in Settings, under Window. "Minimum contrast" is the setting of the
same name in Settings, under Appearance, described under
[Text that is hard to read](#text-that-is-hard-to-read). The sample follows its slider while
you move it.

Every choice is saved to the configuration file: the theme as `theme`, the window's look as
`style` and `opacity` under `[window]`, the minimum contrast as `minimum_contrast` under
`[colors]`. Other lines and comments in the file stay as they are.

## Background opacity from the command palette

The command palette has "More Opaque" and "More Transparent". Each one changes the
background opacity by 5 % and saves it, so every window follows and the next start keeps
it. A short note in the window says the new value. The steps stop at 30 % and at 100 %. In
a glass window they stop at 95 %, because glass is never fully opaque.

Neither has a key of its own. To give them keys, bind `opacity_up` and `opacity_down` under
`[keybinds]` in the configuration file.

## Text that is hard to read

Some programs draw text in a colour close to the background, such as dark blue on black.
The terminal draws such text lighter or darker, by just enough to read it. Text that
already reads well keeps its colour exactly.

How far text must stand out is the minimum contrast: a ratio from 1, which is no difference
at all, to 21, which is black on white. The default is 4.5. Change it in Settings, under
Appearance, with "Minimum contrast", with the slider in the theme chooser, or in the
configuration file:

```toml
[colors]
minimum_contrast = 7
```

Set it to 1 to switch it off. Every colour is then drawn as the program asked.

A theme can have such colours of its own. The theme chooser names them under its sample.
When the text colour itself is hard to read on the background colour, with a contrast
under 3 to 1, a warning about your configuration says so and gives the contrast. Change
`foreground` or `background` under `[colors]`, or choose another theme.

Some things keep their colour at every setting:

- Line-drawing, block and powerline characters. Programs build frames, pictures and prompt
  segments from them, and a shape has to match the colour beside it.
- Text that a program hides.
- The cursor and the character under a block cursor.
- An underline that has a colour of its own.
- The tab strip, the command palette and the other parts of the window around the terminal.

Selected text and search matches are checked against the colour of the selection or the
match. Faint text is checked as it looks after it is faded.

When the background is see-through (the glass style, or a background opacity below 100 %),
part of what is behind the window shows through it. The terminal cannot see what is there,
so it assumes a mid grey and checks text against the background with that much of it let
through. Text is therefore drawn a little stronger in a see-through window than in an opaque
one. Over a very bright wallpaper, raise the minimum contrast or the background opacity.

## Our own themes

| Theme | Name | Look |
|---|---|---|
| Crab Crimson | `crab-crimson` | Dark. Crimson on black. The default. |
| Tidepool | `tidepool` | Dark. Blue-green, like rock pools at dusk. |
| Abyssal | `abyssal` | Dark. High contrast, white on black with strong colours. |
| Moon Snail | `moon-snail` | Dark. Quiet greys with muted colours. |
| Coral Reef | `coral-reef` | Light. Warm, dark brown text on shell pink. |
| Sand Dollar | `sand-dollar` | Light. Neutral sand with cool colours. |
| Classic | `classic` | Dark. Light grey on black with the xterm colours. |

## Themes from other projects

These keep the colours their projects publish. Where a project does not say which colour a
tab or a search match gets, we picked one from its palette. Some of the light themes have a
few colours that are faint on their background, as their projects made them. Text in those
colours is drawn darker while the minimum contrast is on, as described under
[Text that is hard to read](#text-that-is-hard-to-read).

| Family | Theme | Name | Look |
|---|---|---|---|
| Ayu | Ayu Dark | `ayu-dark` | Dark |
| Ayu | Ayu Mirage | `ayu-mirage` | Dark |
| Ayu | Ayu Light | `ayu-light` | Light |
| Catppuccin | Catppuccin Frappé | `catppuccin-frappe` | Dark |
| Catppuccin | Catppuccin Macchiato | `catppuccin-macchiato` | Dark |
| Catppuccin | Catppuccin Mocha | `catppuccin-mocha` | Dark |
| Catppuccin | Catppuccin Latte | `catppuccin-latte` | Light |
| Dracula | Dracula | `dracula` | Dark |
| Everforest | Everforest Dark | `everforest-dark` | Dark, medium contrast |
| Everforest | Everforest Light | `everforest-light` | Light, medium contrast |
| GitHub | GitHub Dark | `github-dark` | Dark |
| GitHub | GitHub Light | `github-light` | Light |
| Gruvbox | Gruvbox Dark | `gruvbox-dark` | Dark |
| Gruvbox | Gruvbox Light | `gruvbox-light` | Light |
| Kanagawa | Kanagawa Wave | `kanagawa-wave` | Dark |
| Night Owl | Night Owl | `night-owl` | Dark |
| Nord | Nord | `nord` | Dark |
| One | One Dark | `one-dark` | Dark |
| One | One Light | `one-light` | Light |
| Rosé Pine | Rosé Pine | `rose-pine` | Dark |
| Rosé Pine | Rosé Pine Moon | `rose-pine-moon` | Dark |
| Rosé Pine | Rosé Pine Dawn | `rose-pine-dawn` | Light |
| Solarized | Solarized Dark | `solarized-dark` | Dark |
| Solarized | Solarized Light | `solarized-light` | Light |
| Tokyo Night | Tokyo Night | `tokyo-night` | Dark |
| Tokyo Night | Tokyo Night Storm | `tokyo-night-storm` | Dark |
| Tokyo Night | Tokyo Night Day | `tokyo-night-day` | Light |

Who made each of these, where its colours were read and its licence are in
[THIRD-PARTY-THEMES.md](../../THIRD-PARTY-THEMES.md).

## Your own themes

Put a file named `<name>.toml` in the `themes` directory beside your configuration file, or
run "Import Theme…" from the command palette. The name is lower-case letters and digits in
words joined by `-`. A theme of yours with the name of a bundled theme replaces it.

```toml
name = "kelp"
title = "Kelp"
variant = "dark"            # "dark" or "light"
family = "Seaweed"          # optional: themes of one family are listed together
author = "Your name"        # optional
license = "MIT"             # optional

[colors]
foreground = "#c0c1c2"
background = "#101112"
palette = ["#16282d", "#e0626b", "#4fc08d", "#d9b45a"]   # colours 0 to 15, or fewer
```

Every key under `[colors]` is optional, and the names are those of `[colors]` in the
configuration file. Colours are written as `#rrggbb`.
