# Partition Mann

A personal-use disk partition manager for Windows, written in Rust with a [Slint](https://slint.dev) interface.

> **Use at your own risk.** This is a hobby project. It reads your real disks and, when you apply
> queued changes, writes to them (create partitions, format, change a label or a drive letter).
> Back up your data first. There is no warranty of any kind. The project is independent and is
> not affiliated with, or endorsed by, any commercial partition-management software.

![Main window](docs/images/main-window.png)

## What works today

| Area | Status |
| --- | --- |
| Disk and partition map, per-partition details, health and Windows 11 readiness summary | Real (read-only) |
| **Split disk / Create partition** (size, free space before and after, primary or logical layout, file system, label, drive letter, cluster size, MBR or GPT for an empty or uninitialized disk) | Real (primary partitions only; logical partitions are shown in the planner but refused when applying) |
| **Format**, **change label**, **change drive letter** | Real |
| Resize / move, merge, delete, clean disk, clone / migrate, convert MBR ⇄ GPT, recover partition, rescue media, built-in tools | Interface only: shown disabled with a "not implemented" note |

The interface language is Spanish.

![Split disk dialog](docs/images/split-disk.png)

## Known limitations

- The interface is Spanish only (texts and the `FORMATEAR` confirmation word are fixed in the code),
  and sizes are shown with a decimal comma. Reading disks and writing changes do not depend on the
  Windows display language or regional settings, but this has only been run on Windows 11 in
  Spanish. The confirmation word has to be typed with Latin letters.
- Only primary partitions can be created. Logical partitions in an MBR layout are refused when applying.
- The partition style (MBR / GPT) can only be changed on a disk with no partitions. When an empty disk
  is converted to GPT, Windows adds a 16 MB reserved partition at the start, so the planner keeps the
  first 16 MiB free on empty disks that are not GPT yet.
- The path that initializes a brand-new, uninitialized disk has not been exercised on real hardware:
  the machine used for development re-initializes a cleared disk by itself within seconds.
- Needs Windows 10 or 11 (Windows PowerShell 5.1 and the Storage module).

## Safety model

The app is deliberately conservative, because a mistake here destroys data.

- **Nothing is written when you click.** Every change goes into a queue (the toolbar shows
  "Aplicar (n)"). Applying asks you to type a confirmation word (`FORMATEAR`) for anything that
  erases data.
- **Protected targets.** The disk that holds Windows and offline or read-only disks are refused
  for every operation. Formatting, relabeling or re-lettering is also refused on boot/system
  volumes and on the drive the app itself is running from. Creating partitions only ever uses
  unallocated space.
- **Re-verified right before writing.** Each queued operation is checked again against a fresh scan
  of the machine: disk name, serial number and size; partition number, size and drive letter; that
  the target space is still free and the drive letters are still available. If anything changed,
  nothing is applied.
- **Verified afterwards.** After running, the disks are scanned again and the result is compared
  with what was asked. Windows sometimes ignores a value without an error (for example, an exFAT
  label longer than 11 characters ends up empty), and that is reported as a failure.
- **No destructive commands in the app.** It never deletes a partition and never wipes a disk. A
  unit test fails if the creation script contains `Clear-Disk`, `Remove-Partition`, `diskpart`, etc.
- **No injection.** Values typed by the user travel in environment variables, never inside the
  PowerShell text.
- **Simulation mode.** `--simulate` runs the whole flow, including the checks against the real
  disks, but writes nothing.

Changing disks requires running as administrator. Without it the app opens in read-only mode and
offers a "restart as administrator" button.

## How it talks to Windows

Plain Windows PowerShell 5.1 storage cmdlets (`Get-Disk`, `Get-Partition`, `Get-Volume`,
`Initialize-Disk`, `Set-Disk`, `New-Partition`, `Format-Volume`, `Set-Volume`, `Set-Partition`),
started with `-EncodedCommand`. There are no third-party drivers or native disk code.

## Build and run

Requirements: Windows 10 or 11, Rust 1.85 or newer (edition 2024) and the MSVC build tools.

```powershell
cargo run --release                   # read-only unless started as administrator
cargo run --release -- --simulate     # checks everything against real disks, writes nothing
```

The release binary is `target\release\partition_mann.exe`. The window has a fixed size.

## Tests

```powershell
cargo test
```

The regular suite covers the planner, the validation rules and the verification of every operation.
A few tests start PowerShell but none touches a disk.

There is also one test that **writes to a real disk**. It is ignored by default and refuses to
start unless you point it at an *empty* disk, identified by number, model name and serial number,
and run it elevated. It creates partitions with three file systems (NTFS, FAT32 and exFAT, with and
without a drive letter), changes label, letter and file system on them, converts the empty disk to
MBR and back to GPT while creating partitions, and then removes only what it created (including the
reserved partition Windows adds when converting to GPT), leaving the disk as it found it.

```powershell
$env:PM_REAL_DISK        = '<disk number>'
$env:PM_REAL_DISK_NAME   = '<model name exactly as Get-Disk shows it>'
$env:PM_REAL_DISK_SERIAL = '<serial number exactly as Get-Disk shows it>'
cargo test real_disk -- --ignored --nocapture --test-threads=1
```

Only run it on a disk with nothing you care about.

## Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | Application state, wiring between the interface and the logic |
| `src/disks.rs`, `src/scan.ps1` | Reads disks, partitions and volumes; runs PowerShell |
| `src/plan.rs` | Model of the split / create dialog: layout, limits, validation |
| `src/ops.rs` | Real operations with their guards and post-checks |
| `src/diag.rs` | Read-only diagnostics shown on the home page |
| `src/real_disk_test.rs` | The ignored real-disk test |
| `ui/*.slint` | Interface; `ui/icons/*.svg` are original icons |
| `docs/` | Screenshots (`docs/images`) and notes for the coding-agent workflow used in this repository |

## License

See [LICENSE](LICENSE). The interface is built with [Slint](https://slint.dev), which is available
under its own terms (GPL-3.0, a royalty-free license, or a commercial one); check that they fit how
you intend to use or distribute this project.
