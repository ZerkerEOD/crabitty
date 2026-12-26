# Repositories

The Repositories plugin shows all your repositories on one screen: the folders you add with every
repository and worktree under them, their branch, their changes, what is not pushed, when each was
last used and which agents ran there. One key opens a shell, your editor or an agent in any of
them. It comes with Crabitty and is on until you switch it off on [the Plugins
page](plugins.md).

The screen is a program that runs in a pane, so it uses your theme's colours and works in a
window, in the terminal client and over ssh. It reads your repositories and changes nothing in
them: there is no key to commit, pull, switch branches or fetch.

## Opening it

- "Repositories" in the command palette, or Ctrl+Alt+G. The key can be changed like any other
  ([Keys](keys.md)); it is left out when you use it for something else already.
- "Repositories: Open" in the right-click menu of a pane and in the new-tab menu.
- A click on the branch in the tab bar, which goes to that repository.
- "Repositories: Activity" in the command palette, for the activity page.
- In any terminal, also in the terminal client and in a shell on another computer where Crabitty
  is installed:

```sh
crabitty repos                    # the screen, here
crabitty repos ~/work/site        # at the repository or group that holds this folder
crabitty repos --page activity    # the activity page
```

From the window it opens where the setting "Open things in" says: a new tab, a split beside the
pane, or a new window. The screen's own pane can only be meant from the screen itself, so with
that choice it opens in a new tab. It starts at the folder of the focused pane when that folder is
on this computer. When it cannot open, the place of the branch in the tab bar says so for eight
seconds; hold the pointer over it for the reason.

With the plugin switched off, `crabitty repos` says "The Repositories plugin is switched off." and
ends with status 1.

The screen needs at least 60 columns and 16 rows.

## Locations

A **location** is a folder that holds repositories. The first time, the screen asks for one: the
folder above the current one, the current folder, or a path you type. `+` asks the same question
again, `-` removes the one under the cursor from the list after you confirm it with `y`. Nothing in
the folder itself changes. The list is the setting "Locations"; it belongs to this computer and is
not synced to your other devices.

Below a location, folders are read level by level, four deep unless "Folder levels read" says
otherwise. A folder between a location and its repositories is a **group**: it sums up what is
below it, and you can open a shell or an agent in it as in a repository. That suits work where
you start your agents in one folder that holds several repositories.

- Folders in "Folders left out" (`node_modules`, `target` and the like) and folders whose name
  begins with a dot are not entered. Links to folders are not followed.
- Worktrees are listed under their repository, also those that lie outside every location.
- Submodules are not listed.
- One read stops after 5,000 repositories or 200,000 folder entries, and says so.

When the config file cannot be edited, because it is a link, because it does not load, or because
`local.toml` beside it sets the same list, the screen says why and, where that helps, shows the
lines to write yourself.

## What a row shows

| Column | What it says |
|---|---|
| Branch | the branch, or `at` and the commit when none is checked out |
| Changes | `!3` conflicts, `~5` changed, `+2` staged, `?1` files git does not know; `·` for none. A merge, rebase, cherry-pick, revert or bisect that is not finished is named. A group shows how many repositories and worktrees below it have changes, of how many repositories. `asks first`, `no git` and `! not read` say why nothing is known; the details say more |
| Push | `↑2` commits not pushed, `↓3` commits behind, with the time since the last fetch where there is room; `local` when there is a remote and the branch follows nothing there; empty when the repository is only on this computer. A group shows how many below it are not pushed |
| Last used | the newest of the last commit, the last agent run, the last command and the last time files were staged or checked out |
| Agents | `●1` working, `◐1` waiting for you, else the agent of the newest run and how long ago it was; only with the Agents plugin on |

Columns give way from the right in a narrow pane. `○` marks what is known from an earlier run and
is being read again: rows appear at once, then become current, the ones in view first. While the
screen is open, repositories in view are read again every minute, and within seconds when a
branch or the staged files change; the others every ten minutes. `R` reads everything now.

The details of the row under the cursor stand at the right when the pane is at least 110 columns
wide, else below the list when it is at least 30 rows high, else on a page of their own that `d`
opens. They hold the branch and what it follows, the changed files, the last five commits, the
worktrees, the agent runs, the last five commands and GitHub, each where there is something.

## Keys

`?` on the screen lists them all.

