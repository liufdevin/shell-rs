# Changelog

[简体中文](CHANGELOG.zh.md)

One section per version, titled `## [version]`, optionally followed by a date. Each section is written in English here and in Chinese in [CHANGELOG.zh.md](CHANGELOG.zh.md), in the same change. The release workflow (`.github/workflows/release.yml`) takes the section with the tag’s version, as it is, for the GitHub release. The website’s changelog shows this file in English and Japanese and CHANGELOG.zh.md in Chinese (ShellRS’s update dialog opens it with What’s new). Written in Markdown, for users.

## [0.1.22]

- Add an independent Windows RK firmware flashing tab, enabled in Application settings. Flash complete IMG packages with upgrade_tool 2.46, show actual stage progress, elapsed time and logs, wait for the next board after completion, and remember the tool folder and firmware path.
- Add selected-partition flashing to the RK tab: list partitions from the same IMG package, verify each device partition and its capacity before writing, never rewrite the partition table, and remember selections by name.

- Drop files and folders on SSH terminals to upload with SFTP and open Files in the right sidebar. Use the directory reported at drop time, or confirm the destination when no trusted directory is known. Serial and Telnet drops continue to use `rz`.

- Rename Allwinner flashing to “AW firmware flashing” throughout the title bar, tab, settings and confirmation text, distinguishing it from future flashing backends.

- Add a read-only Allwinner FEL driver check in Application settings, showing only whether an Allwinner USBDrv package was detected, with a separate failure message and no INF filenames or extra result details. ADB drivers and bundled INF files are not mistaken for installed flashing drivers.

- Share SSH/ADB routing across serial sidebar tools and explicitly selected file devices, cap automatic discovery at two attempts, and add channel status, rediscovery and SSH/ADB/device selection to Utilities without replaying failed control commands.
- Make flashing logs selectable and copyable character by character. Mark background starts and completions with the same tab indicator as terminals, clearing it on entry. Preserve ANSI controls while removing backspace/repaint residue, and decode each complete line as UTF-8 or GBK to remove garbled result suffixes.
- Keep the selected firmware path through temporary deletion or network outages, reload it automatically once available and stable without copying the IMG, remap partitions by name, and respect explicit stop and tab closure.
- Support up to eight concurrent Allwinner devices with independent progress, timers and results. Reusing a slot resets only that device; process exit interrupts unfinished devices only. Disable the batch-count exit in the verified temporary tool copy to keep other slots running.
- Identify flash results by the actual device number and show only one progress bar for a single device.
- Distinguish Windows FEL detection from confirmed writing, show recovery guidance when the tool has not claimed the device, and check for competing Allwinner flashers before starting without terminating them or ADB.
- Detect Allwinner FEL arrival through Windows device notifications before PhoenixConsole reports progress, show device-detected activity immediately, and retain the clock through initialization without treating duplicate notifications or finished devices as new burns.
- Remove automatic text fitting entirely; htop, Vim, vi and all other programs use the configured terminal font size and line spacing.
- Cancel the flashing listener, firmware inspection, ADB requests and automatic restarts when the tab closes, including when its output channel is full.
- Stop polling ADB while PhoenixConsole owns the USB device. Read its output through a hidden ConPTY so detection and progress appear immediately, use PATH or SDK environment ADB, and avoid the bundled tool's stale ADB. A burn now succeeds on an explicit device `result=Success` even when unused slots report `No device` and aggregate result `2`.
- Run a SHA-256-gated temporary copy of PhoenixConsole 2.1.0 that disables its unconditional `adb.exe` cleanup; the original tools and flash logic stay unchanged.
- Fix nested selection arrays in Windows PowerShell 5.1 that made serial cleanup exit before removal; report initialization failures per device and keep missing results unverified instead of inferring success.
- Remember the last firmware path across tab closures and app restarts, and use a blue rocket mark in the title bar and flashing tab.
- Keep firmware, partitions and erase modes editable while waiting, apply changes automatically, and remove the wait-again button. Check the embedded usbtool product version for full erase without disabling logical erase for older firmware that has no version resource.
- Collapse Linux Shell monitor settings in serial host forms by default.
- Keep Allwinner flashing in a persistent listening loop, time actual writes only, and suppress repeated ready and idle-timeout messages.
- Read partitions from IMG firmware and flash selected partitions, rejecting empty selections and omitting full-disk erase flags.
- Simplify Settings → Application by removing the update, privacy and website groups, and shorten the Windows serial maintenance description.
- Keep firmware flashing off by default, with a persistent switch in Application settings and matching circuit board icons in the title bar and tab.
- Allow choosing and saving a flashing tool folder; only `PhoenixConsole.exe` and its DLLs are required.
- Improve the overall progress bar, remember the erase mode, filter IMG firmware files and hide ADB status until the flashing tool is ready.
- Enlarge and unify status bar typography, and show only the hovered disk's details in its tooltip.

## [0.1.21]

### Added

- Add a Windows firmware flashing tab for Allwinner boards. Choosing an image starts waiting for FEL/FES, triggered by the board's button or an ADB reboot. See live PhoenixConsole progress and logs, then continue waiting automatically after success.

