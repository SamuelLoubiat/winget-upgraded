# Winget Upgraded

A lightweight Windows tray app to review and install pending **winget** upgrades and
**Windows Updates** from a single window.

It is a native Win32 application written in Rust: no runtime to install, no web view, a single
~700 KB executable that uses very little memory while it waits in the notification area.

> The user interface is currently in French.

## Features

- **One list for everything**: winget package upgrades and Windows Updates (security,
  cumulative, driver and optional updates) side by side, with their current and available
  versions.
- **Runs in the background**: lives in the notification area, checks for updates every 6 hours
  and shows a notification when new ones are available.
- **Pick what to install**: filter by name, ID or KB number, tick the updates you want, and watch
  the progress and winget's output in the log. Updates are installed one after another and can be
  stopped between two updates.
- **A single UAC prompt**: the app asks for administrator rights once at startup, so installers
  launched by winget do not each show their own prompt. Packages installed for the current user
  only are automatically retried without administrator rights.
- **No endless upgrades**: like winget itself, packages whose installed version winget cannot
  determine are not listed, since winget would offer them again after every upgrade.
- **Respects your choices**: "Tout sélectionner" (select all) skips packages that need explicit
  targeting (pinned packages, or packages their publisher excludes from bulk upgrades) and
  optional Windows Updates; you can still tick them one by one.
- **Restart prompt** when installed Windows Updates require a reboot.
- **Follows your Windows theme**: light and dark mode, accent colour, per-monitor DPI.

## Requirements

- Windows 10 version 1809 or later, or Windows 11 (64-bit).
- [App Installer](https://apps.microsoft.com/detail/9NBLGGH4NNS1) from Microsoft, which provides
  winget. It is preinstalled on recent Windows versions.

## Installation

1. Download `winget-upgraded.exe` from the
   [latest release](https://github.com/SamuelLoubiat/winget-upgraded/releases/latest).
2. Run it and accept the administrator prompt.

The executable is not code-signed yet, so Windows SmartScreen may warn about an unknown
publisher the first time you run it ("More info" → "Run anyway").

The app does not start with Windows on its own yet.

## Usage

- Click the tray icon to open the window; closing the window hides it back to the tray.
- Right-click the tray icon to search for updates now or to quit.
- Launching the app again while it is running brings up the existing window.

Command-line options:

| Option | Effect |
|---|---|
| `--show` | Show the window at startup instead of starting hidden in the tray. |
| `--no-elevate` | Do not ask for administrator rights. Installers may then show their own UAC prompts, and Windows Updates cannot be installed. |

## What it does on your behalf

Please be aware that, to run unattended, the app:

- **accepts agreements automatically**: winget is run with `--accept-source-agreements` (also
  during the background check every 6 hours) and, for the updates you choose to install,
  `--accept-package-agreements`; the licence terms (EULA) of selected Windows Updates are
  accepted as well;
- installs packages silently (`--silent`);
- keeps running **with administrator rights** for as long as it is open, if you accepted the
  prompt.

## Security

Because the app runs elevated, it only starts programs from locations a standard user cannot
modify: winget from the installed App Installer package (`Program Files\WindowsApps`), PowerShell
and `shutdown.exe` from `System32`. The DLLs it depends on are loaded from `System32` only, never
from the folder the executable sits in (such as Downloads).

If you find a security issue, please report it privately through
[GitHub security advisories](https://github.com/SamuelLoubiat/winget-upgraded/security/advisories/new)
rather than in a public issue.

## Building from source

Requires a recent stable [Rust](https://rustup.rs/) toolchain with the MSVC target (Rust 1.88 or
later; the project uses the 2024 edition).

```sh
cargo build --release      # target\release\winget-upgraded.exe
cargo test                 # unit tests
cargo test -- --ignored    # read-only tests against the real winget and Windows Update
```

The C runtime is linked statically (see `.cargo/config.toml`), so the executable does not need the
Visual C++ Redistributable.

## License

[MIT](LICENSE) © 2026 Samuel Loubiat