| Key | Does |
|---|---|
| Up, Down, `k`, `j`, Page Up, Page Down, Home, End | move |
| Right, `l` | open a group, or show a repository's worktrees; when it is open, go to the first row in it |
| Left, `h` | close it, or go to the row that holds this one |
| Space | open or close |
| Enter | a shell in the folder |
| `e` | your editor |
| `a` | start an agent; a list when there is more than one |
| `r` | the last agent run again, where it can be resumed |
| `o` | one of the programs in the setting "Open with" |
| `w` or Shift+Enter, `E`, `A`, Ctrl+R, `O` | the same as Enter, `e`, `a`, `r` and `o`, asking where first |
| `y` | copy the path |
| `/` | find by name or path; Enter keeps what you typed and goes back to the list, Escape clears it |
| `c`, `u`, `g` | show only what has changes, is not pushed, has agents; again to show all |
| `s` | sort by last used, changes or name |
| `v` | tree or flat list |
| `d` | details on or off |
| `p` | pin the row to the top, or let it go |
| `x`, `X` | hide the row, or bring it back; show hidden rows |
| Tab, `1`, `2` | the other page; repositories; activity |
| `t`, `T` | read a repository that asks first: once, or until its settings change |
| `+`, `-` | add a location; remove the one under the cursor |
| `R` | read everything again, commands and GitHub too |
| Escape | one step back: from the details page, from the activity page, from what was typed after `/`; on the list, leave |
| `q`, Ctrl+C | leave; in a list or a question `q` only closes it |

Some terminals send the same for Shift+Enter as for Enter; `w` works in all of them. In a list, the
digits choose an entry at once.

With the mouse, a click chooses a row and another click on the chosen row opens a shell there. A
click on `▸` or `▾` opens or closes a group, a click on Name, Changes or Last used sorts by it, a
click on "Repositories" or "Activity" at the top changes the page, and the wheel scrolls the list,
the details or the page under the pointer. On the activity page a click chooses a day or a
repository.

Pins, hidden rows, the order, tree or list, the open groups, whether the details are shown and the
row under the cursor are remembered. What you typed after `/` and the filters are not.

## Opening a shell, your editor or an agent

"Where" is a new tab, a split beside or below this pane, a new window, or here. **Here** runs the
program in the screen's own pane, and the screen comes back to the same row when it ends.

- **Tabs and splits work only when the pane is in a session.** In a window that is not a session,
  and in another terminal, they are greyed with the reason, and the screen asks where instead.
