# `git`

<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->

WIT interface `crabitty:plugin/git@1.0.0-draft.1`.

The state of the repository a pane's folder is in, for service-tier
plugins (API 1.8). The plugin names a pane, never a folder: the host
takes the folder the pane reported, finds the repository and answers
with facts, never with git's own output. Nothing in the repository is
changed, and no program a repository names is run: git is asked only
when the repository's own settings hold nothing that could name one.

| SDK | Where |
|---|---|
| Rust | service plugins only: `crabitty_plugin_rpc::own`, `PluginConn::pane_state` |
| Go | `service` package: `Conn.PaneState` |

## Types

### `error`

```wit
use types.{error};
```

### `pane-id`

```wit
use types.{pane-id};
```

### `repository-state`

```wit
/// Facts about a repository. The folder, the branch and what it
/// follows are text from the repository: untrusted, one line each,
/// without control characters.
record repository-state {
    /// The top folder of the work tree.
    root: string,
    /// The branch (at most 256 characters); `none` when none is
    /// checked out or it could not be read.
    branch: option<string>,
    /// The commit, its first 12 characters, when no branch is checked
    /// out.
    commit: option<string>,
    /// The branch it follows, such as `origin/main`, when one is set.
    follows: option<string>,
    /// Commits not pushed; `none` when it follows nothing, or what it
    /// follows is not there.
    ahead: option<u32>,
    /// Commits behind, as of the last fetch; `none` as for `ahead`.
    behind: option<u32>,
    /// Files with changes staged for the next commit.
    staged: u32,
    /// Files changed and not staged (a file may count in both).
    changed: u32,
    /// Files git does not know.
    untracked: u32,
    /// Files with conflicts.
    conflicts: u32,
    /// Stash entries.
    stashes: u32,
    /// Whether git was asked. When false, only `root`, `branch` and
    /// `commit` mean anything; the counts are 0 and `why-not` says
    /// why.
    state-read: bool,
    /// `settings` (the repository has settings of its own that may run
    /// programs, so git was not run), `no-git` (no git was found),
    /// `failed` or `timed-out` (after 5 seconds). Treat any other
    /// text as `failed`.
    why-not: option<string>,
}
```

## Functions

### `pane-state`

```wit
pane-state: func(pane: pane-id) -> result<option<repository-state>, error>;
```

The state of the repository the folder of `pane` is in: `ok(none)`
when the folder is in no repository. Only for a folder of this
computer that a pane running here, or in this account's own session
daemon, reported.

Errors: `gone` (no such pane); `unsupported` (no folder is known,
it is on another computer or of another account, or the call is
made in the session daemon); `limited` (more than 4 calls a second,
or while another call of this plugin still runs; ask again later).
Capabilities: `process.spawn:git` and `terminal.info`. `git` stays
refused in `process.run`.

