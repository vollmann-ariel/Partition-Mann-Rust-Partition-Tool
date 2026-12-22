//! Reads (read-only) Windows disks, partitions and volumes.
//!
//! For now it relies on the PowerShell storage cmdlets, which work without
//! administrator rights. Later it can be replaced by native calls
//! (IOCTL_DISK_GET_DRIVE_LAYOUT_EX) without changing the rest.

use serde::Deserialize;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIB: u64 = 1024 * 1024;
/// Gaps smaller than this are not shown as "No asignado" (unallocated): alignment, GPT tables...
const GAP_MIN: u64 = 8 * MIB;
const SCAN_SCRIPT: &str = include_str!("scan.ps1");

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Data,
    Primary,
    Logical,
    Efi,
    Msr,
    Recovery,
    Unallocated,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub number: Option<u32>,
    pub offset: u64,
    pub size: u64,
    pub letter: Option<char>,
    pub label: String,
    pub fs: String,
    pub free: Option<u64>,
    pub kind: Kind,
    pub is_boot: bool,
    pub is_system: bool,
    pub is_active: bool,
    pub is_hidden: bool,
    /// BitLocker, for partitions with a drive letter: `None` if the volume is not encrypted, `Some(true)` if it is
    /// protected (closed padlock) and `Some(false)` if it is encrypted, or partly, but the protection is off
    /// (suspended, or being encrypted or decrypted: open padlock).
    pub bitlocker: Option<bool>,
}

impl Item {
    pub fn used(&self) -> Option<u64> {
        self.free.map(|f| self.size.saturating_sub(f))
    }