- Optional System information in status bar under Appearance shows the active Linux SSH host's CPU, memory, network rates, uptime and disks on the existing bottom row, grouped by icon and vertical separators. Off by default, it shares the sidebar monitor's collector, compresses by metric with full hover details in narrow windows and stops additional sampling when disabled. It never types into the terminal or occupies serial ports.
- Alt + left-drag selects a rectangular block in every terminal, including mouse-aware programs. Copy joins the selected rows without line breaks and supports Copy on select; ordinary dragging, word selection and line selection are unchanged.
- Add Windows serial port maintenance under Settings → Application: manually scan absent USB COM devices, select and review records, approve administrator access, and inspect individual removal, reconnected/skipped, changed, restart-required or failed results. Present and unverified devices are excluded. Hosts and drivers are preserved; cleanup and renumbering are never automatic. Saved-host references are shown, and cancelling elevation changes no devices.
- Local serial hosts automatically show colored icons when present and gray icons when absent. Background checks only enumerate ports without opening them. Brief disappearances are debounced; three dropouts within a minute latch a gray unstable state until 15 seconds of continuous presence. SSH and Telnet are unchanged.
- Appearance now offers an interface font chosen from fonts installed on the computer, applied immediately and saved. It follows the system UI font by default and falls back when a saved font is unavailable; terminal text keeps its own font setting.
- Ported terminal background images from main, with separate light/dark pictures, enable controls, transparency, previews and clearing. Images are kept in the data directory and cover each terminal split independently.
- Ported the Show host details toggle beside the host search field, with persistent address/note visibility and variable-height rows while retaining lf's manual host ordering and drag-and-drop behavior.
- MobaXterm configurations can import hosts and colors together. Appearance reads current and named palettes from `.mobaconf/.ini` with optional host import; host migration offers accompanying palettes. Hosts and colors are selected independently and saved only after confirmation. Xshell palette import and existing host deduplication remain unchanged.
- Settings → Sync → Migrate hosts supports MobaXterm `.mobaconf`, `.ini`, `.mxtsessions` and single-host `.moba` files. Preview SSH hosts, notes and nested groups before adding them without overwriting saved hosts. Passwords, private keys and recent connections are not imported; interface-only exports explain that they contain no saved hosts.
- Remote network connections automatically show each device's P2P-direct or relayed path and refresh it in the background about every five seconds, with summaries in the server sidebar and network dialog. Queries do not probe device ports or ICMP or block connection controls, and old paths are not reused after lookup failures, address changes or reconnection.
- Remote management offers on-demand checks of the virtual adapter, owned EasyTier core and RPC, device TCP port 22, direct or relayed paths and tunnel protocols. ICMP RTT, TCP connection time and route estimates are shown separately. Results stay local, expire after three minutes and are invalidated when a device address or network changes; checks do not authenticate SSH or upload reports.

### Fixed

- Full-screen programs such as htop temporarily reduce text size to fit 48 rows where possible, leaving room for processes beneath 128 CPU meters. Sizing follows the terminal height, stops at 10 px and restores the configured font on exit without changing remote configuration. Ordinary shells and serial terminals are unchanged; disable Fit full-screen programs under Terminal → Interaction to retain manual sizing.
- Keep modal focus when SSH tabs activate or reconnect asynchronously, so remote-management dialogs remain closable by their close button and Escape. Device and network dialogs replace each other instead of stacking. Background network polling no longer toggles dialog buttons; user operations wait for the in-flight poll instead of being dropped. Repeated remote invalidation notifications no longer append duplicate disconnect messages to stopped terminals.
- Reduce resize flicker when opening or closing the right tool sidebar in Codex and other non-serial terminals using synchronized redraws. Retain the complete frame until the next synchronized redraw, with a 300 ms fallback, and coalesce resize requests within one layout cycle. Ordinary shells and serial terminals do not wait; no extra commands, clearing or reconnection are involved.
- Background terminal output uses a steady red dot to the left of the host icon plus a full-width 1px strip at the actual Dock tab’s top edge, rather than over its inset title content. No flashing, added text or bold labels; fixed positioning keeps dimensions unchanged, and returning or disabling indicators clears both.
- Shift+Insert now pastes in Windows and Linux terminals instead of sending the Insert escape sequence and displaying `^[[2~`. It uses the existing paste encoding, bracketed-paste and broadcast handling while preserving Ctrl+Shift+V and custom shortcuts.
- Network checks now show P2P-direct, relayed and unknown device counts in the remote network dialog, with access to per-device path details. Invalidated or expired results are not presented as current paths.
- Manual host ordering takes priority over automatic name sorting and survives restarts. Each group and the root level remember their own mode, with Sort automatically in the context menu to restore name sorting.
- Windows local and Cmder terminals wait for the ConPTY startup cursor handshake before applying the latest size, preventing input from jumping to the middle of the screen or wrapping at an outdated width after scrolling to the bottom, including in WSL.

## [0.1.19]

### Added

- Updated remote management to `/api/client/ssh/devices` for lease-valid online SSH devices. Device IPs are resolved before connecting and host keys are scoped to device identity. Device churn and IP recycling no longer stop the network; existing leases may renew with empty catalogs, while only affected device channels disconnect. Password saving and catalog dialogs are preserved.

- Fixed terminal selection from a long line’s first character or the left padding before the text missing the first or following characters. Painting and hit testing now share the same pixel-snapped grid, presses in the left padding start at column 0, and the anchor side follows the drag direction.

- Device-log Regex, Match case and Matching lines only now sit above the search field, immediately after Follow, applying instantly instead of through Filters. Narrow sidebars wrap the toolbar without collapsing it onto content; changing search options does not restart collection. Added a Settings › About page that shows only the current version; update checks, channel, automatic updates, privacy and the website link moved to General.

- Remote management now keeps only servers in the sidebar, with double-click sign-in/device browsing and context-menu device, network, disconnect, edit and delete actions. Devices and networks use larger searchable, paginated dialogs with a current-network device filter. Password saving defaults to the system credential store for reuse, retry and cleanup on deletion; passwords and tokens never enter settings. Operation status and network actions are server-scoped.

- Remote management now uses the host-list pattern: a pinned search field for servers, networks and devices, Add server in the top-right toolbar, status-aware server rows with the existing context-menu deletion, an empty-state add action, and a denser network/device detail list.

- Fixed remote sign-in failing on device APIs that return numeric `0/1` enabled flags. Both numeric and Boolean flags are supported, with separate catalog-format and connectivity errors. New servers no longer prefill a test address; sign-in buttons have equal widths and passwords start masked. Saved servers can be deleted from their context menu after confirmation, disconnecting their network and signing out before removing the local profile.

- Added Remote management beside Hosts, Forwards and Credentials: saved server/account profiles, device and virtual-IP catalogs, customer-network switching with on-demand system authorization, and SSH through the existing authentication and host-key checks. Switching stops the previous network first; only devices authorized by the current lease can open SSH. Lease expiry, revocation and exit clean up the owned network process.

- Sidebar Files downloads remember the last local destination across terminals and restarts. Cancelling the picker keeps the saved folder; standalone SFTP tabs still use the current local pane directory.

- Fixed editing in the Ctrl+T ShellLF command terminal: Left/Right, Home/End, Delete and Backspace now work at the cursor, with Ctrl+A/E/K/W shortcuts, while commands still run on the original connection.

- Device logs now support plain, regular-expression and case-sensitive search, optional matching-lines filtering, numbered highlighted results and Enter / Shift+Enter or button navigation. The log font can be set from 12 to 24 and is saved; Split view is off by default and restores the previous sidebar width when closed.

