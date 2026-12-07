# RK firmware flashing

Windows has a separate **RK固件烧录 / RK firmware flashing** tab. Enable it in
**Settings → Application → RK firmware flashing**; its circuit-board button
then appears in the title bar independently of AW firmware flashing.

This version flashes complete Rockchip `update.img` packages through Windows
`upgrade_tool` 2.46. It offers two modes: **Full image** (`UF`) and **Selected
partitions** (`DI`). It does not offer erase modes or simultaneous multi-board
flashing.

## Prepare the tools

The following archives were downloaded into the local, Git-ignored `dist/`
directory and checked against the distributor's SHA-256 catalog:

| Archive | SHA-256 |
| --- | --- |
| `DriverAssitant_v5.13.zip` | `b2cabce5ab23551d8649c1201ef741fd73c8326044b78edac5439f013f034ff9` |
| `upgrade_tool_v2.46.zip` | `de1dc7ce00ed5cfdaa0432f1c7e3efaf096e5dbb7e0ad851345739f6342c06dc` |

Source: the [ArmSoM Rockchip tools collection](https://github.com/ArmSoM/rockchip-tools),
under `downloads/driver-assistant/` and `downloads/upgrade-tool/`. ArmSoM is
the board-vendor mirror, not Rockchip's official website. Catalog and download
checks confirm file integrity relative to this mirror, not board compatibility.
Rockchip's [Toybrick downloads page](https://t.rock-chips.com/wiki.php?filename=资料下载/资料下载)
also provides the official flashing-tool bundle.

Extract the driver archive and run
`dist/DriverAssitant_v5.13/DriverAssitant_v5.13/DriverInstall.exe` manually
when ready to install the driver. ShellLF does not install drivers automatically.

Keep `upgrade_tool.exe` and `config.ini` inside an `upgrade_tool_window` folder
beside `ShellLF.exe`. In a development checkout the application also searches
`dist/upgrade_tool_window/`. The previous `upgrade_tool_v2.46` folder name and
the archive's nested `upgrade_tool_v2.46_for_window/upgrade_tool.exe` remain
supported. You can choose a different tool folder in the flashing tab; after
moving a manually selected folder, choose its new location again.

## Flash a complete package

1. Use a firmware package supplied for the exact board, storage and memory
   configuration. Install the Rockusb driver and enter Loader or Maskrom mode
   as described by the board vendor.
2. Open RK firmware flashing, select the tool folder if needed, and choose the
   complete `.img` package.
3. Click **Start flashing**. The application checks for an `RKFW` package header,
   records the file size and modification time, and starts polling `LD`.
4. With exactly one board connected, ShellLF runs
   `upgrade_tool.exe -s <LocationID> UF <firmware>` using separate process
   arguments. `LocationID` is taken from the device list. With multiple boards
   connected, flashing waits until only one remains.
5. Read the actual tool output, current-stage percentage and elapsed write
   time. Only a successful process exit together with `Upgrade firmware ok.`
   counts as success. A substep reaching 100% is not overall success.
6. After completion, disconnect the finished board and connect the next one.
   An attached board is attempted only once until it leaves the device list,
   including after failure. Failed devices are not retried automatically.

## Flash selected partitions

1. Switch the mode to **Selected partitions**. The page reads the partition
   directory from the same `update.img` and lists the partitions that can be
   written individually, such as `boot` and `rootfs`.
2. Select one or more partitions, or use **Select all**, **Invert**, and
   **Clear**. Starting is disabled while nothing is selected.
3. On the device, ShellLF extracts only the selected images to a temporary
   folder. `SELF` entries and partition-table or packaging entries are not
   written. A sparse image is expanded only for the capacity check.
4. In Maskrom mode, ShellLF downloads the package's loader with `DB` and waits
   for Loader at the same USB location. It then reads the device partition
   table with `PL`. Every selected name must match
   exactly one device partition with enough space; otherwise nothing is
   written.
5. Each selected partition is written with
   `upgrade_tool.exe -s <LocationID> DI -<name> <image>`. The partition table
   is not rewritten and no whole-disk erase runs. Dynamic `super` partitions
   are not split into their logical partitions.

The selection is stored by partition name and survives tab and app restarts.
Replacing the firmware drops names the new package no longer contains.
Only the conventional RKFW wrapper containing one RKAF file directory is
supported for selected-partition mode. Other containers remain available
through full-image flashing.

The tool folder and firmware path are remembered independently of AW settings.
Restoring a tab or restarting ShellLF does not start flashing automatically.
If the firmware file changes while listening, the next write is blocked and
listening stops; wait for packaging to finish and start again.

Stopping, closing the tab, and quitting ask for confirmation while the listener
is armed. They terminate the owned tool process. An interrupted write may leave
the board unable to boot; use its documented recovery procedure to re-enter
Loader or Maskrom mode and flash again.

## Validation boundary

The downloaded executable's help and bundled manual confirm `LD`,
`-s <LocationID>` and `UF <Firmware>`. Automated tests use synthetic device
output, temporary firmware files and harmless child processes; they do not
write to a USB device. RK3572 compatibility still needs a real board and
matching firmware.

The RKFW wrapper layout is documented in Rockchip's
[`RKImage.h`](https://github.com/rockchip-linux/rkdeveloptool/blob/master/RKImage.h)
and the conventional RKAF directory layout is described by
[`rkunpack.c`](https://github.com/neo-technologies/rkflashtool/blob/master/rkunpack.c).
Payload extraction uses fixed temporary filenames rather than archive paths.
