//! Lectura (solo lectura) de discos, particiones y volúmenes de Windows.
//!
//! De momento se apoya en los cmdlets de almacenamiento de PowerShell, que
//! funcionan sin permisos de administrador. Más adelante se puede sustituir por
//! llamadas nativas (IOCTL_DISK_GET_DRIVE_LAYOUT_EX) sin cambiar el resto.

use serde::Deserialize;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIB: u64 = 1024 * 1024;
/// Huecos menores que esto no se muestran como "No asignado" (alineación, tablas GPT...).
const GAP_MIN: u64 = 8 * MIB;
const SCAN_SCRIPT: &str = include_str!("scan.ps1");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

impl Item {
    pub fn used(&self) -> Option<u64> {
        self.free.map(|f| self.size.saturating_sub(f))
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub number: u32,
    pub name: String,
    pub size: u64,
    /// "GPT", "MBR" o "RAW" (sin inicializar).
    pub style: String,
    pub bus: String,
    /// Número de serie del dispositivo; vacío si Windows no lo informa. Sirve para reconocer
    /// el disco antes de escribir en él (el número de disco puede cambiar al reiniciar).
    pub serial: String,
    pub is_system: bool,
    pub offline: bool,
    pub read_only: bool,
    /// Estado que informa Windows ("Healthy", "Warning"...). Vacío si no se pudo leer.
    pub health: String,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Default)]
pub struct Scan {
    pub elevated: bool,
    pub sys_drive: Option<char>,
    pub exe_drive: Option<char>,
    pub used_letters: Vec<char>,
    /// Nombre del sistema operativo, p. ej. "Microsoft Windows 11 Pro, 64 bits". Vacío si no se pudo leer.
    pub os_name: String,
    pub disks: Vec<Disk>,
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

/// Ejecuta un script de PowerShell. Los datos variables se pasan SIEMPRE por
/// variables de entorno (`env`), nunca concatenados en el script, para que no
/// pueda haber inyección de comandos.
///
/// Un script falla solo si lanza una excepción (con `Stop` cualquier error sin silenciar lo es). El
/// `exit 0` final evita que un error silenciado en la última orden (`-ErrorAction SilentlyContinue`)
/// haga salir a PowerShell con código 1 sin ningún mensaje.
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

// ---------------------------------------------------------------- JSON crudo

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

// ---------------------------------------------------------------- construcción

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
    }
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

            let mut items: Vec<Item> = all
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
                            Kind::Efi => "FAT32".into(), // la especificación UEFI obliga a FAT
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
                    }
                })
                .collect();
            items.sort_by_key(|i| i.offset);

            // Espacio sin asignar entre particiones y al final del disco.
            let mut with_gaps = Vec::with_capacity(items.len() + 2);
            let mut cursor = MIB;
            for it in items {
                if it.offset > cursor + GAP_MIN {
                    with_gaps.push(unallocated(cursor, it.offset - cursor));
                }
                cursor = cursor.max(it.offset + it.size);
                with_gaps.push(it);
            }
            if d.size > cursor + GAP_MIN {
                with_gaps.push(unallocated(cursor, d.size - cursor));
            }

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
                items: with_gaps,
            }
        })
        .collect();
    disks.sort_by_key(|d| d.number);

    let os_name = raw
        .os
        .map(|o| {
            let caption = o.caption.unwrap_or_default();
            let arch = o.architecture.unwrap_or_default();
            // El título trae a veces un prefijo con espacios; se limpia y se une con la arquitectura.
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

/// Tamaño legible con coma decimal y sin ceros sobrantes: "285,94 GB", "300 GB", "200 MB".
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
    use super::{fmt_bytes, run_powershell};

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
        // Fallo real: una última orden que no encuentra nada y tiene el error silenciado dejaba
        // salir a PowerShell con código 1 y sin mensaje.
        let ok = run_powershell("Get-Item 'Z:\\no-existe-pm-prueba' -ErrorAction SilentlyContinue", &[]);
        assert_eq!(ok, Ok(String::new()));
        // Un error sin silenciar sí falla, con su mensaje.
        let err = run_powershell("Get-Item 'Z:\\no-existe-pm-prueba'", &[]).unwrap_err();
        assert!(!err.is_empty() && !err.starts_with("PowerShell terminó"), "{err}");
        assert!(run_powershell("throw 'se acabó'", &[]).unwrap_err().contains("se acabó"));
        // Los valores llegan por el entorno y la salida vuelve en UTF-8.
        let out = run_powershell("$env:PM_X", &[("PM_X", "Año «1»".to_string())]).unwrap();
        assert_eq!(out.trim(), "Año «1»");
    }
}