- Improved the default Serial tools layout with an expanding capture preview, a separate bottom sender and a full-width Send button. Auto-reply and Connection now separate toggles, fields, actions and help into clearer groups without enabling Serial assistant.

- Serial tools now offer three Backspace sequences: `^H` (0x08, Xshell’s default), `^?` (0x7F) and VT220 (`ESC [ 3 ~`), saved per host. Choose `^H` when a device can only erase in Xshell.

- Enabling Serial assistant from Auto-reply or Connection now opens the assistant page at the top. Detached serial terminals gain a collapsible tools sidebar, reusing the existing connection and the host’s assistant settings and command groups.

- Added an opt-in, per-host Serial assistant layout with persistent command groups, per-command HEX/line ending/CRC/delay, sequential sending, stop and undo deletion, reusing the existing serial connection. HEX receive/send moved to the footer, and Serial tools now has its own port icon.
- Split LAN settings into connection, password, discovery/pairing, paired devices, local sharing, access permissions, blacklist and activity groups, with a separate Windows firewall group. Password pairing and request approval now show a named success notification instead of only returning to Ready.

- Removed New local terminal from keyboard shortcut settings while retaining its toolbar button. Added customizable Duplicate current terminal, defaulting to Ctrl+Shift+D (Command+Shift+D on macOS), using the existing tab duplication behavior for the current remote terminal.

- Added `shelllf-cli connect <host-id>` to open, reuse or reconnect a desktop terminal. Serial hosts with Linux shell mode now support `exec --terminal`, with HEX-mode guards. The desktop retains ownership of the port; the CLI does not bypass device login or port-busy restrictions.
- Service discovery now retries units individually when a bulk query fails, preventing older systemd versions from silently hiding Bluetooth and custom services after one broken unit. Remaining unreadable units are reported in the summary.

- Reorganized Serial tools into I/O, Auto-reply and Connection tabs, with HEX receive/send on one row. Added multiline sending, explicit LF/CR/CRLF endings, opt-in CRC-16/MODBUS and bounded repeat sending through the existing host connection. Auto-reply retains an independent Rule HEX setting.

- Receive timestamps now use `[ 13:50:47:016 ]`, match the terminal font and size, and sit directly beside output with no excess gutter padding. Measurement details and timestamped copying retain the full date and time zone.

- Fixed LAN ADB mirroring stalling while uploading the server: unused SSH channel receivers no longer block sustained input or large transfers, and forwarding uses low-latency TCP. On Windows, mirroring is reported as running only after a visible window appears; startup timeouts stop the process and log diagnostics. Shared USB devices do not require Wi-Fi debugging. Update both computers.

- Expanded the serial sidebar into Serial tools: capture incoming data, send text or HEX, automatically reply to matching content, and apply a custom baud rate to the existing port (shared by sending and receiving, current connection only). Capture is bounded; matching spans chunks with echo suppression, throttling and a circuit breaker. Replies stop on disconnect or reconnect without opening another serial port.

- Added Utilities in the right sidebar with per-host receive timestamps, millisecond display, two-line monotonic interval measurement and timestamped copying. Metadata stays separate from terminal bytes and is bounded by retained history. Wrapping, scrolling and normal resizing retain timestamps; full-screen applications have no timestamp overlay. LAN terminal preferences are scoped by peer identity and shared resource ID without modifying remote devices or raw log files.

- LAN pairing passwords now require at least six characters, with a shared UI/core minimum and updated Chinese/English guidance. Matching confirmation, password hashing, failed-attempt limits and existing longer passwords remain unchanged.

- LAN-shared SSH hosts now open continuous interactive terminals with multiple tabs, keyboard input, Ctrl+C, resizing, exit codes and reconnecting. Credentials, jump/proxy routes and host-key checks stay on the sharing computer. Independent SSH grants support live revocation, including silent streams, with bounded metadata auditing. Shared SSH SFTP, monitoring sidebars, port forwarding, virtual COM ports and external ADB forwarding are not included.

- Application diagnostics are saved in `log` beside the executable, separated by local date and process. Retention covers today and the preceding six days, with cleanup at startup and across day changes. Background writes use a bounded queue; files rotate at 10 MiB with up to five parts per process per day. Logs capture startup, key failures and Rust panic backtraces without collecting terminal input/output or credentials.

- LAN settings add removal of the current program’s dedicated firewall rules, with ownership checks and post-removal verification. The configuration button is now labeled “Configure firewall”; both configuration and removal still request system consent.

- LAN settings add read-only Windows firewall checks and administrator-assisted rule configuration. Rules are bound to the current program path, private networks and the local subnet on required ports. Results are rechecked, with feedback for network categories, policy restrictions, possible block rules and cancelled consent; the firewall stays enabled and the main app is not elevated.

- LAN cooperation adds dual-stack listeners, scoped direct connections and per-interface multicast discovery, deduplicated by device identity. Hidden discovery, pairing, source-IP blocks and revocation apply across listeners. Removed the protocol-support notice and duplicate LAN settings heading.

- LAN cooperation uses an off-by-default switch and requires a pairing password before enabling. A separate, off-by-default discovery switch controls visibility while retaining direct IP pairing. Visibility is persisted and applies without restarting networking.

- LAN ADB sharing adds controller-side scrcpy mirroring, streamed APK installation and a dedicated dual-pane file browser. These use existing device whitelists, per-computer grants and immediate revocation. Encrypted channels stay pinned to one device without exposing the owner's ADB server, other devices or local disks; bounded audit logs record channel categories and byte counts.

- LAN cooperation now opens interactive serial and ADB terminals: live bidirectional serial data, hex input/output and Break, plus ADB shells with terminal resizing. Devices open on the owning computer, with whitelists, per-computer device grants, immediate revocation/disconnect and bounded metadata-only audit logs. Password pairing grants the current whitelist without depending on SSH hosts or SSH execution permissions.

- Opt-in LAN cooperation in Settings: discover IPv4 peers, require a pairing password before enabling, pair with a password or an approval dialog, share selected SSH hosts with view/execute permissions, and run bounded non-interactive commands through the owning computer without transferring credentials. Rejected requests can blacklist their source IP, and Settings can remove blocks. Paired routes are available through `shelllf-cli lan`.

- Settings now uses “Sync” for migration and cross-device sync. Import Xshell SSH/Telnet hosts from .xsh files, folders or unencrypted ZIP-format .xts/.zip archives, previewing hosts and preserving folder groups without overwriting existing hosts. Saved secrets and scripts are not imported.

