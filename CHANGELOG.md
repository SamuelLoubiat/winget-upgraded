# Changelog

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
