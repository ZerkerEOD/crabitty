# Code signing policy

This page says how the Windows programs and installers of Crabitty are
signed, who may approve a signing, and what is and is not signed.

## Where things stand

Windows builds are **not signed yet**. The project has applied to the
[SignPath Foundation](https://signpath.org) for free code signing of open
source projects. Until a signing certificate is in place, every Windows
package says "unsigned" in its build report, and Windows may warn that the
publisher is unknown when you start the installer. This page will say so
when that changes.

## Attribution

Once SignPath signs Crabitty's releases, they carry this attribution:

Free code signing provided by [SignPath.io](https://about.signpath.io),
certificate by [SignPath Foundation](https://signpath.org).

## How a signed build is made

- Every signed file is built from the source in the public repository
  <https://github.com/ZerkerEOD/crabitty>, by the workflow
  [`.github/workflows/windows-package.yml`](.github/workflows/windows-package.yml)
  on GitHub-hosted runners. The build scripts it runs are in the same
  repository (`scripts/windows/`), and so is the list of files SignPath
  signs (`packaging/windows/signpath-artifact-configuration.xml`).
- Nothing built on a personal computer is ever signed.
- A build is signed only when an approver starts the workflow by hand and
  asks for signing. Builds started by a push, and anything from a pull
  request, are never signed.
- Every signing request is approved by hand, in SignPath, by an approver
  listed below, before anything is signed.

## Team roles

| Role | Members |
|---|---|
| Committers and reviewers | [Aaron Sullivan (ZerkerEOD)](https://github.com/ZerkerEOD) |
| Approvers | [Aaron Sullivan (ZerkerEOD)](https://github.com/ZerkerEOD) |

Committers may change the source without further review. A change from
anyone else, such as a pull request, is reviewed by a committer before it
is merged. Every member uses multi-factor authentication for GitHub and for
SignPath.

## What is signed

- The programs of the Windows package: `crabitty.exe`, `crabitty.com`,
  `crab.exe`, and in the folder named by the build, `crabitty-session.exe`,
  `crabitty-pane-host.exe`, `crabitty-plugin.exe` and the programs of the
  bundled plugins.
- The install and uninstall scripts of the zip (`install.ps1`,
  `uninstall.ps1`).
- The installer (`.msi`).

Every signed program carries the product name "Crabitty" and the product
version of its release in its version information.

## What is not signed

- Files made by others. If Microsoft's console files (`conpty.dll`,
  `OpenConsole.exe`) are ever included, they keep Microsoft's own
  signature.
- Plugins you install yourself from elsewhere; they are checked by
  Crabitty's own plugin signatures, not by this policy.
- Packages built for testing inside the workflow, and builds of any
  other repository or fork.
- The macOS and Linux builds; this policy is about Windows.

## Privacy

This program will not transfer any information to other networked systems
unless specifically requested by the user or the person installing or
operating it. Features that connect to other machines (remote sessions,
the relay, settings sync, notification channels, push to a phone, a plugin
registry) do nothing until you turn them on or use them, and each one's
page in the [user guide](docs/user/) says where it connects.

## Installing and removing

The installer installs for your account only and asks for no administrator
rights; remove it in Settings, Apps. The zip comes with `install.ps1` and
`uninstall.ps1`, which do the same without the installer. Both add the
install folder to your account's PATH and a Start menu entry, and both
take them away again. Your settings and data are left in place.