- **The editor** is the setting "Editor", else what `VISUAL` or `EDITOR` names, else the first one
  found of nvim, vim and vi (on Windows nvim, vim and Notepad). An editor that only your shell's
  start-up files make known, as an alias or through a `PATH` set there, may not be found, because
  the screen looks in the `PATH` it was started with (on macOS also in Homebrew's folders). It then
  says which program it looked for: write its full path into the setting.
- **"Open with"** takes one command line for each program, for example `lazygit`. It is started
  without a shell; put a path with spaces in double quotes.

## A repository that asks first

A repository can carry settings of its own, in its `.git/config`, that make git run a program: a
filter, a helper, a hook written there as a command. Git runs some of them even for a look at
what has changed. For a repository you made that is what you want; for one that somebody sent you
as a folder it is not.

So before git is started in a repository, the screen reads that file itself. When it holds
anything beyond the ordinary settings known to start nothing, git is not started. The row reads
"asks first", the branch is shown all the same, and the details say "This repository has settings
of its own that may run programs" and name up to three of the settings.

A folder of hooks (`core.hooksPath`, which husky sets, for example) and a file watcher
(`core.fsmonitor`) are no reason to ask: the screen switches both off each time it starts git, so
neither runs, whatever the repository says.

- `t` reads it once. After that only `R` reads it again.
- `T` trusts it until its settings change. Then it asks again.

Nothing is ever fetched in the background for a repository whose settings could run a program,
trusted or not. Your own settings, in your home folder, are yours and are not asked about.

## Agents and commands

What ran where is not tracked by this plugin. It asks two others that keep such records:

- **Agents** ([The agents plugin](agents.md)): which agents run now, the runs of the last 90 days,
  starting and resuming. Copilot CLI, opencode and Antigravity show that they run and that they
  ended, never that they wait for you.
- **Audit Log** ([The audit log's history](audit-log.md)): the last commands in a folder, of the
  last 90 days, and when the folder was last used.

Neither is needed. When one is off, its column and sections are left out, the second line says
`agents: off` or `history: off`, and nothing is recorded here in its place. `a`, `r` and `g` then
say that the Agents plugin is switched off. An agent run counts for the repository, worktree or
group whose folder holds the folder it ran in.

## The activity page

For the location or group under the cursor, else for everything:

- commits a day in the last 30 days, yours or, after `A`, everybody's; Left and Right choose a day;
- agent runs a week in the last 12 weeks, one line for each agent, with the Agents plugin on;
- the ten repositories used most in the last 30 days;
- repositories left with changes and not used for more than 14 days, the oldest first.

Up and Down choose one of the named repositories, and Enter goes to it on the first page. Yours are
the commits by the e-mail address (`user.email`) in the settings of that repository, else in your
own git settings. Files that those settings include are not looked at. When no address is found,
the page says so in place of the bars.

## Fetching

"Behind" is as of the last fetch, and by default only you fetch. With "Fetch in the background" on,
the screen fetches **while it is open**, one repository at a time, each at most once in 15 minutes
unless "Minutes between fetches" says otherwise, the ones in view first. It fetches from the
remote that the current branch follows, over https or ssh. A fetch changes what git knows about
the remote and nothing else: not your files, not your branches.

It never asks for a password or a key. A repository that needs one says "Fetching needs your key
or password": fetch it yourself once, then press `R`.

## GitHub

For a repository whose `origin` is on github.com, the details show the first eight open pull
requests and how many more there are, and the last CI run of the branch. They come from GitHub's
own program `gh`, with your sign-in there. `gh` is asked only when the details of a repository are
shown, and an answer is kept for five minutes. Without `gh` the section says so. When you are not
signed in, `gh` still answers for public repositories; for the others the section says that you
are not signed in, or shows what `gh` said. "Pull requests and CI from GitHub" switches it off.

## The branch in the tab bar

The tab bar shows the branch of the repository that the focused pane is in, cut in the middle when
it is long, or the first seven characters of the commit when no branch is checked out. It is amber
when files have changed and red when files conflict. Hold the pointer over it for the counts, what
is not pushed and what is behind; with "Status pills" set to "Icons and words" the item itself
adds `~5` changes, `↑2` not pushed and `↓3` behind. In a narrow window the name is shortened
further, and holding the pointer over it still shows it. A click opens the screen at that
repository.

- It follows the focused pane and is read again every five seconds, only in the window you use. A
  repository that takes git long to read is asked for less often.
- A pane has to report its folder, which shell integration does. A pane in no repository, or in a
  folder of another computer, has no mark. On Windows, PowerShell reports its folder; the Command
  Prompt (`cmd.exe`) has no shell integration, so a pane that runs it has no mark.
- For a repository that asks first, only the branch is shown; the reason is in the text under the
  pointer. Trusting it on the screen does not change that: the mark never has git run there.
- "Show the branch in the tab bar" switches it off. Nothing is then read for it.

## Settings

They are in the plugin's card on the Plugins page, and in the config file under
`[plugin."io.zerkersec.repositories"]`. A change applies at once, also to an open screen.

| Setting | Key | Default |
|---|---|---|
| Locations | `folders` | none; at most 64 |
| Folder levels read | `depth` | 4 (1 to 8) |
| Folders left out | `skip` | `node_modules`, `target`, `vendor`, `dist`, `build`, `.cache`, `.venv` |
| Editor | `editor` | empty |
| Open with | `open_with` | none |
| Open things in | `open_in` | `tab` (`tab`, `split`, `window`, `here`) |
| Fetch in the background | `fetch` | off |
| Minutes between fetches | `fetch_minutes` | 15 (5 to 1440) |
| Pull requests and CI from GitHub | `github` | on |
| Show the branch in the tab bar | `branch_mark` | on |

## What it does not show or do

- Changes inside a submodule are not shown.
- The details name the first twelve changed files, twelve worktrees and eight agent runs, and say how
  many more there are.
- Pull requests are read from github.com only.
- Nothing is read or fetched while the screen is closed, apart from the branch in the tab bar.

## What it reads and keeps

The part that runs with the window is boxed in like every plugin: it learns which pane has the
focus and the folder it reported, and asks Crabitty for that repository's state. It reads no file
and starts no program but its own screen. The screen runs as you, like any program you start in a
pane. It runs `git`, `gh` as described above, and Crabitty's own commands.

It keeps the last answers, the list of repositories you trust, and pins and view, in the folder
`repositories` of Crabitty's state folder (`~/.local/state/crabitty`, on Windows
`%LOCALAPPDATA%\crabitty\state`). Nothing of the agent runs or the commands is kept there. Without
git the screen still lists the repositories with their branch and says that git was not found.
