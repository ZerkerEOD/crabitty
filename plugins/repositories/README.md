# Repositories plugin

A bundled plugin whose face is a full-screen terminal program. One executable, `repositories`, has
two roles, told apart by its first argument (`src/main.rs`):

| Started as | Role | Runs |
|---|---|---|
| no argument, by the plugin host | the plugin part, `src/part.rs` | in the plugin's box, in the window's plugin host |
| `screen [--at FOLDER] [--page activity]` | the screen, `src/screen.rs` | in a pane, as the person, outside the box |

The user's page is `docs/user/repositories.md`.

## What each role may do

**The plugin part** holds four permissions: `terminal.info`, `ui.status`,
`pane.open:repositories` and `process.spawn:git`. It

- opens the screen with `own-program.open`: it gives arguments, the host puts the program there;
- shows the branch mark from `git.pane-state`: it names a pane, the host finds the repository,
  judges its config, runs git and answers with facts;
- reads no file, names no folder to git and starts no program itself. A change that would need any
  of these belongs in the host or in the screen.

**The screen** is an ordinary program with the person's rights. It never talks to the plugin host.
Its rules:

- git is started only through `crabitty-gitread`, which clears the environment, forces the options
  that keep a repository from running anything, and refuses one whose own config is not made of
  settings known to be harmless, unless the person said to read it;
- nothing in a repository is written, a fetch's own effects apart, and a fetch runs only with the
  setting on;
- everything read from a repository, a program or another plugin is bounded and cleaned before it is
  shown (`src/read/text.rs`);
- the agents plugin and the audit log are asked through the product's command line (`agents runs`,
  `agents list`, `history search`) and their answers read as JSON lines (`src/others.rs`). No crate
  of either is linked, and either may be off.

## Where things are

| Path | What |
|---|---|
| `plugin.toml` | the manifest; its settings repeat the table in `src/settings.rs`, and `tests/part_manifest.rs` compares the two |
| `src/part/app.rs` | the plugin part's behaviour: which pane is asked for and when, opening the screen, telling a refusal |
| `src/part/mark.rs` | from a repository's facts to the text, the tooltip and the colour of the mark |
| `src/part/host.rs`, `src/part/events.rs` | the calls it makes and the events it reads |
| `src/model.rs` | what the reading side gives the screen: immutable snapshots |
| `src/scan.rs`, `src/read/`, `src/store.rs` | the reading side: folders, one repository, the order of reads, the threads |
| `src/fetch.rs`, `src/github.rs`, `src/activity.rs` | fetching, `gh`, the activity page's numbers |
| `src/settings.rs` | the settings as the screen uses them, and the edit of the list of locations |
| `src/product.rs` | finding the product's own programs from this one |
| `src/screen/` | keys, drawing, opening things, and the guardian that runs a program "here" |
| `fuzz/` | fuzz targets for the answers of other programs and the kept files |

The product's `repos` command (`crates/cli/src/repos.rs`) finds this program among the bundled
plugins and becomes it, when the config leaves the plugin on.

## The branch mark's pace

One question in one call of the host, at least half a second between two, and one every five
seconds for the focused pane of the window in use. The host gives a call ten seconds and git five,
so a second question in the same call could cost the plugin its process. After a slow read the
tick leaves the repository alone for ten times as long as the read took.

## Tests

- `tests/part_manifest.rs`: the manifest against the program.
- `tests/part_host.rs`: the plugin part in the real plugin host, with repositories made while the
  test runs. Skips with a printed sentence where there is no git.
- `src/part/app_tests.rs`: the pace and the rules against a host made by hand.
- `tests/screen_*.rs`, `tests/read_fuzz_replay.rs` and the modules' own tests: the screen and the
  reading side.