- Device logs support Android app/PID/Tag, time and crash filters; Ubuntu system/service/file sources; and service-detail shortcuts, bookmarks and copying complete entries.
- Export diagnostic ZIP bundles for Android and Ubuntu with selectable system, resource, log and service/app information. Android optionally includes screenshots and a device-matched full bugreport; a manifest records failures and truncation.
- New local and Cmder terminals accept a start folder for that launch, with a global default folder in Settings. Windows can open a separate ShellLF administrator terminal window.

- Added opt-in per-host device logs in the right sidebar: Android logcat and Linux dmesg, refreshed every second with pause, local clear, severity and keyword filters, and export. Optional Android su or non-interactive Linux sudo is checked before use.

- Local terminals support a separate, automatically detected Cmder installation with its own title bar button, without changing the regular local shell.

- Terminal notifications include an optional new-output indicator: background terminal tabs show a red dot for unread output, cleared when viewed.

- Serial Linux shell mode provides services, processes, connections and system monitoring alongside the console, with network/ADB file transfer and a ZMODEM file picker as fallback.
- Configure monitoring channels per host. Auto prefers SSH, then ADB, and finally idle serial sampling; device boot identities prevent silently choosing another board.
- ADB file browsing and uploads/downloads support Android and Linux boards, including legacy adbd versions that only allocate a PTY.
- ADB device tools offer separate-window scrcpy mirroring with mouse and keyboard control of Android devices. Audio is off by default and can be enabled before starting. APK installation, app launching and named device selection are also supported; mirroring uses a complete official scrcpy bundle.
- Reuse saved password credentials in host forms and file-transfer authentication without changing the current username.
- Ctrl+T opens the ShellLF command terminal for temporary SSH connections; the separate local terminal remains available in the title bar.

### Improved

- Terminal content and cursor refreshes no longer broadcast unchanged tab/status metadata to the workspace. Detached windows refresh their own content instead of observing every workspace notification.

- Hardware bandwidth channels are discovered dynamically from mtop and are only sampled over connected SSH/ADB channels. Serial sampling skips mtop, pauses quietly during terminal use and keeps the last readings.
- The monitor uses a compact pause indicator instead of a multiline notice that shifts the data. Unsupported ADB devices show a shorter mirroring message.

### Fixed

- Fixed garbled host and group names when importing legacy Chinese Xshell `.xts`/`.zip` backups. Archive paths are decoded from their original UTF-8 or GBK/GB18030 bytes before validation, retaining CP437 compatibility and traversal protection without modifying backups or existing hosts.

- Reduce multi-terminal overhead with shared, lazy display matchers and inline cell text. Idle, unfocused terminals poll less often; output queues apply backpressure, and closing a terminal releases blocked output producers without reducing scrollback.

- Keep local terminal launch settings stable during directory checks, prevent overlapping administrator authorization requests, and reject invalid administrator arguments instead of starting the regular app.

- New-output tab indicators ignore CLI cursor, title and color changes and identical text redraws, avoiding false unread dots from idle refreshes after a response finishes.

- Android system monitoring shows `ro.product.cpu.abi` (such as `arm64-v8a`) when available, falling back to the kernel architecture without changing ordinary Linux reporting.

- Fixed Android ADB directory browsing for serial hosts failing with invalid or incomplete data and hiding paths when command status markers use CRLF line endings.

- Prevent command snippets from sending bracketed-paste escape sequences to login prompts and other shells that do not support them.
- Preserve directory records and filenames when legacy ADB PTY sessions convert newlines, without replaying ordinary failed commands.

## [0.1.18]

### Added

- Per-host terminal encoding: UTF-8 by default, with GBK and GB18030 for SSH, Telnet and serial terminals. Receive decoding is streamed across packets, text input is encoded for the connection, and HEX and file-transfer bytes stay unchanged.
- Import Xshell `.xcs` color schemes under Settings → Appearance → Theme. A file may contain several schemes, including bold text, background and ANSI 16 colors. Imported schemes persist across launches, update when reimported under the same name, and can be removed.
- Configure automatic reconnection per host. Serial, SSH and Telnet terminals retry a dropped connection at a chosen interval, from 1 to 3600 seconds; disabling it, disconnecting or closing the tab stops retrying.
- Save connection logs per host without choosing a file. An optional folder can be selected, otherwise logs go to the app data folder. Files use the host name and date, rotate at midnight, and can still be cleared or deleted from the terminal.
- Show HEX receive and HEX send for serial terminals in the right sidebar. Each tab keeps its own modes, and saved hosts remember them for new tabs.
- Optionally hide complete AI citation markers in the terminal grid under Settings → Terminal → Interaction. Ordinary spaces and unrelated symbols are left alone; copying, search and saved logs keep the original text.

### Improved

- Ctrl+T opens a local terminal while the terminal has focus. Other Ctrl-letter shortcuts still reach the shell.
- Serial terminals show `COM3 connected successfully` after opening and after a successful automatic reconnection.

## [0.1.17]

### Shared core for mobile

This release moves the desktop app's SSH connections, SFTP transfers, host and credential management, database persistence and cloud sync into Rust libraries independent of the interface. The desktop app now uses these shared cores, and Swift and Kotlin bindings let future iOS and Android clients use the same authentication, resumable transfers and end-to-end encrypted sync. The shared cores and mobile bindings are MIT licensed; the desktop app remains GPL-3.0-only.

### Added

