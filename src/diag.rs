//! Status summary for the welcome screen and the clean-up screen.
//!
//! Everything is computed from what the disk scan already read: it runs nothing else
//! and writes to no disk.

use crate::disks::{fmt_bytes, Disk, Kind, Scan};

/// Below this fraction of free space, a warning is shown for the system drive.
const LOW_SPACE: f64 = 0.15;

/// One diagnostic check: `ok == false` counts as an alert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub ok: bool,
    pub title: String,
    pub detail: String,
}

fn check(ok: bool, title: &str, detail: impl Into<String>) -> Check {
    Check { ok, title: title.into(), detail: detail.into() }
}

/// Space on the drive where Windows is installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysDrive {
    pub letter: char,
    pub total: u64,
    pub free: u64,
}

impl SysDrive {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }

    /// Free fraction between 0 and 1.
    pub fn free_frac(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.free as f64 / self.total as f64).clamp(0.0, 1.0)
        }
    }
}

pub fn sys_drive(scan: &Scan) -> Option<SysDrive> {
    let letter = scan.sys_drive?;
    let it = scan.disks.iter().flat_map(|d| &d.items).find(|i| i.letter == Some(letter))?;
    Some(SysDrive { letter, total: it.size, free: it.free? })
}

fn system_disk(scan: &Scan) -> Option<&Disk> {
    scan.disks.iter().find(|d| d.is_system)
}

fn is_empty_disk(d: &Disk) -> bool {
    !d.items.is_empty() && d.items.iter().all(|i| i.kind == Kind::Unallocated)
}

/// The six checks of the welcome screen, always in the same order.
pub fn checks(scan: &Scan) -> Vec<Check> {
    let mut out = Vec::with_capacity(6);

    out.push(if scan.elevated {
        check(true, "Permisos de administrador", "La aplicación puede aplicar cambios en los discos.")
    } else {
        check(
            false,
            "Permisos de administrador",
            "Modo de solo lectura: para aplicar cambios hay que reiniciar la aplicación como administrador.",
        )
    });

    out.push(match system_disk(scan) {
        Some(d) if d.style.eq_ignore_ascii_case("GPT") => check(
            true,
            "Disco del sistema en GPT",
            format!("El disco {} usa GPT, el estilo que pide Windows 11 para arrancar en modo UEFI.", d.number),
        ),
        Some(d) => check(
            false,
            "Disco del sistema en GPT",
            format!("El disco {} usa {}. Windows 11 necesita GPT con arranque UEFI.", d.number, d.style),
        ),
        None => check(false, "Disco del sistema en GPT", "No se pudo identificar el disco donde está Windows."),
    });

    let sick: Vec<String> = scan
        .disks
        .iter()
        .filter(|d| !d.health.is_empty() && !d.health.eq_ignore_ascii_case("Healthy"))
        .map(|d| format!("Disco {}: {}", d.number, d.health))
        .collect();
    out.push(if sick.is_empty() {
        check(true, "Estado de los discos", "Todos los discos informan un estado correcto.")
    } else {
        check(false, "Estado de los discos", format!("Windows avisa de un problema. {}.", sick.join("; ")))
    });

    out.push(match sys_drive(scan) {
        Some(s) => {
            let pct = (s.free_frac() * 100.0).round();
            let detail = format!("Quedan {} libres de {} ({pct} %).", fmt_bytes(s.free), fmt_bytes(s.total));
            if s.free_frac() >= LOW_SPACE {
                check(true, "Espacio en la unidad del sistema", detail)
            } else {
                check(false, "Espacio en la unidad del sistema", format!("{detail} Conviene liberar espacio."))
            }
        }
        None => check(false, "Espacio en la unidad del sistema", "No se pudo leer el espacio de la unidad del sistema."),
    });

    let has_recovery = system_disk(scan).is_some_and(|d| d.items.iter().any(|i| i.kind == Kind::Recovery));
    out.push(if has_recovery {
        check(true, "Partición de recuperación", "El disco del sistema tiene una partición de recuperación.")
    } else {
        check(false, "Partición de recuperación", "El disco del sistema no tiene partición de recuperación.")
    });

    let empty: Vec<String> = scan
        .disks
        .iter()
        .filter(|d| is_empty_disk(d))
        .map(|d| format!("Disco {}: {} sin asignar", d.number, fmt_bytes(d.size)))
        .collect();
    out.push(if empty.is_empty() {
        check(true, "Discos sin particionar", "Todos los discos tienen particiones.")
    } else {
        check(false, "Discos sin particionar", format!("{}. Puedes crear particiones desde el gestor.", empty.join("; ")))
    });

    out
}