    /// Short name as the partition list shows it: "D: Backup(NTFS)", "(EFI)", "(Sin asignar)".
    pub fn title(&self) -> String {
        match (self.kind, self.letter) {
            (Kind::Unallocated, _) => "(Sin asignar)".into(),
            (_, Some(l)) => format!("{l}: {}({})", self.label, self.fs),
            (Kind::Efi, None) => "(EFI)".into(),
            (Kind::Msr, None) => "(Reservada)".into(),
            (Kind::Recovery, None) => "(Recuperación)".into(),
            (_, None) => format!("*: ({})", self.fs),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub number: u32,
    pub name: String,
    pub size: u64,
    /// "GPT", "MBR" or "RAW" (uninitialized).
    pub style: String,
    pub bus: String,
    /// Device serial number; empty if Windows does not report it. Used to recognise
    /// the disk before writing to it (the disk number can change after a reboot).
    pub serial: String,
    pub is_system: bool,
    pub offline: bool,
    pub read_only: bool,
    /// Status reported by Windows ("Healthy", "Warning"...). Empty if it could not be read.
    pub health: String,
    pub items: Vec<Item>,
    /// Start and end of the extended partition (MBR) that holds the logical ones. It is not an item of its own:
    /// it is only a container, so the map shows its logical partitions and the free space around them.
    pub extended: Option<(u64, u64)>,
}

#[derive(Clone, Debug, Default)]
pub struct Scan {
    pub elevated: bool,
    pub sys_drive: Option<char>,
    pub exe_drive: Option<char>,
    pub used_letters: Vec<char>,
    /// Operating system name, e.g. "Microsoft Windows 11 Pro, 64 bits". Empty if it could not be read.
    pub os_name: String,
    pub disks: Vec<Disk>,
}

impl Scan {
    /// A text that changes when the layout of the disks changes: disks that appear or go away, partitions
    /// that are created, deleted, resized, relabelled, re-lettered or reformatted, a disk that goes offline.
    /// Free space is left out on purpose: it changes with every file written and is no change of layout.
    pub fn fingerprint(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for d in &self.disks {
            let _ = write!(out, "D{}|{}|{}|{}|{}|{}|{};", d.number, d.name, d.serial, d.size, d.style, d.offline, d.read_only);
            for i in &d.items {
                let _ = write!(
                    out,
                    "P{:?}|{}|{}|{:?}|{}|{}|{:?}|{}{}{}{};",
                    i.number, i.offset, i.size, i.letter, i.label, i.fs, i.kind, i.is_boot, i.is_system, i.is_active, i.is_hidden
                );
                let _ = write!(out, "B{:?};", i.bitlocker);
            }
        }
        out
    }
}

// ---------------------------------------------------------------- PowerShell

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Runs a PowerShell script. Variable data is ALWAYS passed through
/// environment variables (`env`), never concatenated into the script, so that
/// command injection is impossible.
///
/// A script fails only if it throws an exception (with `Stop`, any error that is not silenced is one). The
/// final `exit 0` keeps a silenced error in the last command (`-ErrorAction SilentlyContinue`)
/// from making PowerShell exit with code 1 and no message at all.
pub fn run_powershell(script: &str, env: &[(&str, String)]) -> Result<String, String> {
    let wrapped = format!(
        "$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';\
         [Console]::OutputEncoding=[Text.Encoding]::UTF8;\
         try {{\n{script}\n}} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\n\
         exit 0"
    );
    let utf16: Vec<u8> = wrapped.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand"])
        .arg(base64(&utf16))
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("No se pudo ejecutar PowerShell: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim_start_matches('\u{feff}').to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("PowerShell terminó con error ({})", out.status) } else { err })
    }
}

// ---------------------------------------------------------------- raw JSON

#[derive(Deserialize)]
struct Raw {
    elevated: bool,
    sysdrive: String,
    #[serde(default)]
    os: Option<RawOs>,
    #[serde(default)]
    used: Vec<String>,
    #[serde(default)]
    disks: Vec<RawDisk>,
    #[serde(default)]
    parts: Vec<RawPart>,
    #[serde(default)]
    vols: Vec<RawVol>,
    #[serde(default)]
    bitlocker: Vec<RawBitLocker>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawBitLocker {
    letter: String,
    state: i64,
}

/// `System.Volume.BitLockerProtection`, the shell property Explorer uses for the padlock on a drive. It is
/// undocumented but works without administrator rights. Checked on Windows 11 against `Get-BitLockerVolume`
/// and `manage-bde`: 2 is "no BitLocker" and 4 is "decrypting" (protection off). The others follow what is
/// known of it and were not seen on this machine: 1 on, 3 encrypting, 5 suspended, 6 locked; 0 is "unknown".
/// Returns `None` for no BitLocker, `Some(true)` for protected or locked, `Some(false)` for encrypted
/// (even partly) with the protection off.
fn bitlocker_of(state: i64) -> Option<bool> {
    match state {
        1 | 6 => Some(true),
        3..=5 => Some(false),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawDisk {
    number: u32,
    friendly_name: Option<String>,
    size: u64,
    style: String,
    bus: String,
    serial: Option<String>,
    is_system: bool,
    is_offline: bool,
    is_read_only: bool,
    health: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawOs {
    caption: Option<String>,
    #[serde(rename = "OSArchitecture")]
    architecture: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawPart {
    disk_number: u32,
    partition_number: u32,
    letter: String,
    size: u64,
    offset: u64,
    #[serde(rename = "Type")]
    type_name: String,
    gpt_type: Option<String>,
    mbr_type: Option<u32>,
    is_boot: Option<bool>,
    is_system: Option<bool>,
    is_active: Option<bool>,
    is_hidden: Option<bool>,
    paths: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawVol {
    file_system_label: Option<String>,
    file_system: Option<String>,
    size_remaining: Option<u64>,
    path: Option<String>,
}

// ---------------------------------------------------------------- construction

pub fn scan() -> Result<Scan, String> {
    let json = run_powershell(SCAN_SCRIPT, &[])?;
    let raw: Raw = serde_json::from_str(json.trim())
        .map_err(|e| format!("Respuesta inesperada al leer los discos: {e}"))?;
    Ok(build(raw))
}

fn first_letter(s: &str) -> Option<char> {
    s.chars().next().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase())
}

fn is_extended(p: &RawPart) -> bool {
    matches!(p.mbr_type, Some(0x05 | 0x0F | 0x85)) || p.type_name.to_ascii_lowercase().contains("extended")
}

fn classify(p: &RawPart, gpt: bool, logical: bool) -> Kind {
    if gpt {
        match p.gpt_type.as_deref().map(|g| g.to_ascii_lowercase()).as_deref() {
            Some("{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}") => Kind::Efi,
            Some("{e3c9e316-0b5c-4db8-817d-f92df00215ae}") => Kind::Msr,
            Some("{de94bba4-06d1-4d40-a16a-bfd50179d6ac}") => Kind::Recovery,
            _ => Kind::Data,
        }
    } else if p.type_name.eq_ignore_ascii_case("Recovery") {
        Kind::Recovery
    } else if logical {
        Kind::Logical
    } else {
        Kind::Primary
    }
}

fn unallocated(offset: u64, size: u64) -> Item {
    Item {
        number: None,
        offset,
        size,
        letter: None,
        label: String::new(),
        fs: String::new(),
        free: None,
        kind: Kind::Unallocated,
        is_boot: false,
        is_system: false,
        is_active: false,
        is_hidden: false,
        bitlocker: None,
    }
}

/// Orders the partitions and puts the unallocated gaps between them and at the end of the disk. Reading the
/// disks and previewing the queued changes both use it, so a map drawn from a preview is laid out exactly like
/// one drawn from the disk itself (a queued creation asks for "the gap as the scan showed it").
pub fn with_gaps(mut items: Vec<Item>, disk_size: u64) -> Vec<Item> {
    items.retain(|i| i.kind != Kind::Unallocated);
    items.sort_by_key(|i| i.offset);
    let mut out = Vec::with_capacity(items.len() + 2);
    let mut cursor = MIB;
    for it in items {
        if it.offset > cursor + GAP_MIN {
            out.push(unallocated(cursor, it.offset - cursor));
        }
        cursor = cursor.max(it.offset + it.size);
        out.push(it);
    }
    if disk_size > cursor + GAP_MIN {
        out.push(unallocated(cursor, disk_size - cursor));
    }
    out
}

fn build(raw: Raw) -> Scan {
    let exe_drive = std::env::current_exe().ok().and_then(|p| {
        let s = p.to_string_lossy().replace("\\\\?\\", "");
        let mut it = s.chars();
        match (it.next(), it.next()) {
            (Some(c), Some(':')) => first_letter(&c.to_string()),
            _ => None,
        }
    });

    let mut disks: Vec<Disk> = raw
        .disks
        .iter()
        .map(|d| {
            let gpt = d.style.eq_ignore_ascii_case("GPT");
            let all: Vec<&RawPart> = raw.parts.iter().filter(|p| p.disk_number == d.number).collect();
            let ext = all.iter().find(|p| is_extended(p)).map(|p| (p.offset, p.offset + p.size));

            let items: Vec<Item> = all
                .iter()
                .filter(|p| !is_extended(p))
                .map(|p| {
                    let logical = !gpt && ext.is_some_and(|(s, e)| p.offset >= s && p.offset < e);
                    let kind = classify(p, gpt, logical);
                    let paths = p.paths.as_deref().unwrap_or("");
                    let vol = raw.vols.iter().find(|v| {
                        v.path.as_deref().is_some_and(|vp| !vp.is_empty() && paths.split('|').any(|x| x.eq_ignore_ascii_case(vp)))
                    });
                    let fs = vol
                        .and_then(|v| v.file_system.clone())
                        .filter(|f| !f.is_empty())
                        .unwrap_or_else(|| match kind {
                            Kind::Efi => "FAT32".into(), // the UEFI specification mandates FAT
                            Kind::Msr => "Otro".into(),
                            _ => "-".into(),
                        });
                    Item {
                        number: Some(p.partition_number),
                        offset: p.offset,
                        size: p.size,
                        letter: first_letter(&p.letter),
                        label: vol.and_then(|v| v.file_system_label.clone()).unwrap_or_default(),
                        fs,
                        free: vol.and_then(|v| v.size_remaining),
                        kind,
                        is_boot: p.is_boot.unwrap_or(false),
                        is_system: p.is_system.unwrap_or(false),
                        is_active: p.is_active.unwrap_or(false),
                        is_hidden: p.is_hidden.unwrap_or(false),
                        bitlocker: first_letter(&p.letter)
                            .and_then(|l| raw.bitlocker.iter().find(|b| first_letter(&b.letter) == Some(l)))
                            .and_then(|b| bitlocker_of(b.state)),
                    }
                })
                .collect();
            let items = with_gaps(items, d.size);

            Disk {
                number: d.number,
                name: d.friendly_name.clone().unwrap_or_else(|| "Disco".into()),
                size: d.size,
                style: d.style.clone(),
                bus: d.bus.clone(),
                serial: d.serial.clone().unwrap_or_default().trim().to_string(),
                is_system: d.is_system,
                offline: d.is_offline,
                read_only: d.is_read_only,
                health: d.health.clone().unwrap_or_default(),
                items,
                extended: ext,
            }
        })
        .collect();
    disks.sort_by_key(|d| d.number);

    let os_name = raw
        .os
        .map(|o| {
            let caption = o.caption.unwrap_or_default();
            let arch = o.architecture.unwrap_or_default();
            // The caption sometimes carries a prefix with spaces; it is trimmed and joined with the architecture.
            match (caption.trim(), arch.trim()) {
                ("", a) => a.to_string(),
                (c, "") => c.to_string(),
                (c, a) => format!("{c}, {a}"),
            }
        })
        .unwrap_or_default();

    Scan {
        elevated: raw.elevated,
        sys_drive: first_letter(&raw.sysdrive),
        exe_drive,
        used_letters: raw.used.iter().filter_map(|s| first_letter(s)).collect(),
        os_name,
        disks,
    }
}

/// Readable size with a decimal comma and no trailing zeros: "285,94 GB", "300 GB", "200 MB".
pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    let mut num = format!("{v:.2}");
    if num.contains('.') {
        num = num.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    format!("{} {}", num.replace('.', ","), U[i])
}

#[cfg(test)]
mod tests {
    use super::{fmt_bytes, run_powershell, unallocated, bitlocker_of, with_gaps, Disk, Item, Kind, Scan, MIB};

    fn part(kind: Kind, offset: u64, size: u64) -> Item {
        Item {
            number: Some(1),
            offset,
            size,
            letter: None,
            label: String::new(),
            fs: "NTFS".into(),
            free: None,
            kind,
            is_boot: false,
            is_system: false,
            is_active: false,
            is_hidden: false,
            bitlocker: None,
        }
    }

    fn scan_of(items: Vec<Item>) -> Scan {
        let disk = Disk {
            number: 0,
            name: "Test disk".into(),
            size: 100 * 1024 * MIB,
            style: "GPT".into(),
            bus: "SATA".into(),
            serial: "X".into(),
            is_system: false,
            offline: false,
            read_only: false,
            health: String::new(),
            items,
            extended: None,
        };
        Scan { disks: vec![disk], ..Scan::default() }
    }

    #[test]
    fn bitlocker_states_map_to_the_padlock() {
        assert_eq!([0, 2, 7].map(bitlocker_of), [None, None, None], "unknown, off and anything new: no padlock");
        assert_eq!([1, 6].map(bitlocker_of), [Some(true), Some(true)], "protected or locked");
        assert_eq!([3, 4, 5].map(bitlocker_of), [Some(false); 3], "encrypting, decrypting, suspended");
    }

    #[test]
    fn the_fingerprint_notices_a_bitlocker_change() {
        let base = scan_of(vec![part(Kind::Data, 10 * MIB, 50 * MIB)]);
        let mut locked = base.clone();
        locked.disks[0].items[0].bitlocker = Some(false);
        assert_ne!(base.fingerprint(), locked.fingerprint());
    }

    #[test]
    fn the_fingerprint_notices_layout_changes_but_not_free_space() {
        let base = scan_of(vec![part(Kind::Data, 10 * MIB, 50 * MIB)]);
        let mut fuller = base.clone();
        fuller.disks[0].items[0].free = Some(7 * MIB);
        assert_eq!(base.fingerprint(), fuller.fingerprint(), "file writes are no change of layout");

        let mut lettered = base.clone();
        lettered.disks[0].items[0].letter = Some('X');
        let mut relabelled = base.clone();
        relabelled.disks[0].items[0].label = "New".into();
        let mut resized = base.clone();
        resized.disks[0].items[0].size += MIB;
        let mut offline = base.clone();
        offline.disks[0].offline = true;
        let emptied = scan_of(vec![]);
        for (what, other) in [("letter", lettered), ("label", relabelled), ("size", resized), ("offline", offline), ("deleted", emptied)] {
            assert_ne!(base.fingerprint(), other.fingerprint(), "{what} must be noticed");
        }
        assert_ne!(base.fingerprint(), Scan::default().fingerprint(), "a disk that disappears must be noticed");
    }

    #[test]
    fn gaps_go_between_partitions_and_at_the_end() {
        let disk = 100 * 1024 * MIB;
        // Out of order on purpose, and with a stale gap that must be thrown away.
        let items = vec![
            part(Kind::Data, 30 * 1024 * MIB, 10 * 1024 * MIB),
            unallocated(MIB, 999),
            part(Kind::Data, 10 * 1024 * MIB, 5 * 1024 * MIB),
        ];
        let got: Vec<(Kind, u64, u64)> = with_gaps(items, disk).iter().map(|i| (i.kind, i.offset, i.size)).collect();
        let (g, u) = (1024 * MIB, Kind::Unallocated);
        assert_eq!(
            got,
            [
                (u, MIB, 10 * g - MIB),
                (Kind::Data, 10 * g, 5 * g),
                (u, 15 * g, 15 * g),
                (Kind::Data, 30 * g, 10 * g),
                (u, 40 * g, 60 * g),
            ]
        );
    }

    #[test]
    fn small_gaps_and_the_first_mib_are_not_drawn() {
        let disk = 10 * 1024 * MIB;
        // Starts at 1 MiB (no gap before it), 4 MiB between the two, and 5 MiB left at the end.
        let second = 1025 * MIB + 4 * MIB;
        let items = vec![part(Kind::Data, MIB, 1024 * MIB), part(Kind::Data, second, disk - 5 * MIB - second)];
        let got = with_gaps(items, disk);
        assert!(got.iter().all(|i| i.kind != Kind::Unallocated), "{got:?}");
        // The reserved partition Windows adds on GPT starts before the first MiB: nothing to draw before it either.
        let msr = with_gaps(vec![part(Kind::Msr, 17_408, 16 * MIB - 17_408)], disk);
        assert_eq!((msr[0].kind, msr[1].kind, msr[1].offset), (Kind::Msr, Kind::Unallocated, 16 * MIB));
        // A disk with nothing on it is a single gap from 1 MiB.
        let empty = with_gaps(Vec::new(), disk);
        assert_eq!((empty.len(), empty[0].offset, empty[0].size), (1, MIB, disk - MIB));
    }

    #[test]
    fn titles_follow_the_partition_list() {
        let mut it = part(Kind::Data, MIB, MIB);
        it.letter = Some('D');
        it.label = "Backup".into();
        assert_eq!(it.title(), "D: Backup(NTFS)");
        it.letter = None;
        assert_eq!(it.title(), "*: (NTFS)");
        assert_eq!(part(Kind::Efi, MIB, MIB).title(), "(EFI)");
        assert_eq!(part(Kind::Msr, MIB, MIB).title(), "(Reservada)");
        assert_eq!(part(Kind::Recovery, MIB, MIB).title(), "(Recuperación)");
        assert_eq!(unallocated(MIB, MIB).title(), "(Sin asignar)");
    }

    #[test]
    fn sizes_use_comma_and_trim_zeros() {
        assert_eq!(fmt_bytes(322_122_547_200), "300 GB");
        assert_eq!(fmt_bytes(307_024_003_584), "285,94 GB");
        assert_eq!(fmt_bytes(209_715_200), "200 MB");
        assert_eq!(fmt_bytes(16_777_216), "16 MB");
        assert_eq!(fmt_bytes(0), "0 B");
    }

    #[test]
    fn powershell_failures_come_from_exceptions_not_from_silenced_errors() {
        // Real failure: a last command that finds nothing and has its error silenced used to let
        // PowerShell exit with code 1 and no message.
        let ok = run_powershell("Get-Item 'Z:\\no-existe-pm-prueba' -ErrorAction SilentlyContinue", &[]);
        assert_eq!(ok, Ok(String::new()));
        // An error that is not silenced does fail, with its message.
        let err = run_powershell("Get-Item 'Z:\\no-existe-pm-prueba'", &[]).unwrap_err();
        assert!(!err.is_empty() && !err.starts_with("PowerShell terminó"), "{err}");
        assert!(run_powershell("throw 'se acabó'", &[]).unwrap_err().contains("se acabó"));
        // Values arrive through the environment and the output comes back as UTF-8.
        let out = run_powershell("$env:PM_X", &[("PM_X", "Año «1»".to_string())]).unwrap();
        assert_eq!(out.trim(), "Año «1»");
    }
}
