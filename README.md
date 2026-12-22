# Partition Mann

A personal-use disk partition manager for Windows, written in Rust with a [Slint](https://slint.dev) interface.

> **Use at your own risk.** This is a hobby project. It reads your real disks and, when you apply
> queued changes, writes to them (create, format and delete partitions, change a label or a drive letter).
> Back up your data first. There is no warranty of any kind. The project is independent and is
> not affiliated with, or endorsed by, any commercial partition-management software.

![Main window](docs/images/main-window.png)

## Download

Ready-to-run Windows builds are on the [Releases page](https://github.com/vollmann-ariel/Partition-Mann-Rust-Partition-Tool/releases/latest):
download the zip, extract it and run `partition_mann.exe`. Each release is built by GitHub Actions from the
tagged source, and its notes list the SHA-256 of the zip. The executable is not code-signed, so Windows
SmartScreen may warn about it (More info, then Run anyway). Without administrator rights the app opens in
read-only mode; start it with `--simulate` to check every operation without writing anything.

## What works today

| Area | Status |
| --- | --- |
| Disk and partition map, per-partition details, health and Windows 11 readiness summary, BitLocker padlock (closed: protected or locked; open: encrypted, or partly, with the protection off); double-clicking a partition that has a drive letter opens it in the file explorer | Real (read-only) |
| **Partition disk / Create partition** (the same dialog, which opens with two partitions or with one; size, free space before and after, primary or logical layout, file system, label, drive letter, cluster size, MBR or GPT for an empty or uninitialized disk) | Real (primary partitions only; logical partitions are shown in the planner but refused when applying) |
| **Format**, **change label**, **change drive letter**, **delete partition**, **delete all** (queues one delete per partition of the chosen disk; it is refused as a whole if any of them cannot be deleted) | Real (deleting is refused for the disk that holds Windows, for system / boot partitions, for the Windows drive and for the drive the app runs from; deleting a logical partition of an MBR disk also removes the extended partition that held it once it is empty) |
| **Initialize to GPT / MBR** (switches the partition table of a disk that has no partitions to the other style; the item is dimmed, with the reason, for any disk that has partitions, is not initialized or holds Windows) | Real |
| **Stacked changes**: everything you queue is drawn on the disk map right away (pending partitions are marked in amber), and the next change is planned on that result, so you can create, label, format, re-letter and delete one on top of the other and apply the whole list in one go | Real |
| Resize / move, merge, clean disk, clone / migrate, convert MBR ⇄ GPT keeping the data, recover partition, rescue media, built-in tools | Not implemented: their entries in the side menu (and the matching shortcuts on the home page) are greyed out and cannot be opened |

The interface language is Spanish.

While it is open the app re-reads the disks every 15 seconds (read-only) and shows a notice with an
"Actualizar" button when their layout changed outside it (a partition created, deleted, relabelled,
re-lettered, a disk added or removed). It never refreshes on its own, so a plan in progress is not lost.

![Split disk dialog](docs/images/split-disk.png)

## Known limitations

- The interface is Spanish only (texts and the `FORMATEAR` / `BORRAR` confirmation words are fixed in the code),
  and sizes are shown with a decimal comma. Reading disks and writing changes do not depend on the
  Windows display language or regional settings, but this has only been run on Windows 11 in
  Spanish. The confirmation word has to be typed with Latin letters.
- Only primary partitions can be created. Logical partitions in an MBR layout are refused when applying,
  and the free space inside an extended partition is not offered for new partitions.
- Deleting is not offered on the disk that holds Windows at all, not even for its data partitions.
- Applying stops at the first operation that fails; the ones after it are not run and the queue is
  emptied, so what is left has to be queued again.
- The partition style (MBR / GPT) can only be changed on a disk with no partitions, either with
  "Initialize to GPT / MBR" or when creating the first partition. When an empty disk
  is converted to GPT, Windows adds a 16 MB reserved partition at the start, so the planner keeps the
  first 16 MiB free on an empty disk that is not GPT yet only when the new table is going to be GPT (an
  empty MBR disk that stays MBR gets the whole space).
- The path that initializes a brand-new, uninitialized disk has not been exercised on real hardware:
  the machine used for development re-initializes a cleared disk by itself within seconds.
- Needs Windows 10 or 11 (Windows PowerShell 5.1 and the Storage module).

## Safety model

The app is deliberately conservative, because a mistake here destroys data.

- **Nothing is written when you click.** Every change goes into a queue (the toolbar shows
  "Aplicar (n)") and only changes the preview drawn on the map. Applying asks you to type a
  confirmation word for anything that erases data: `FORMATEAR` when the queue formats or creates,
  `BORRAR` when it deletes a partition.
- **Protected targets.** Offline or read-only disks are refused for every operation. Creating or
  deleting partitions is also refused on the disk that holds Windows. Formatting, relabeling,
  re-lettering and deleting are refused on boot/system partitions, on the Windows drive and on the
  drive the app itself is running from. Creating partitions only ever uses unallocated space.
- **Checked twice before writing.** First the whole queue is checked, in order, against the state
  each operation will find (an operation may point at a partition that an earlier one creates).
  Then each operation is checked again against a fresh scan of the machine right before it runs:
  disk name, serial number and size; the partition's start, size, drive letter and type; that the
  target space is still free and the drive letters are still available. If anything does not fit,
  nothing is written (first check) or the queue stops there (second check).
- **Verified afterwards.** After running, the disks are scanned again and the result is compared
  with what was asked. Windows sometimes ignores a value without an error (for example, an exFAT
  label longer than 11 characters ends up empty), and that is reported as a failure.
- **No wiping.** The app never cleans a disk. `Remove-Partition` appears in exactly one script, which
  repeats the disk and partition checks on its own account and removes one partition found by its
  position, size and letter. Unit tests fail if any other script contains `Clear-Disk`,
  `Remove-Partition`, `diskpart`, etc.
- **No injection.** Values typed by the user travel in environment variables, never inside the
  PowerShell text.
- **Keyboard in dialogs.** Escape cancels any dialog. Enter adds the operation to the queue (label and
  format: from the text field; delete, delete all, initialize and drive letter: anywhere in the dialog);
  in the drive-letter dialog, typing a letter picks it if it is free. In the confirmation dialog Enter
  applies only once the confirmation word has been typed in full. The split / create dialog is unchanged.
- **Simulation mode.** `--simulate` runs the whole flow, including the checks against the real
  disks, but writes nothing.

Changing disks requires running as administrator. Without it the app opens in read-only mode and
offers a "restart as administrator" button. If operations are already queued when you press it, they
come along: the old window writes the queue to a file in `%TEMP%` (random name, valid for ten minutes) and
starts the new one with `--cola <file>`, which reads it and deletes it. The operations are checked against
the disks as they are by then (any that no longer fit are dropped with a notice) and are never applied by
themselves: you still review the list, press Apply and type the confirmation word. If the prompt is
refused, the old window stays open with its queue; if the file cannot be read, the new window starts with an
empty queue and says why.

## How it talks to Windows

Plain Windows PowerShell 5.1 storage cmdlets (`Get-Disk`, `Get-Partition`, `Get-Volume`,
`Initialize-Disk`, `Set-Disk`, `New-Partition`, `Format-Volume`, `Set-Volume`, `Set-Partition`,
`Remove-Partition`),
started with `-EncodedCommand`. There are no third-party drivers or native disk code.

## Build and run

Requirements: Windows 10 or 11, Rust 1.85 or newer (edition 2024) and the MSVC build tools.

```powershell
cargo run --release                   # read-only unless started as administrator
cargo run --release -- --simulate     # checks everything against real disks, writes nothing
```

The release binary is `target\release\partition_mann.exe`. The window has a fixed size and no system title bar: it has its own minimise and close buttons and is moved by dragging its top strip.

## Tests

```powershell
cargo test
```

The regular suite covers the planner, the validation rules and the verification of every operation.
A few tests start PowerShell but none touches a disk.

There are also six tests that **write to a real disk**. They are ignored by default and refuse to
start unless you point them at a disk identified by number, model name and serial number, and run
them elevated.

- `real_disk_stacked_changes_and_delete` works inside one free gap of a GPT disk, which may hold other
  partitions (they are never targeted, and the test fails if they changed). It queues changes the way
  the window does, each one planned on the preview of the previous ones (create three partitions,
  relabel one, change another one's letter, reformat, delete one in the middle, create again in the
  space that frees up with the letter that frees up, delete one without a letter), applies the whole
  queue with the same function as the Apply button, compares what the preview predicted with what
  Windows left, deletes what it created and checks that the disk is as it was.
- `real_disk_delete_named_partition` deletes one partition you name (by start position and drive
  letter, through the same function as the Apply button), and only if it is the only partition on the
  disk.
- `real_disk_delete_logical_partitions` and `real_disk_delete_named_logical_partitions` delete logical
  partitions of an MBR disk through the same function as the Apply button, and check that the extended
  partition stays while it holds one and goes with the last. The first needs an *empty* disk and builds
  its own layout; the second only deletes the logical partitions you name.
- `real_disk_initialize_empty_disk` needs an *empty* initialized disk: it switches the table to the other
  style and back through the same function as the Apply button, comparing each step with the preview,
  and leaves the disk empty with its original style.
- `real_disk_create_format_and_cleanup` needs an *empty* disk. It creates partitions with three file
  systems (NTFS, FAT32 and exFAT, with and without a drive letter), changes label, letter and file
  system on them, converts the empty disk to MBR and back to GPT while creating partitions, and then
  removes only what it created (including the reserved partition Windows adds when converting to
  GPT), leaving the disk as it found it.

```powershell
$env:PM_REAL_DISK        = '<disk number>'
$env:PM_REAL_DISK_NAME   = '<model name exactly as Get-Disk shows it>'
$env:PM_REAL_DISK_SERIAL = '<serial number exactly as Get-Disk shows it>'
cargo test real_disk -- --ignored --nocapture --test-threads=1
```

Only run them on a disk whose free space you do not mind losing.

## Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | Application state, wiring between the interface and the logic |
| `src/disks.rs`, `src/scan.ps1` | Reads disks, partitions and volumes; runs PowerShell |
| `src/plan.rs` | Model of the split / create dialog: layout, limits, validation |
| `src/ops.rs` | Real operations (create, format, label, letter, delete) with their guards and post-checks |
| `src/preview.rs` | Projects the queue onto a copy of the scan: what the disks will look like once it has run |
| `src/apply.rs` | Applies the queue (whole-queue check, then one operation at a time); shared by the Apply button and the real-disk test |
| `src/handoff.rs` | Hands the queue to the copy that restarts as administrator (temp file, checked on reading) |
| `src/diag.rs` | Read-only diagnostics shown on the home page |
| `src/real_disk_test.rs` | The ignored real-disk tests |
| `ui/*.slint` | Interface; `ui/icons/*.svg` are original icons |
| `docs/` | Screenshots (`docs/images`) and notes for the coding-agent workflow used in this repository |

## License

Licensed under the [GNU General Public License v3.0](LICENSE) (`GPL-3.0-only`). The interface is
built with [Slint](https://slint.dev), used under its GPL-3.0 option.
