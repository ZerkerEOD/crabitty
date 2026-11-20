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
  summary, an error and a warning, the sixteen colours, selected text, search matches and
  the cursor. Nothing changes in your terminals yet.
- "Use this theme" saves the theme. Enter and a double click do the same. Open windows change
  at once.

To follow the dark and light mode of your system, turn on "Follow the system's dark and
light mode". The theme in use stays for its own mode, and the other mode gets the matching
theme of the same family, or one of ours when the family has none. Select a theme and press
"Use for dark mode" or "Use for light mode" to change either one. Turning the switch off
saves the selected theme as the only one.

Below that, "Window style" and "Background opacity" set how the window is drawn. They are
the same two settings as in Settings, under Window.

Every choice is saved to the configuration file: the theme as `theme`, the window's look as
`style` and `opacity` under `[window]`. Other lines and comments in the file stay as they
are.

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
few colours that are faint on their background, as their projects made them.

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
