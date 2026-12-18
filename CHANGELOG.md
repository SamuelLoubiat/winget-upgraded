# Changelog

## 0.1.3 - 2026-12-18

### Fixes
- Allow only one instance per Windows session: launching the app twice quickly no longer starts two copies or shows two UAC prompts
- Run the automatic 6-hour search after upgrades finish instead of skipping it when it fires during an upgrade
- Track each listed package separately, so a package listed twice no longer shares one checkbox and status
- Hide packages whose installed version is unknown, as winget does by default: they were offered again after every upgrade

### Refactor
- Share UTF-16 and console helpers in one module and split the user interface code into smaller files

### Tests
- Cover winget output in English, names truncated with "…" and names with wide (Chinese/Japanese) characters

## 0.1.2 - 2026-12-18

### Fixes
- Load the DLLs the app depends on from System32 only, so a DLL planted next to the executable (e.g. in Downloads) can no longer be loaded with admin rights
- Link the C runtime statically: the app now starts on Windows without the Visual C++ Redistributable
- "Select all" no longer ticks pinned/explicit winget packages or optional Windows Updates; they can still be selected one by one
- Read stderr concurrently with stdout, fixing a possible hang when winget or the Windows Update script writes a lot of errors
- Keep the window responsive if a background task fails unexpectedly, instead of staying stuck on "searching" or "stop"

### Documentation
- Add a README and the MIT license

## 0.1.1 - 2026-12-18

### Fixes
- Run winget from the installed App Installer package (Program Files\WindowsApps) instead of searching the app folder, PATH or the per-user alias, so a planted winget.exe can no longer run with admin rights
- Signal Windows Update cancellation through a named event instead of a predictable file in %TEMP%, closing a symlink-based elevated file write
- Locate PowerShell and shutdown.exe through Windows instead of the user-overridable SystemRoot variable

## 0.1.0 - 2026-12-17

### Features
- List available winget upgrades and install them from a native Win32 window
- Windows Update support (security, optional and driver updates) via PowerShell
- System tray icon; single instance (launching again shows the existing window)
- One-time UAC elevation at startup so installers don't prompt individually
- Light/dark theme following the system, per-monitor DPI awareness
