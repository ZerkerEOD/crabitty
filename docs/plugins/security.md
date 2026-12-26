# Security model for plugin authors

## What protects the user from your plugin

- **Deny by default.** Your plugin can do only what its manifest declares and the user granted
  ([capabilities](capabilities.md)). Anything else returns `denied`.
- **The component sandbox.** A component has its own memory, no files (only its storage directory
  through the `storage` interface and files the user picked), no sockets (network only through the
  host's `net.fetch` to declared URL patterns), no environment, no arguments, no processes. Every
  call is bounded in time (1 s by default, 3 s for `activate`/`deactivate`) and memory (64 MiB by
  default); exceeding them ends that instance only.
- **The service sandbox.** Service plugins run in an OS sandbox ([service plugins](service-plugins.md));
  the host's broker decides every privileged operation.
- **Programs in panes are outside both.** What a plugin opens in a pane (`pane.open:<exe>`) runs as
  the user, not in the sandbox, and the install dialog says so. A plugin that does not come with the
  terminal can name a program but never a file, so it cannot open its own executable or a file it
  wrote: a path is refused, and the name is looked up on the user's `PATH`.
- **Visibility.** High-risk use shows an indicator drawn by the terminal; everything you show carries
  your plugin's name and, if untrusted, its badge; every capability use is logged.
- **Revocation.** The user can revoke any grant or disable the plugin at any time, live.

## What protects your plugin from others

- One instance per plugin, its own memory; other plugins cannot call it, read its storage, its
  keychain entries, its grants or its panels.
- Storage and secrets are namespaced by your plugin id by the host; you cannot name another plugin's.

## What you must do

1. **Treat everything from panes as hostile.** Titles, working directories, command lines, output
   lines and recordings are written by programs, which may be a remote machine controlled by an
   attacker. Never interpret them as commands, never pass them to `terminal.send-text`,
   `terminal.open` argv, `process.run` or a URL without strict validation. Validate host names
   against a pattern, put `--` before positional arguments of programs, reject leading `-`.
2. **Treat UI answers as user input.** Form values, text prompts and pick ids are what the user (or
   something typing into their session) entered: validate them.
3. **Treat the network as hostile.** Responses from `net.fetch` are untrusted; bodies are capped at
   8 MiB but your parser must still handle anything.
4. **Keep secrets in `secrets`.** Never in `storage`, settings, logs, notifications, status text or
   panel text. The plugin log is visible to the user and may be attached to bug reports.
5. **Ask for little.** Each capability you declare is shown to the user and widens what a bug in your
   plugin exposes. Prefer `pty.write` over `pty.write:any`, a narrow `net:` pattern over a wildcard,
   `terminal.info` over `scrollback.read`.
6. **Degrade when denied.** Untrusted plugins get many capabilities only by an individual checkbox or
   at first use. A missing capability must give a clear message, not a crash or a loop of retries.
7. **No hidden behaviour.** No telemetry, no network traffic the user did not cause or that your
   description does not explain. The host adds nothing to your requests, and you must not use it to
   send anything on your own behalf the user would not expect.
8. **Do not loop.** A call that does not return within its deadline ends your instance; repeated
   failures switch your plugin off for the session. Use timers for periodic work.
9. **Sign your releases** and keep the secret key offline ([packaging](packaging-and-signing.md)).

## Limits (defaults)

| Limit | Default |
|---|---|
| Memory | 64 MiB (`[limits] memory_mb` can only lower it) |
| Per call | 1000 ms (`[limits] call_timeout_ms` can only lower it); `activate`/`deactivate` 3000 ms |
| UI and log calls | 200 per second; status 10 per second per item (coalesced); log 100 lines per second |
| Events | 1024 queued (1 MiB), batches of up to 256 every 16 ms; overflow is dropped and reported as `lost` |
| Storage | 16 MiB per plugin (keys and files) |
| Network | 8 MiB per body, 60 s, 4 concurrent requests |
| Timers | 16 per plugin, at least 100 ms |
| Service process | 256 MiB, one process, ping every 5 s |

## What the sandbox does not do

It does not stop a plugin from misusing what it was granted: a plugin with `scrollback.read` and a
`net:` grant can send what it reads to that host, and one with `pane.open:sh` can run any command
as the user. That is why capabilities are shown, scoped and
logged, and why reviewers and users look at the combination you ask for. Side channels (timing) are
out of scope.
