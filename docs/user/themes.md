# Themes

A theme sets the colours of the terminal and of the tab strip around it. Thirty-four themes
come with the application: seven of our own and twenty-seven well-known ones from other
projects.

## Choosing a theme

- In the command palette, run "Change Theme…". Moving through the list shows each theme in
  the window before you pick it.
- In Settings, under Appearance, set Theme.
- In the configuration file, set `theme` to the name from the tables below:

```toml
theme = "tidepool"
```

To follow the light or dark mode of your system, name one theme for each:

```toml
theme = { dark = "catppuccin-mocha", light = "catppuccin-latte" }
```

Colours you set yourself under `[colors]` in the configuration file win over the theme.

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