- App lock: require a password at startup, lock automatically after inactivity, and choose whether the external CLI remains available while locked. The lock settings and password verifier are kept in the system keychain.
- On Windows, “Minimize to tray on close” under Settings → General → Window keeps connections, transfers and port forwards running after the window is closed. Restore the window or quit from the tray. Off by default. ([#83](https://github.com/since2006/shell-rs/issues/83))
- Choose the terminal cursor's shape and whether it blinks under Settings → Terminal → Interaction.
- “Duplicate session” in a terminal tab's menu carries over its title and, for SSH terminals that report it, its working directory.

### Improved

- The left sidebar remembers whether it was shown or hidden across launches.
- Open saved hosts directly from the title bar's Quick connect button. The sidebar toggle follows the panel's edge when resized, and the panel stays at least as wide as its default.

### Fixed

- On macOS, waking from sleep or switching displays could crash ShellRS while the screen was temporarily unavailable.
- On Windows without the Visual C++ Redistributable, such as Windows 11 LTSC, ShellRS didn’t start: “VCRUNTIME140.dll was not found”.

## [0.1.17-beta.1]

### Fixed

- On Windows without the Visual C++ Redistributable, such as Windows 11 LTSC, ShellRS didn’t start: “VCRUNTIME140.dll was not found”.

## [0.1.16]

### Added

- Cloud sync: sync your data between computers, end-to-end encrypted (E2EE): it’s encrypted before it leaves this computer, so remote storage holds only ciphertext, and only devices with the password can read it.
- When the tabs don’t fit, scroll the tab bar sideways with the mouse wheel.

### Fixed

- In a terminal, Home and End didn’t move to the start and end of the line when zsh on the server was set up with oh-my-zsh and the like.

## [0.1.16-beta.1]

### Added

- Cloud sync: sync your data between computers, end-to-end encrypted (E2EE): it’s encrypted before it leaves this computer, so remote storage holds only ciphertext, and only devices with the password can read it.
- When the tabs don’t fit, scroll the tab bar sideways with the mouse wheel.

## [0.1.15]

### Added

- Compose pane: write and edit commands below the terminal, several lines if you like, before sending them. Open it with ⌘⇧E (Ctrl+Shift+E on Windows and Linux) or from the terminal’s context menu. Command broadcast’s command bar is now the compose pane.
- Middle-click a tab to close it, as × does.

### Improved

- On Windows the interface font size defaults to 14, the same size as the system’s own text.
- Importing hosts no longer lists hosts whose username is git, or the addresses of GitHub, GitLab and other code hosting services, which are for pushing and pulling code, not for logging in.
- With only one tab left, it still looks like a selected tab, as it does among others.

### Fixed

- On Windows, the dialog of “Upload…” showed only folders, so no file could be chosen.
- In the Linux AppImage, commands such as cargo and rustc failed with “unknown proxy name” in a local terminal running zsh.
- When the computer was busy, files dropped on a remote terminal were sometimes asked for in a dialog instead of going up at once.
- In a terminal, typing with an input method after moving the cursor back into text already typed put the composition on top of the text after it, so neither could be read.
- The borders around the buttons at either end of the tab bar didn’t line up with the tab bar’s bottom line.
- The bottoms of letters such as g and p were cut off in tab names.

## [0.1.15-beta.2]

### Improved

- With only one tab left, it still looks like a selected tab, as it does among others.

### Fixed

- In a terminal, typing with an input method after moving the cursor back into text already typed put the composition on top of the text after it, so neither could be read.

## [0.1.15-beta.1]

### Added

- Compose pane: write and edit commands below the terminal, several lines if you like, before sending them. Open it with ⌘⇧E (Ctrl+Shift+E on Windows and Linux) or from the terminal’s context menu. Command broadcast’s command bar is now the compose pane.

### Improved

- On Windows the interface font size defaults to 14, the same size as the system’s own text.
- Importing hosts no longer lists hosts whose username is git, or the addresses of GitHub, GitLab and other code hosting services, which are for pushing and pulling code, not for logging in.

### Fixed

- On Windows, the dialog of “Upload…” showed only folders, so no file could be chosen.
- The borders around the buttons at either end of the tab bar didn’t line up with the tab bar’s bottom line.
- The bottoms of letters such as g and p were cut off in tab names.

## [0.1.14]

### Added

- Projects in the right sidebar beside local terminals: keep local terminals in groups like hosts, and after reopening ShellRS carry on in the folders they were in.
- Terminals in Projects keep their last 1,000 lines of output when closed or when ShellRS quits, and show them when opened again; you can turn this off in Settings.
- Shift+Enter takes a new line in programs that support it, such as Claude Code, in local and remote terminals.
- Maximize window ⌃⌘↑ and Restore window ⌃⌘↓ shortcuts (macOS).
- A system-wide Show or hide ShellRS shortcut that works from any app; it has no keys until you set them in Settings › Keyboard shortcuts.

### Improved

- The right sidebar remembers for each host whether it’s open and which tool it shows: open Files on a host, and it opens by itself whenever you connect to that host.
- In a terminal on Windows and Linux, Ctrl with a letter (such as tmux’s Ctrl+B) goes to the shell instead of triggering a ShellRS shortcut.
- The mouse pointer is an I-beam over a terminal’s text.
- A local terminal tab with a long title shows just the folder’s name.
- A long tab name ends in “…” instead of making the tab very wide.
- When importing hosts, hovering over a name, address or other value cut short shows all of it.

### Fixed

- Box drawing such as the lines between tmux panes came apart into dashes in terminals.
- On small screens, such as a laptop at 150% scaling, the window ran off the screen the first time it opened.
- On Linux, GNOME and other desktops showed a generic app icon in the dock instead of ShellRS’s.
- When importing hosts, a long authentication name covered the Status column.

## [0.1.14-beta.4]

### Added

- Projects in the right sidebar beside local terminals: keep local terminals in groups like hosts, and after reopening ShellRS carry on in the folders they were in.
- Terminals in Projects keep their last 1,000 lines of output when closed or when ShellRS quits, and show them when opened again; you can turn this off in Settings.

## [0.1.14-beta.3]

### Improved

- The right sidebar remembers for each host whether it’s open and which tool it shows: open Files on a host, and it opens by itself whenever you connect to that host.
- The mouse pointer is an I-beam over a terminal’s text.

## [0.1.14-beta.2]

### Added

- Maximize window ⌃⌘↑ and Restore window ⌃⌘↓ shortcuts (macOS).
- A system-wide Show or hide ShellRS shortcut that works from any app; it has no keys until you set them in Settings › Keyboard shortcuts.

### Improved

- In a terminal on Windows and Linux, Ctrl with a letter (such as tmux’s Ctrl+B) goes to the shell instead of triggering a ShellRS shortcut.

## [0.1.14-beta.1]

### Added

- Shift+Enter takes a new line in programs that support it, such as Claude Code, in local and remote terminals.

### Improved

- A local terminal tab with a long title shows just the folder’s name.
- A long tab name ends in “…” instead of making the tab very wide.

## [0.1.13]

### Added

- Import hosts from ~/.ssh/config and ~/.ssh/known_hosts: open it from the host list’s “…” menu or the context menu of its empty space, preview the hosts, tick the ones to import, and change each one’s name, group, username and authentication.
- Broadcast input: click the megaphone at the left of the tab bar and check a few terminals; they’re shown side by side, and the command bar above them sends a command to all of them. Turn on Sync keys to have typing in one go to the others too.
- Windows portable version: unzip and run, with all its data in the data folder next to the program; it updates itself too.

### Improved

- After a remote terminal disconnects, Space closes the tab; Enter still reconnects.
- Less processor use in virtual machines without a graphics card (where the processor draws the interface): fewer frames while a terminal scrolls, a cursor that doesn’t blink, and no animations.
- In the Chinese interface, What’s new opens the changelog in Chinese.

### Fixed

- Terminal text looked blurry at display scaling such as 150%.
- A terminal shown in a split popped up a reminder when its bell rang.

## [0.1.13-beta.3]

### Added

- Broadcast input: click the megaphone at the left of the tab bar and check a few terminals; they’re shown side by side, and the command bar above them sends a command to all of them. Turn on Sync keys to have typing in one go to the others too.

### Fixed

- A terminal shown in a split no longer pops up a reminder when its bell rings.

## [0.1.13-beta.2]

### Improved

- Less processor use in virtual machines without a graphics card (where the processor draws the interface): fewer frames while a terminal scrolls, a cursor that doesn’t blink, and no animations.

## [0.1.13-beta.1]

### Added

- Windows portable version: unzip and run, with all its data in the data folder next to the program; it updates itself too.

### Improved

- In the Chinese interface, What’s new opens the changelog in Chinese.

## [0.1.12]

### Added

- ZMODEM in the terminal: run rz or sz on the remote end to upload or download files, or drop files on a remote terminal to upload them.
- Telnet hosts, with automatic login, jump hosts and proxies.
- Serial hosts: connect to a serial port of this computer, with Test connection and Send break.
- Kubernetes in the right sidebar: browse cluster resources and container logs, edit YAML, restart and delete. Off by default; turn it on in Settings › Terminal › Sidebar tools.
- tmux in the right sidebar: list, create, attach, rename and end tmux sessions.
- GPU/NPU in the right sidebar: utilization, memory, temperature, power and compute processes of NVIDIA and Huawei Ascend cards. Off by default; turn it on in Settings › Terminal › Sidebar tools.
- Settings › Terminal › Sidebar tools: choose which tools the right sidebar shows.
- Interface font size in Settings › Appearance; outside the terminal, ⌘= / ⌘- change it.
- Select all, Copy IP and Copy ID in the terminal’s context menu.

### Improved

- A host’s protocol can be changed when editing it.
- Editing or deleting a host no longer affects tabs already open; new tabs use the new settings.
- Host icons are always in color; a tab that is disconnected or connecting shows its icon and name in gray instead of a status dot.
- The status bar shows the current tab’s connection.
- SFTP transfers several files at once, so many small files upload and download faster; set how many in Settings › SFTP.
- System names, CPU models and the like that don’t fit in Monitor wrap instead of being cut off.

### Fixed

- A bastion host’s ssh:// link with a / in the username connected to the wrong address.
- When a jump host couldn’t reach the target host, the error read as if the jump host itself had timed out.
- Dragging a selection past the top or bottom of the terminal didn’t scroll, so text off screen couldn’t be selected.
- After running programs such as ollama, 11;rgb:… appeared after the prompt.
- The Linux version didn’t open on older systems such as Ubuntu 20.04; glibc 2.31 or later is now enough.

## [0.1.11-beta.2]

### Added

- Telnet hosts, with automatic login, jump hosts and proxies.
- Serial hosts: connect to a serial port of this computer, with Test connection and Send break.
- Kubernetes in the right sidebar: browse cluster resources and container logs, edit YAML, restart and delete. Off by default; turn it on in Settings › Terminal › Sidebar tools.
- tmux in the right sidebar: list, create, attach, rename and end tmux sessions.

### Improved

- A host’s protocol can be changed when editing it.
- Editing or deleting a host no longer affects tabs already open; new tabs use the new settings.
- Host icons are always in color; a tab that is disconnected or connecting shows its icon and name in gray instead of a status dot.
- The status bar shows the current tab’s connection.

## [0.1.11-beta.1]

### Added

- GPU/NPU in the right sidebar: utilization, memory, temperature, power and compute processes of NVIDIA and Huawei Ascend cards, laid out for 8-card machines. Off by default; turn it on in Settings › Terminal › Sidebar tools.
- Settings › Terminal › Sidebar tools: choose which tools the right sidebar shows.
- Interface font size in Settings › Appearance; outside the terminal, ⌘= / ⌘- change it.
- Select all, Copy IP and Copy ID in the terminal’s context menu.

### Improved

- SFTP transfers several files at once, so many small files upload and download faster; set how many in Settings › SFTP.
- System names, CPU models and the like that don’t fit in Monitor wrap instead of being cut off.

### Fixed

- A bastion host’s ssh:// link with a / in the username connected to the wrong address.
- Dragging a selection past the top or bottom of the terminal didn’t scroll, so text off screen couldn’t be selected.
- After running programs such as ollama, 11;rgb:… appeared after the prompt.
- The Linux version didn’t open on older systems such as Ubuntu 20.04; glibc 2.31 or later is now enough.

## [0.1.10]

### Added

- Files in the right sidebar: browse, upload, download and edit remote files beside the terminal, over the terminal’s own connection, without logging in again.
- Files follows the terminal’s current folder; bash and zsh can be set up for it in one click.
- Find files on the remote side of SFTP.
- Color icons for SFTP file lists (Settings › SFTP › Icon style).
- Tabs show their connection: a yellow dot while connecting, a red one when disconnected. Press Enter in a disconnected remote terminal to reconnect.

### Improved

- When a server’s host key changes, you can check the fingerprint and choose Update and connect, without editing known_hosts by hand.
- A host’s name can be left empty; its address is used instead.

### Fixed

- On Windows, some bastion hosts set to use ShellRS as their Xshell or WinSCP client said “Please use the official client”.
- Tabs connected to Windows hosts didn’t show the Windows icon.

## [0.1.10-beta.2]

### Improved

- When a server’s host key changes, you can check the fingerprint and choose Update and connect, without editing known_hosts by hand.

### Fixed

- On Windows, some bastion hosts set to use ShellRS as their Xshell or WinSCP client said “Please use the official client”.

## [0.1.10-beta.1]

### Improved

- When a server’s host key changes, you can check the fingerprint and choose Update and connect, without editing known_hosts by hand.

### Fixed

- On Windows, some bastion hosts set to use ShellRS as their Xshell client said “Please use the official client”.

## [0.1.9]

### Added

- Local terminal in Settings › Terminal: choose the shell local terminals run, with its arguments; the list offers the common shells installed on this computer.
- Custom shortcuts can use Shift with Insert, Delete and similar keys, such as Shift+Insert to paste.

### Improved

- On Windows, local terminals run PowerShell by default, and their tabs show only the program’s name.
- The Windows installer is in Chinese on Chinese systems.
- The app icon is the same size as other apps’ icons on macOS.

## [0.1.9-beta.1]

### Added

- Local terminal in Settings › Terminal: choose the shell local terminals run, with its arguments; the list offers the common shells installed on this computer.
- Custom shortcuts can use Shift with Insert, Delete and similar keys, such as Shift+Insert to paste.

### Improved

- On Windows, local terminals run PowerShell by default.
- The Windows installer is in Chinese on Chinese systems.
- The app icon is the same size as other apps’ icons on macOS.

## [0.1.8]

### Added

- Interaction in Settings › Terminal: copy on select, and make right-click paste, show a menu or do nothing.

### Improved

- macOS packages come separately for Apple silicon and Intel, so downloads are smaller.

### Fixed

- On ESXi and similar hosts, Test connection said keyboard-interactive authentication was needed, and saved passwords didn’t work.
- Restart to update said a file couldn’t be found when updates were checked for soon after starting.

## [0.1.8-beta.1]

### Added

- Interaction in Settings › Terminal: copy on select, and make right-click paste, show a menu or do nothing.

### Improved

- macOS packages come separately for Apple silicon and Intel, so downloads are smaller.

### Fixed

- On ESXi and similar hosts, Test connection said keyboard-interactive authentication was needed, and saved passwords didn’t work.

## [0.1.7]

### Added

- On Windows, the SFTP local folder list shows every drive, so you can switch to another one.

### Improved

- Click a column title in SFTP file lists to sort by it.

### Fixed

- Uploads through some bastion hosts failed, and saving in the editor dropped the SFTP connection.
- Columns widened by dragging in SFTP went back to their old width after changing folders.

## [0.1.7-beta.2]

### Added

- On Windows, the SFTP local folder list shows every drive, so you can switch to another one.

### Improved

- Click a column title in SFTP file lists to sort by it.

### Fixed

- Columns widened by dragging in SFTP went back to their old width after changing folders.

## [0.1.7-beta.1]

### Fixed

- Uploads through some bastion hosts failed, and saving in the editor dropped the SFTP connection.

## [0.1.6]

### Added

- `shellrs exec --terminal` in the external CLI: runs a command in a terminal already open in ShellRS, for bastion hosts that allow logging in only once.
- A scrollbar on the right of the terminal, to drag through earlier output.

## [0.1.6-beta.1]

### Added

- `shellrs exec --terminal` in the external CLI: runs a command in a terminal already open in ShellRS, for bastion hosts that allow logging in only once.

## [0.1.5]

### Added

- An English interface: it follows the system language by default, or choose one in Settings › Appearance › Language; changes apply at once.
- An English user manual; the README shows the English version by default.
- Anonymous usage statistics, which can be turned off in Settings › About › Privacy.

### Improved

- The default dark appearance is a softer charcoal gray.
- Hovered and selected rows in lists are easier to tell apart.
- With split panes, the right sidebar follows the remote terminal you click into, and its title shows the host’s name.
- Docker tabs that don’t fit scroll sideways instead of being cut off.

### Fixed

- The right sidebar closes once a tab dragged into another group covers the terminal.

## [0.1.4]

### Added

- Terminal themes: 10 color schemes each for the light and dark appearance, and the interface can take the theme’s colors too.
- Keyword highlighting in the terminal: color the text that matches your rules, and get a notification when one matches if you like.
- Keyboard shortcuts in Settings: view, rebind, disable or restore shortcuts, with new shortcuts to switch tabs.
- In the terminal, ⌘= / ⌘- / ⌘0 (Ctrl on other platforms) change the terminal font size; outside it, they zoom the interface.
- Settings › General: remember the window’s size and position.
- Settings › About: a link to the website.
- The external CLI can list, create, change and delete hosts and credentials (`shellrs hosts`, `shellrs credentials`), and sync folders with `shellrs sync`.

### Improved

- Searching the host list also finds group names.
- Settings stays on its category when you switch to another tab and back.
- The terminal font size ranges from 10 to 28.
- The external CLI lists hosts with `shellrs hosts list`.

### Fixed

- The terminal no longer freezes when a remote program stops halfway through a frame.

## [0.1.3]

### Added

- A built-in editor for SFTP: double-click a text file to edit it in an editor tab, and ⌘S saves it straight back to the server, with syntax highlighting for common languages.
- SFTP preview: double-click an image for a quick look, and zoom in, zoom out or see it at actual size; right-click Markdown and SVG files and choose Preview.
- Show hidden files in SFTP, separately for the local and remote sides.
- Copy path in the SFTP context menu.
- Web addresses in the terminal show as links; ⌘-click (Ctrl-click on other platforms) opens them in the browser.
- Mouse support in the terminal: click and scroll in vim, htop and tmux.
- What remote programs (such as tmux and vim) copy goes straight to this computer’s clipboard.
- Terminal notifications: when a program asks for a notification or rings the bell while ShellRS isn’t in front, you get a system notification.
- `shellrs exec --json` in the external CLI: no more quoting trouble or garbled text in Windows PowerShell.

### Improved

- The context menu of SFTP folders no longer has a needless Open; double-click to go in.

## [0.1.2]

### Added

- Quick connect: Quick connect… at the top right of the title bar connects to a host without saving it, keeping the password in memory only (to add a host, use + in the host list or ⌘N).
- Find a host on the start page: search the saved hosts, then press Enter or click to connect.

### Improved

- Test connection no longer needs a password; without one, it tries the way No password does.

## [0.1.1]

### Improved

- A shorter skill description for AI agents.

## [0.1.0]

The first public release of ShellRS.

### Added

- Hosts and groups: saved, with groups nested to any depth, search, and dragging to arrange them.
- Credentials: passwords, keys (a file on this computer, pasted or newly generated) and the SSH agent; several hosts can share one credential.
- Connections: direct, through jump hosts, or through an HTTP / SOCKS5 proxy.
- Terminals: local terminals and multiple SSH terminals, with find, clear and latency.
- The right sidebar: Monitor, Network, Processes, Services, Docker, History and Snippets for the current remote terminal.
- SFTP: a WinSCP-style dual-pane file browser, with resumable uploads and downloads and a transfer queue.
- Port forwarding: local, remote and dynamic, reconnecting after a drop, and able to start with ShellRS.
- Opening from bastion hosts: open a terminal or SFTP with `ssh://` and `sftp://` links, as with Xshell and WinSCP, without saving the connection.
- The external CLI: the `shellrs` command lets AI agents run commands and transfer files with the saved hosts.
- Online updates: new versions are checked for and downloaded in the background, announced at the top right of the title bar, and installed on restart or quit.

## [0.1.0-beta.9]

### Added

- Bastion hosts can open ShellRS’s SFTP with an `sftp://` link, as they open WinSCP.
- When ShellRS is opened from a bastion host, the host sidebar on the left collapses and the terminal or SFTP fills the window.

## [0.1.0-beta.8]

### Fixed

- Connections opened from bastion hosts closed right after logging in.

## [0.1.0-beta.7]

### Fixed

- Some bastion hosts couldn’t be reached: SSH servers such as Apache SSHD that have no curve25519 and offer only 2048-bit DH groups used to drop the connection during the handshake. Key exchange now matches OpenSSH’s defaults, with ECDH (NIST curves), and group exchange accepts 2048-bit groups: any server OpenSSH reaches with its defaults, ShellRS reaches too.
- A failed connection says why, such as connection refused, timed out, or no algorithm in common with the server (listing the server’s), instead of only “Couldn’t establish an SSH connection. Check the address, port and host key”.
- Docker: an image with several tags shows one row per tag; details and deletion apply to that row’s tag, and deleting removes only that tag. An image with a repository name but no tag shows as “repository:<none>” instead of being taken for “repository:latest”. Images with a registry address (such as `registry.example.com/app:1.0`) can now be deleted and inspected too.

## [0.1.0-beta.6]

### Added

- Opening from bastion hosts: bastion hosts such as JumpServer can call ShellRS as they call Xshell (`ShellRS ssh://user@address:port`, or `-url ssh://… -newtab name`) to open a terminal tab to the host. It’s a temporary connection: it isn’t saved to the host list and goes away when its tabs close, and a password in the link stays in memory only. When ShellRS is already running, the link opens there instead of in another copy. The program to enter in the bastion host is `shellrs.exe` in the installation folder on Windows (by default `%LOCALAPPDATA%\Programs\ShellRS\shellrs.exe`), and `/Applications/ShellRS.app/Contents/MacOS/shellrs` on macOS.
- External CLI: `shellrs list` also lists temporary connections with tabs open (marked as temporary), so agents can run commands and transfer files with them.
- External CLI: Agent Skills can be installed to WorkBuddy.

### Improved

- Once a new version has downloaded, the update button at the top right of the title bar turns green to stand out. The update dialog no longer lists the release notes: What’s new opens the changelog on the website, next to Restart to update.
- Docker: compose projects with several containers start collapsed; a project with one container, running, starts expanded.

## [0.1.0-beta.5]

### Added

- A right sidebar for terminals: with an SSH terminal in front, a column of tool buttons runs down the right edge of the window. Click one to open it on the right; ⌘⌥B (Ctrl+Alt+B on other platforms) shows or hides it. The tools run over the terminal’s own SSH connection, without logging in again:
  - **Snippets**: save common commands by category, and type one into the terminal or run it with a click.
  - **History**: the host’s bash history, searchable; type a command into the terminal or run it with a click.
  - **Docker**: containers grouped by compose project, to start, stop, restart and view logs; details and deletion for volumes, images and networks.
  - **Services**: systemd services’ status and logs, to start, stop, restart and enable at boot.
  - **Processes**: the memory and CPU use of processes, with details and ending a process.
  - **Network**: TCP and UDP connections and listening ports, with the processes they belong to.
  - **Monitor**: live CPU, memory, network and disk.

  Services, Processes, Network and Monitor support Linux hosts only.
- Copy IP address in the host context menu (Copy hostname when the address is a domain name).

### Improved

- Hints in the port forwarding and credential lists show on the right of the row, as in the host list.
- The SFTP selection rectangle has the same color as selected files.
- The app icon has more margin.

### Note

- The first start upgrades the local database (adding snippets), backing it up first as `shellrs.db.v13.bak`. After the upgrade, 0.1.0-beta.4 and earlier can no longer open the database.

## [0.1.0-beta.4]

### Fixed

- Windows: paths in the SFTP local panel no longer show as `\\?\C:\Users` but as the usual `C:\Users`, and so does Source in the transfer queue. Local bookmarks added earlier with `\\?\` can be deleted and added again; uploads stopped halfway before the update can’t be resumed and have to start over.

## [0.1.0-beta.3]

### Improved

- macOS: the close button at the top left of the window now hides ShellRS in the background, with open connections, SFTP transfers and port forwarding running as before; click the Dock icon to get the window back with all its tabs. To quit, press ⌘Q or right-click the Dock icon and choose Quit. Before, after the window was closed, ShellRS stayed in the Dock but its window couldn’t be opened.
- The start page no longer repeats a hint when there are no recent connections.

## [0.1.0-beta.2]

The first test release of ShellRS, on the Beta channel only, to try out installation and online updates. Later test releases arrive by online update.

### Added

- Hosts and groups: saved, with groups nested to any depth, search, and dragging to arrange them.
- Credentials: passwords, keys (a file on this computer, pasted or newly generated) and the SSH agent; several hosts can share one credential.
- Connections: direct, through jump hosts, or through an HTTP / SOCKS5 proxy.
- Terminals: local terminals and multiple SSH terminals, with find, clear and latency.
- SFTP: a WinSCP-style dual-pane file browser, with resumable uploads and downloads and a transfer queue.
- Port forwarding: local, remote and dynamic, reconnecting after a drop, and able to start with ShellRS.
- The external CLI: the `shellrs` command lets AI agents run commands and transfer files with the saved hosts.
- Online updates: new versions are checked for and downloaded in the background, announced at the top right of the title bar, and installed on restart or quit.