pub fn alerts(list: &[Check]) -> usize {
    list.iter().filter(|c| !c.ok).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::Item;

    fn item(kind: Kind, letter: Option<char>, size: u64, free: Option<u64>) -> Item {
        Item {
            number: Some(1),
            offset: 1 << 20,
            size,
            letter,
            label: String::new(),
            fs: "NTFS".into(),
            free,
            kind,
            is_boot: false,
            is_system: false,
            is_active: false,
            is_hidden: false,
            bitlocker: None,
        }
    }

    fn disk(number: u32, style: &str, is_system: bool, items: Vec<Item>) -> Disk {
        Disk {
            number,
            name: "Test".into(),
            size: 1 << 40,
            style: style.into(),
            bus: "SATA".into(),
            serial: "SN-TEST".into(),
            is_system,
            offline: false,
            read_only: false,
            health: "Healthy".into(),
            items,
            extended: None,
        }
    }

    /// A healthy machine: GPT system disk with recovery, and a C: drive with plenty of free space.
    fn healthy() -> Scan {
        let sys = disk(
            0,
            "GPT",
            true,
            vec![
                item(Kind::Efi, None, 200 << 20, None),
                item(Kind::Data, Some('C'), 900 << 30, Some(600 << 30)),
                item(Kind::Recovery, None, 1 << 30, None),
            ],
        );
        Scan { elevated: true, sys_drive: Some('C'), disks: vec![sys], ..Default::default() }
    }

    fn failing(list: &[Check]) -> Vec<&str> {
        list.iter().filter(|c| !c.ok).map(|c| c.title.as_str()).collect()
    }

    #[test]
    fn healthy_machine_has_no_alerts() {
        let list = checks(&healthy());
        assert_eq!(list.len(), 6);
        assert_eq!(alerts(&list), 0, "alertas inesperadas: {:?}", failing(&list));
    }

    #[test]
    fn read_only_mode_is_an_alert() {
        let mut s = healthy();
        s.elevated = false;
        assert_eq!(failing(&checks(&s)), ["Permisos de administrador"]);
    }

    #[test]
    fn mbr_system_disk_is_an_alert() {
        let mut s = healthy();
        s.disks[0].style = "MBR".into();
        assert_eq!(failing(&checks(&s)), ["Disco del sistema en GPT"]);
    }

    #[test]
    fn unhealthy_disk_is_reported_by_number() {
        let mut s = healthy();
        s.disks[0].health = "Warning".into();
        let list = checks(&s);
        assert_eq!(failing(&list), ["Estado de los discos"]);
        assert!(list[2].detail.contains("Disco 0: Warning"));
    }

    #[test]
    fn unknown_health_is_not_an_alert() {
        let mut s = healthy();
        s.disks[0].health = String::new();
        assert_eq!(alerts(&checks(&s)), 0);
    }

    #[test]
    fn low_space_on_system_drive_is_an_alert() {
        let mut s = healthy();
        s.disks[0].items[1].free = Some(50 << 30); // 5.5 % free
        assert_eq!(failing(&checks(&s)), ["Espacio en la unidad del sistema"]);
    }

    #[test]
    fn missing_recovery_partition_is_an_alert() {
        let mut s = healthy();
        s.disks[0].items.retain(|i| i.kind != Kind::Recovery);
        assert_eq!(failing(&checks(&s)), ["Partición de recuperación"]);
    }

    #[test]
    fn disk_with_only_free_space_is_an_alert() {
        let mut s = healthy();
        s.disks.push(disk(1, "GPT", false, vec![item(Kind::Unallocated, None, 400 << 30, None)]));
        let list = checks(&s);
        assert_eq!(failing(&list), ["Discos sin particionar"]);
        assert!(list[5].detail.contains("Disco 1"));
    }

    #[test]
    fn no_system_disk_is_reported_not_crashing() {
        let mut s = healthy();
        s.disks[0].is_system = false;
        let bad = failing(&checks(&s)).join("|");
        assert!(bad.contains("Disco del sistema en GPT"));
        assert!(bad.contains("Partición de recuperación"));
    }

    #[test]
    fn sys_drive_reports_space() {
        let d = sys_drive(&healthy()).expect("there is a system drive");
        assert_eq!(d.letter, 'C');
        assert_eq!(d.used(), 300 << 30);
        assert!((d.free_frac() - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn sys_drive_is_none_without_free_space_data() {
        let mut s = healthy();
        s.disks[0].items[1].free = None;
        assert_eq!(sys_drive(&s), None);
        assert!(failing(&checks(&s)).contains(&"Espacio en la unidad del sistema"));
    }
}
