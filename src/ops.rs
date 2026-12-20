//! Real operations on disks and volumes, with their safeguards.
//!
//! Safety rules:
//! * Formatting, changing a label or a letter: only volumes with a drive letter that are not
//!   system/boot, not the Windows drive, and not the drive this application runs from.
//! * Creating partitions: only inside unallocated space and never on the Windows disk.
//!   No command in this module deletes partitions or cleans a disk.
//! * Each operation is identified against a scan (disk: name, serial and size; partition:
//!   number, size and letter) and checked again against a fresh one right before running it.
//! * The user's values travel through environment variables, never inside the script.
//! * After running, another scan is made to check that Windows left what was asked: there
//!   are values it ignores without raising an error (a label that is too long ends up empty).

use crate::disks::{fmt_bytes, run_powershell, Disk, Item, Kind, Scan};
use crate::plan::{self, Style, MIB};

pub const FS_LIST: [&str; 3] = ["NTFS", "exFAT", "FAT32"];
pub const CONFIRM_WORD: &str = "FORMATEAR";

/// A new partition inside a free gap. The position is absolute (bytes from the start of the disk).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewVolume {
    pub offset: u64,
    pub size: u64,
    pub letter: Option<char>,
    pub label: String,
    pub fs: String,
    /// Bytes per cluster; 0 = Windows decides.
    pub cluster: u32,
}

/// Create one or several partitions, formatted, inside an unallocated gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateSpec {
    /// How the disk is recognised (its number can change): name, serial and size.
    pub disk_name: String,
    pub disk_serial: String,
    pub disk_size: u64,
    /// Table style the disk had when planning ("GPT", "MBR" or "RAW") and the one it must have when creating.
    pub disk_style: String,
    pub style: Style,
    /// The chosen free gap, exactly as it came out of the scan.
    pub gap_offset: u64,
    pub gap_size: u64,
    pub volumes: Vec<NewVolume>,
}

#[derive(Clone, Debug)]
pub enum OpKind {
    Format { fs: String, label: String },
    Label { label: String },
    Letter { new: char },
    Create(CreateSpec),
}

#[derive(Clone, Debug)]
pub struct QueuedOp {
    pub disk: u32,
    /// Partition number; 0 if the operation creates partitions (they do not exist yet).
    pub part: u32,
    pub size: u64,
    /// Current letter of the volume; `'\0'` if the operation creates partitions.
    pub letter: char,
    pub kind: OpKind,
}

impl QueuedOp {
    /// Operation that creates partitions: it points at no existing partition.
    pub fn create(disk: u32, spec: CreateSpec) -> QueuedOp {
        QueuedOp { disk, part: 0, size: spec.gap_size, letter: '\0', kind: OpKind::Create(spec) }
    }

    pub fn describe(&self) -> String {
        match &self.kind {
            OpKind::Format { fs, label } => {
                format!("Formatear {}: como {fs}, etiqueta \"{label}\"", self.letter)
            }
            OpKind::Label { label } => format!("Cambiar etiqueta de {}: a \"{label}\"", self.letter),
            OpKind::Letter { new } => format!("Cambiar letra de {}: a {new}:", self.letter),
            OpKind::Create(spec) => {
                let n = spec.volumes.len();
                let what = if n == 1 { "1 partición".to_string() } else { format!("{n} particiones") };
                let list: Vec<String> = spec
                    .volumes
                    .iter()
                    .map(|v| {
                        let letter = v.letter.map_or_else(|| "sin letra".to_string(), |l| format!("{l}:"));
                        format!("{letter} {} {}", v.fs, fmt_bytes(v.size))
                    })
                    .collect();
                format!("Crear {what} en el disco {} ({}): {}", self.disk, spec.style.name(), list.join(", "))
            }
        }
    }

    /// Requires typing the confirmation word: it formats, and therefore writes over the disk.
    pub fn is_destructive(&self) -> bool {
        matches!(self.kind, OpKind::Format { .. } | OpKind::Create(_))
    }

    /// Does this operation claim the letter `c` for itself?
    fn claims_letter(&self, c: char) -> bool {
        match &self.kind {
            OpKind::Letter { new } => *new == c,
            OpKind::Create(spec) => spec.volumes.iter().any(|v| v.letter == Some(c)),
            _ => false,
        }
    }
}

/// Warning shown when applying the queue, depending on what it contains.
pub fn apply_warning(pending: &[QueuedOp]) -> &'static str {
    if pending.iter().any(|o| matches!(o.kind, OpKind::Format { .. })) {
        "Hay operaciones que borran datos de forma irreversible. Escribe FORMATEAR para confirmar."
    } else if pending.iter().any(|o| matches!(o.kind, OpKind::Create(_))) {
        "Se va a modificar la tabla de particiones del disco y a formatear las particiones nuevas. Escribe FORMATEAR para confirmar."
    } else {
        ""
    }
}

// ---------------------------------------------------------------- safeguards

fn base_check(disk: &Disk, it: &Item) -> Result<char, String> {
    if it.kind == Kind::Unallocated || it.number.is_none() {
        return Err("El espacio no asignado no admite esta operación.".into());
    }
    let Some(letter) = it.letter else {
        return Err("Solo se admiten volúmenes con letra de unidad.".into());
    };
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    Ok(letter)
}

fn protected_check(scan: &Scan, it: &Item, letter: char) -> Result<(), String> {
    if it.is_boot || it.is_system {
        return Err("Es una partición de sistema o de arranque de Windows.".into());
    }
    if Some(letter) == scan.sys_drive {
        return Err("Es la unidad donde está instalado Windows.".into());
    }
    if Some(letter) == scan.exe_drive {
        return Err("Es la unidad desde la que se ejecuta esta aplicación.".into());
    }
    Ok(())
}

pub fn check_format(scan: &Scan, disk: &Disk, it: &Item) -> Result<(), String> {
    let letter = base_check(disk, it)?;
    protected_check(scan, it, letter)?;
    if !matches!(it.kind, Kind::Data | Kind::Primary | Kind::Logical) {
        return Err("Solo se pueden formatear particiones de datos.".into());
    }
    Ok(())
}

pub fn check_label(_scan: &Scan, disk: &Disk, it: &Item) -> Result<(), String> {
    base_check(disk, it).map(|_| ())
}

pub fn check_letter(scan: &Scan, disk: &Disk, it: &Item) -> Result<(), String> {
    let letter = base_check(disk, it)?;
    protected_check(scan, it, letter)
}

/// Can partitions be created on this disk? Never on the Windows one, nor on one that is offline or read-only.
pub fn check_create_disk(scan: &Scan, disk: &Disk) -> Result<(), String> {
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    let holds_windows = disk.is_system
        || disk.items.iter().any(|i| i.is_boot || i.is_system || (i.letter.is_some() && i.letter == scan.sys_drive));
    if holds_windows {
        return Err("Este disco contiene Windows o es de arranque: de momento no se crean particiones en él.".into());
    }
    Ok(())
}

/// Does the new operation clash with what is already in the queue? Two creations on the same disk
/// would overlap, and a letter cannot be reserved twice.
pub fn check_queue(pending: &[QueuedOp], new: &QueuedOp) -> Result<(), String> {
    if let OpKind::Create(spec) = &new.kind {
        if pending.iter().any(|o| o.disk == new.disk && matches!(o.kind, OpKind::Create(_))) {
            return Err("Ya hay una creación de particiones pendiente en este disco: aplícala o deshazla antes.".into());
        }
        for l in spec.volumes.iter().filter_map(|v| v.letter) {
            if pending.iter().any(|o| o.claims_letter(l)) {
                return Err(format!("La letra {l}: ya está reservada por otra operación pendiente."));
            }
        }
    }
    Ok(())
}

/// Free letters that can be assigned (D-Z), minus those already reserved in the queue.
pub fn free_letters(scan: &Scan, pending: &[QueuedOp]) -> Vec<char> {
    ('D'..='Z')
        .filter(|c| !scan.used_letters.contains(c))
        .filter(|c| !pending.iter().any(|o| o.claims_letter(*c)))
        .collect()
}

/// Volume label: FAT32 and exFAT store at most 11 characters and NTFS 32. If it is longer,
/// Windows does not raise an error: it formats and leaves the label empty (checked on a real disk with exFAT).
pub fn validate_label(fs: &str, label: &str) -> Result<(), String> {
    let label = label.trim();
    let max = match fs.to_ascii_uppercase().as_str() {
        "FAT32" | "FAT" | "EXFAT" => 11,
        _ => 32,
    };
    if label.encode_utf16().count() > max {
        return Err(format!("La etiqueta admite como máximo {max} caracteres en {fs}."));
    }
    let fat = matches!(fs.to_ascii_uppercase().as_str(), "FAT32" | "FAT");
    for c in label.chars() {
        let bad = c.is_control() || "\\/:*?\"<>|".contains(c) || (fat && ".,;+=[]^".contains(c));
        if bad {
            return Err(format!("La etiqueta contiene un carácter no permitido: {c}"));
        }
    }
    Ok(())
}

pub fn find(scan: &Scan, disk: u32, part: u32) -> Option<(&Disk, &Item)> {
    let d = scan.disks.iter().find(|d| d.number == disk)?;
    let it = d.items.iter().find(|i| i.number == Some(part))?;
    Some((d, it))
}

impl CreateSpec {
    /// Shape of the plan, without looking at any disk: how many partitions, that they are ordered, do not
    /// overlap, are aligned, and have a valid format, label, cluster size and letters.
    fn check_layout(&self) -> Result<(), String> {
        let bad = |what: &str| Err(format!("Plan de particiones no válido ({what})."));
        if self.volumes.is_empty() || self.volumes.len() > plan::MAX_PARTS {
            return bad("número de particiones");
        }
        let (mut end, mut letters) = (0, Vec::new());
        for v in &self.volumes {
            if v.offset % MIB != 0 || v.size % MIB != 0 || v.size < plan::MIN_PART {
                return bad("posición o tamaño");
            }
            if v.offset < end {
                return bad("particiones solapadas o desordenadas");
            }
            end = v.offset + v.size;
            if !FS_LIST.contains(&v.fs.as_str()) {
                return bad("sistema de archivos");
            }
            validate_label(&v.fs, &v.label)?;
            if v.fs == "FAT32" && !(plan::FAT32_MIN..=plan::FAT32_MAX).contains(&v.size) {
                return bad("tamaño para FAT32");
            }
            if !plan::CLUSTERS.iter().any(|(_, bytes)| *bytes == v.cluster) {
                return bad("tamaño de clúster");
            }
            if let Some(l) = v.letter {
                if !('D'..='Z').contains(&l) || letters.contains(&l) {
                    return bad("letra de unidad");
                }
                letters.push(l);
            }
        }
        Ok(())
    }
}

/// Checks a partition creation against a freshly made scan.
fn verify_create(scan: &Scan, op: &QueuedOp, spec: &CreateSpec) -> Result<(), String> {
    let disk = scan.disks.iter().find(|d| d.number == op.disk).ok_or("El disco ya no existe.")?;
    if disk.name != spec.disk_name
        || disk.serial != spec.disk_serial
        || disk.size != spec.disk_size
        || !disk.style.eq_ignore_ascii_case(&spec.disk_style)
    {
        return Err("El disco cambió desde que se puso en cola (no es el mismo disco o cambió su tabla de particiones).".into());
    }
    check_create_disk(scan, disk)?;
    spec.check_layout()?;

    // All partitions must fit in the usable part of the same free gap.
    let gap = disk
        .items
        .iter()
        .find(|i| i.kind == Kind::Unallocated && i.offset == spec.gap_offset && i.size == spec.gap_size)
        .ok_or("El espacio sin asignar elegido cambió.")?;
    let (start, size) = plan::usable(disk, gap).ok_or("El espacio sin asignar elegido ya no es suficiente.")?;
    let end = spec.volumes.last().map_or(0, |v| v.offset + v.size);
    if spec.volumes.first().is_none_or(|v| v.offset < start) || end > start + size {
        return Err("Las particiones no caben en el espacio sin asignar elegido.".into());
    }
    if let Some(l) = spec.volumes.iter().filter_map(|v| v.letter).find(|l| scan.used_letters.contains(l)) {
        return Err(format!("La letra {l}: ya está en uso."));
    }

    // Changing the table style is only allowed on a disk with no partitions at all.
    if !disk.style.eq_ignore_ascii_case(spec.style.name())
        && !disk.style.eq_ignore_ascii_case("RAW")
        && disk.items.iter().any(|i| i.kind != Kind::Unallocated)
    {
        return Err("El disco ya tiene particiones: no se puede cambiar el estilo de su tabla.".into());
    }
    if spec.style == Style::Mbr && plan::primaries(disk) + spec.volumes.len() > 4 {
        return Err("MBR admite 4 particiones primarias como máximo.".into());
    }
    Ok(())
}

/// Checks a queued operation against a freshly made scan.
pub fn verify(scan: &Scan, op: &QueuedOp) -> Result<(), String> {
    if let OpKind::Create(spec) = &op.kind {
        return verify_create(scan, op, spec);
    }
    let (disk, it) = find(scan, op.disk, op.part).ok_or("La partición ya no existe.")?;
    if it.size != op.size || it.letter != Some(op.letter) {
        return Err("La partición cambió desde que se puso en cola (letra o tamaño distintos).".into());
    }
    match &op.kind {
        OpKind::Format { fs, label } => {
            check_format(scan, disk, it)?;
            if !FS_LIST.contains(&fs.as_str()) {
                return Err("Sistema de archivos no válido.".into());
            }
            validate_label(fs, label)
        }
        OpKind::Label { label } => {
            check_label(scan, disk, it)?;
            validate_label(&it.fs, label)
        }
        OpKind::Letter { new } => {
            check_letter(scan, disk, it)?;
            if !('D'..='Z').contains(new) || scan.used_letters.contains(new) {
                return Err(format!("La letra {new}: no está disponible."));
            }
            Ok(())
        }
        OpKind::Create(_) => Err("Una creación de particiones no apunta a una partición existente.".into()),
    }
}

// ---------------------------------------------------------------- execution

/// Common header: locates the partition and aborts if it is not the expected one.
const FIND_PARTITION: &str = "\
$p = Get-Partition -DiskNumber ([int]$env:PM_DISK) -PartitionNumber ([int]$env:PM_PART)
if (([string]$p.DriveLetter) -ne $env:PM_LETTER -or [uint64]$p.Size -ne [uint64]$env:PM_SIZE) {
    throw 'La partición cambió desde que se puso en cola.'
}
";

/// Creates the partitions and formats them. Checks the disk again before touching it and only uses
/// `Initialize-Disk` or `Set-Disk` (Windows rejects the latter if the disk has partitions),
/// `New-Partition` and `Format-Volume`: no command deletes partitions or cleans the disk.
const CREATE_SCRIPT: &str = "\
$n = [int]$env:PM_DISK
$d = Get-Disk -Number $n
if ($d.FriendlyName -ne $env:PM_NAME -or ([string]$d.SerialNumber).Trim() -ne $env:PM_SERIAL -or [uint64]$d.Size -ne [uint64]$env:PM_DISK_SIZE) {
    throw 'El disco cambió desde que se puso en cola.'
}
if ($d.IsOffline -or $d.IsReadOnly -or $d.IsSystem -or $d.IsBoot) {
    throw 'El disco está sin conexión, es de solo lectura o es el de Windows.'
}
$style = $d.PartitionStyle.ToString()
if ($style -ne $env:PM_DISK_STYLE) { throw 'La tabla de particiones del disco cambió.' }
if ($env:PM_STYLE -ne $style) {
    if ($style -eq 'RAW') {
        Initialize-Disk -Number $n -PartitionStyle $env:PM_STYLE
    } else {
        if (@(Get-Partition -DiskNumber $n -ErrorAction SilentlyContinue).Count -ne 0) {
            throw 'El disco ya tiene particiones: no se puede cambiar el estilo de su tabla.'
        }
        Set-Disk -Number $n -PartitionStyle $env:PM_STYLE
    }
}
$vols = $env:PM_VOLUMES | ConvertFrom-Json
foreach ($v in $vols) {
    $np = @{ DiskNumber = $n; Offset = [uint64]$v.offset; Size = [uint64]$v.size }
    if ($v.letter) { $np.DriveLetter = [char]$v.letter }
    if ($env:PM_STYLE -eq 'MBR') { $np.MbrType = $(if ($v.fs -eq 'FAT32') { 'FAT32' } else { 'IFS' }) }
    $p = New-Partition @np
    $fv = @{ FileSystem = [string]$v.fs; NewFileSystemLabel = [string]$v.label; Confirm = $false }
    if ([int]$v.cluster -gt 0) { $fv.AllocationUnitSize = [int]$v.cluster }
    for ($try = 1; $true; $try++) {
        try { $p | Format-Volume @fv | Out-Null; break }
        catch {
            if ($try -ge 5) { throw }
            Start-Sleep -Seconds 1
            $p = Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber
        }
    }
    'creada la partición {0} ({1})' -f $p.PartitionNumber, $v.fs
}
";

/// Environment variables that `CREATE_SCRIPT` receives.
fn create_env(disk: u32, spec: &CreateSpec) -> Vec<(&'static str, String)> {
    let volumes: Vec<serde_json::Value> = spec
        .volumes
        .iter()
        .map(|v| {
            serde_json::json!({
                "offset": v.offset,
                "size": v.size,
                "letter": v.letter.map(|c| c.to_string()),
                "label": v.label,
                "fs": v.fs,
                "cluster": v.cluster,
            })
        })
        .collect();
    vec![
        ("PM_DISK", disk.to_string()),
        ("PM_NAME", spec.disk_name.clone()),
        ("PM_SERIAL", spec.disk_serial.clone()),
        ("PM_DISK_SIZE", spec.disk_size.to_string()),
        ("PM_DISK_STYLE", spec.disk_style.to_ascii_uppercase()),
        ("PM_STYLE", spec.style.name().to_string()),
        ("PM_VOLUMES", serde_json::Value::Array(volumes).to_string()),
    ]
}

/// Is `found` the label `wanted` as Windows stores it? On FAT it is uppercased.
fn same_label(fs: &str, found: &str, wanted: &str) -> bool {
    if matches!(fs.to_ascii_uppercase().as_str(), "FAT32" | "FAT") {
        found.to_uppercase() == wanted.to_uppercase()
    } else {
        found == wanted
    }
}

/// Checks, with a scan made after running an operation on a partition that already existed,
/// that Windows left what was asked. Sometimes it ignores a value without raising an error (for
/// example, a label that is too long), and that must not be taken as good.
pub fn check_done(scan: &Scan, op: &QueuedOp) -> Result<(), String> {
    let (_, it) = find(scan, op.disk, op.part)
        .ok_or("La partición ya no aparece en el disco después de la operación.")?;
    match &op.kind {
        OpKind::Format { fs, label } => {
            if !it.fs.eq_ignore_ascii_case(fs) {
                return Err(format!("Tras formatear, la partición tiene formato {} en vez de {fs}.", it.fs));
            }
            if !same_label(fs, &it.label, label) {
                return Err(format!("Tras formatear, la etiqueta es «{}» en vez de «{label}».", it.label));
            }
        }
        OpKind::Label { label } => {
            if !same_label(&it.fs, &it.label, label) {
                return Err(format!("La etiqueta quedó en «{}» en vez de «{label}».", it.label));
            }
        }
        OpKind::Letter { new } => {
            if it.letter != Some(*new) {
                return Err(format!("La partición no recibió la letra {new}:."));
            }
        }
        OpKind::Create(_) => {}
    }
    Ok(())
}

/// Checks, with a scan made after creating, that each partition ended up where and as requested.
pub fn check_created(scan: &Scan, disk: u32, spec: &CreateSpec) -> Result<(), String> {
    let d = scan.disks.iter().find(|d| d.number == disk).ok_or("El disco desapareció tras crear las particiones.")?;
    for (i, v) in spec.volumes.iter().enumerate() {
        let n = i + 1;
        let it = d
            .items
            .iter()
            .find(|it| it.number.is_some() && it.offset == v.offset)
            .ok_or_else(|| format!("La partición {n} no aparece en el disco después de crearla."))?;
        if it.size != v.size {
            return Err(format!(
                "La partición {n} se creó con otro tamaño ({} en vez de {}).",
                fmt_bytes(it.size),
                fmt_bytes(v.size)
            ));
        }
        if !it.fs.eq_ignore_ascii_case(&v.fs) {
            return Err(format!("La partición {n} quedó con formato {} en vez de {}.", it.fs, v.fs));
        }
        if !same_label(&v.fs, &it.label, &v.label) {
            return Err(format!("La partición {n} quedó con la etiqueta «{}» en vez de «{}».", it.label, v.label));
        }
        if v.letter.is_some() && it.letter != v.letter {
            return Err(format!("La partición {n} no recibió la letra pedida."));
        }
    }
    Ok(())
}

fn create_volumes(disk: u32, spec: &CreateSpec) -> Result<(), String> {
    run_powershell(CREATE_SCRIPT, &create_env(disk, spec)).map_err(|e| {
        format!("{e}\nPuede que se hayan creado algunas particiones: revisa la lista de discos.")
    })?;
    let after = crate::disks::scan()?;
    check_created(&after, disk, spec)
}

/// Runs the operation. With `dry_run` it touches nothing: it only simulates the wait.
pub fn execute(op: &QueuedOp, dry_run: bool) -> Result<(), String> {
    if dry_run {
        std::thread::sleep(std::time::Duration::from_millis(700));
        return Ok(());
    }
    if let OpKind::Create(spec) = &op.kind {
        return create_volumes(op.disk, spec);
    }
    let mut env: Vec<(&str, String)> = vec![
        ("PM_DISK", op.disk.to_string()),
        ("PM_PART", op.part.to_string()),
        ("PM_SIZE", op.size.to_string()),
        ("PM_LETTER", op.letter.to_string()),
    ];
    let body = match &op.kind {
        OpKind::Format { fs, label } => {
            env.push(("PM_FS", fs.clone()));
            env.push(("PM_LABEL", label.clone()));
            "$p | Format-Volume -FileSystem $env:PM_FS -NewFileSystemLabel ([string]$env:PM_LABEL) -Confirm:$false | Out-Null"
        }
        OpKind::Label { label } => {
            env.push(("PM_LABEL", label.clone()));
            "$p | Get-Volume | Set-Volume -NewFileSystemLabel ([string]$env:PM_LABEL)"
        }
        OpKind::Letter { new } => {
            env.push(("PM_NEW", new.to_string()));
            "$p | Set-Partition -NewDriveLetter $env:PM_NEW"
        }
        OpKind::Create(_) => return Err("Una creación de particiones no apunta a una partición existente.".into()),
    };
    run_powershell(&format!("{FIND_PARTITION}{body}"), &env)?;
    check_done(&crate::disks::scan()?, op)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::GIB;

    fn item(letter: Option<char>, kind: Kind) -> Item {
        Item {
            number: Some(1),
            offset: 1 << 20,
            size: 100 << 20,
            letter,
            label: String::new(),
            fs: "NTFS".into(),
            free: Some(10),
            kind,
            is_boot: false,
            is_system: false,
            is_active: false,
            is_hidden: false,
        }
    }

    fn disk(items: Vec<Item>) -> Disk {
        Disk {
            number: 1,
            name: "Test".into(),
            size: 1 << 40,
            style: "GPT".into(),
            bus: "SATA".into(),
            serial: "SN-TEST".into(),
            is_system: false,
            offline: false,
            read_only: false,
            health: "Healthy".into(),
            items,
        }
    }

    fn scan() -> Scan {
        Scan {
            elevated: true,
            sys_drive: Some('C'),
            exe_drive: Some('D'),
            used_letters: vec!['C', 'D', 'F'],
            disks: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn format_allowed_on_plain_data_volume() {
        let it = item(Some('F'), Kind::Data);
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_ok());
    }

    #[test]
    fn format_refuses_windows_drive() {
        let it = item(Some('C'), Kind::Data);
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
    }

    #[test]
    fn format_refuses_drive_running_the_app() {
        let it = item(Some('D'), Kind::Data);
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
    }

    #[test]
    fn format_refuses_system_boot_and_letterless() {
        let mut it = item(Some('F'), Kind::Data);
        it.is_boot = true;
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
        let mut it = item(Some('F'), Kind::Data);
        it.is_system = true;
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
        let it = item(None, Kind::Recovery);
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
    }

    #[test]
    fn format_refuses_offline_or_read_only_disk() {
        let it = item(Some('F'), Kind::Data);
        let mut d = disk(vec![it.clone()]);
        d.read_only = true;
        assert!(check_format(&scan(), &d, &it).is_err());
    }

    #[test]
    fn format_refuses_unallocated() {
        let mut it = item(None, Kind::Unallocated);
        it.number = None;
        assert!(check_format(&scan(), &disk(vec![it.clone()]), &it).is_err());
    }

    #[test]
    fn letter_change_refuses_protected_drives() {
        for l in ['C', 'D'] {
            let it = item(Some(l), Kind::Data);
            assert!(check_letter(&scan(), &disk(vec![it.clone()]), &it).is_err());
        }
    }

    #[test]
    fn free_letters_skip_used_and_queued() {
        let queued = QueuedOp {
            disk: 1,
            part: 1,
            size: 1,
            letter: 'F',
            kind: OpKind::Letter { new: 'E' },
        };
        let free = free_letters(&scan(), &[queued]);
        assert!(!free.contains(&'C') && !free.contains(&'D') && !free.contains(&'F'));
        assert!(!free.contains(&'E'));
        assert!(free.contains(&'G'));
        assert!(!free.contains(&'A') && !free.contains(&'B'));
    }

    #[test]
    fn label_rules() {
        assert!(validate_label("NTFS", "Fotos 2024").is_ok());
        assert!(validate_label("NTFS", "").is_ok());
        assert!(validate_label("NTFS", &"a".repeat(33)).is_err());
        assert!(validate_label("FAT32", &"a".repeat(11)).is_ok());
        assert!(validate_label("FAT32", &"a".repeat(12)).is_err());
        // exFAT also stores 11 (with 12, Windows leaves the label empty without warning).
        assert!(validate_label("exFAT", &"a".repeat(11)).is_ok());
        assert!(validate_label("exFAT", &"a".repeat(12)).is_err());
        assert!(validate_label("NTFS", &"a".repeat(32)).is_ok());
        assert!(validate_label("NTFS", "mal/nombre").is_err());
        assert!(validate_label("NTFS", "a|b").is_err());
        assert!(validate_label("FAT32", "a.b").is_err());
        assert!(validate_label("NTFS", "$(calc)").is_ok()); // harmless: it travels through the environment
    }

    #[test]
    fn verify_rejects_changed_partition() {
        let it = item(Some('F'), Kind::Data);
        let mut s = scan();
        s.disks = vec![disk(vec![it.clone()])];
        let mut op = QueuedOp {
            disk: 1,
            part: 1,
            size: it.size,
            letter: 'F',
            kind: OpKind::Format { fs: "NTFS".into(), label: String::new() },
        };
        assert!(verify(&s, &op).is_ok());
        op.size += 1;
        assert!(verify(&s, &op).is_err());
        op.size = it.size;
        op.letter = 'G';
        assert!(verify(&s, &op).is_err());
    }

    // ------------------------------------------------------------ creating partitions

    fn gap(offset: u64, size: u64) -> Item {
        let mut it = item(None, Kind::Unallocated);
        it.number = None;
        it.offset = offset;
        it.size = size;
        it.fs = String::new();
        it.free = None;
        it
    }

    /// GPT disk of 1 TiB with no partitions.
    fn blank_disk() -> Disk {
        disk(vec![gap(MIB, (1 << 40) - MIB)])
    }

    /// Disk with a 100 MiB partition at the start and the rest free.
    fn disk_with_one_partition() -> Disk {
        disk(vec![item(Some('H'), Kind::Data), gap(101 * MIB, (1 << 40) - 101 * MIB)])
    }

    fn vol(offset: u64, size: u64, letter: Option<char>) -> NewVolume {
        NewVolume { offset, size, letter, label: "Datos".into(), fs: "NTFS".into(), cluster: 0 }
    }

    /// Two partitions (10 and 5 GiB) at the start of the disk's first gap.
    fn spec_for(d: &Disk) -> CreateSpec {
        let g = d.items.iter().find(|i| i.kind == Kind::Unallocated).unwrap();
        let start = plan::usable(d, g).unwrap().0;
        CreateSpec {
            disk_name: d.name.clone(),
            disk_serial: d.serial.clone(),
            disk_size: d.size,
            disk_style: d.style.clone(),
            style: Style::of_disk(&d.style),
            gap_offset: g.offset,
            gap_size: g.size,
            volumes: vec![vol(start, 10 * GIB, Some('E')), vol(start + 10 * GIB, 5 * GIB, Some('G'))],
        }
    }

    fn create_op(d: &Disk) -> QueuedOp {
        QueuedOp::create(d.number, spec_for(d))
    }

    /// Create operation on `d` with the plan tweaked by `change`.
    fn create_op_with(d: &Disk, change: impl FnOnce(&mut CreateSpec)) -> QueuedOp {
        let mut spec = spec_for(d);
        change(&mut spec);
        QueuedOp::create(d.number, spec)
    }

    fn scan_with(d: Disk) -> Scan {
        let mut s = scan();
        s.disks = vec![d];
        s
    }

    #[test]
    fn create_describes_itself_and_asks_for_the_confirmation_word() {
        let op = create_op(&blank_disk());
        assert_eq!(op.describe(), "Crear 2 particiones en el disco 1 (GPT): E: NTFS 10 GB, G: NTFS 5 GB");
        assert!(op.is_destructive());
        assert_eq!((op.part, op.letter), (0, '\0'), "does not point at any existing partition");
        let one = create_op_with(&blank_disk(), |s| {
            s.volumes.truncate(1);
            s.volumes[0].letter = None;
        });
        assert_eq!(one.describe(), "Crear 1 partición en el disco 1 (GPT): sin letra NTFS 10 GB");
    }

    #[test]
    fn apply_warning_depends_on_what_is_queued() {
        let create = create_op(&blank_disk());
        let format = QueuedOp { disk: 1, part: 1, size: 1, letter: 'F', kind: OpKind::Format { fs: "NTFS".into(), label: String::new() } };
        let label = QueuedOp { disk: 1, part: 1, size: 1, letter: 'F', kind: OpKind::Label { label: String::new() } };
        assert_eq!(apply_warning(&[]), "");
        assert_eq!(apply_warning(std::slice::from_ref(&label)), "");
        assert!(apply_warning(std::slice::from_ref(&create)).contains("tabla de particiones"));
        assert!(apply_warning(&[create, format]).contains("irreversible"));
    }

    #[test]
    fn create_is_refused_on_windows_offline_and_read_only_disks() {
        let s = scan();
        assert!(check_create_disk(&s, &blank_disk()).is_ok());
        let changes: [fn(&mut Disk); 4] = [
            |d| d.is_system = true,
            |d| d.offline = true,
            |d| d.read_only = true,
            |d| d.items.push(item(Some('C'), Kind::Data)), // holds the Windows drive
        ];
        for change in changes {
            let mut d = blank_disk();
            change(&mut d);
            assert!(check_create_disk(&s, &d).is_err());
        }
        let mut boot = item(Some('F'), Kind::Data);
        boot.is_boot = true;
        assert!(check_create_disk(&s, &disk(vec![boot, gap(200 * MIB, 1 << 30)])).is_err());
        // The disk this application runs from does accept new partitions: nothing of its own is touched.
        assert!(check_create_disk(&s, &disk_with_one_partition()).is_ok());
    }

    #[test]
    fn verify_create_accepts_a_matching_plan() {
        for d in [blank_disk(), disk_with_one_partition()] {
            let op = create_op(&d);
            assert_eq!(verify(&scan_with(d), &op), Ok(()));
        }
    }

    #[test]
    fn verify_create_rejects_a_different_disk() {
        let d = blank_disk();
        let op = create_op(&d);
        let changes: [fn(&mut Disk); 4] = [
            |d| d.serial = "OTRO".into(),
            |d| d.name = "Otro modelo".into(),
            |d| d.size += MIB,
            |d| d.style = "MBR".into(),
        ];
        for change in changes {
            let mut other = d.clone();
            change(&mut other);
            let e = verify(&scan_with(other), &op).unwrap_err();
            assert!(e.contains("cambió"), "{e}");
        }
        assert!(verify(&scan(), &op).is_err(), "the disk is no longer there");
        let mut protected = d.clone();
        protected.is_system = true;
        assert!(verify(&scan_with(protected), &op).is_err());
    }

    #[test]
    fn verify_create_rejects_a_gap_that_changed() {
        let d = blank_disk();
        let op = create_op(&d);
        // Somebody created a partition at the start: the gap is no longer the same.
        let mut taken = d.clone();
        taken.items = vec![item(Some('H'), Kind::Data), gap(101 * MIB, (1 << 40) - 101 * MIB)];
        assert!(verify(&scan_with(taken), &op).is_err());
        // The gap is still there but what was planned no longer fits.
        let big = create_op_with(&d, |s| s.volumes[1].size = 2 << 40);
        assert!(verify(&scan_with(d), &big).unwrap_err().contains("no caben"));
    }

    #[test]
    fn verify_create_rejects_bad_layouts() {
        let d = blank_disk();
        let s = scan_with(d.clone());
        type Change = fn(&mut CreateSpec);
        let bad: Vec<(&str, Change)> = vec![
            ("before the usable start", |s| s.volumes[0].offset = 0),
            ("overlapping", |s| s.volumes[1].offset = MIB + GIB),
            ("unaligned", |s| s.volumes[0].offset += 512),
            ("unaligned size", |s| s.volumes[0].size += 512),
            ("too small", |s| s.volumes[0].size = 16 * MIB),
            ("unknown format", |s| s.volumes[0].fs = "ReFS".into()),
            ("lowercase format", |s| s.volumes[0].fs = "ntfs".into()),
            ("invalid label", |s| s.volumes[0].label = "a/b".into()),
            ("FAT32 too large", |s| {
                s.volumes[0].fs = "FAT32".into();
                s.volumes[0].size = 40 * GIB;
                s.volumes[1].offset = s.volumes[0].offset + 40 * GIB;
            }),
            ("FAT32 too small", |s| {
                s.volumes[0].fs = "FAT32".into();
                s.volumes[0].size = 48 * MIB;
            }),
            ("odd cluster size", |s| s.volumes[0].cluster = 3000),
            ("letter already in use", |s| s.volumes[0].letter = Some('F')),
            ("letter outside D-Z", |s| s.volumes[0].letter = Some('A')),
            ("repeated letter", |s| s.volumes[1].letter = Some('E')),
            ("no partitions", |s| s.volumes.clear()),
            ("too many", |s| s.volumes = (0..9).map(|i| vol(MIB + i * GIB, GIB, None)).collect()),
        ];
        for (what, change) in bad {
            let op = create_op_with(&d, change);
            assert!(verify(&s, &op).is_err(), "should have rejected: {what}");
        }
    }

    #[test]
    fn verify_create_style_rules() {
        // An empty disk can change style (GPT → MBR) and an uninitialized one picks its own.
        let blank = blank_disk();
        let op = create_op_with(&blank, |s| s.style = Style::Mbr);
        assert!(verify(&scan_with(blank), &op).is_ok());
        let mut raw = blank_disk();
        raw.style = "RAW".into();
        for style in [Style::Gpt, Style::Mbr] {
            let op = create_op_with(&raw, |s| s.style = style);
            assert!(verify(&scan_with(raw.clone()), &op).is_ok());
        }
        // With any partition on it, the style is left alone.
        let used = disk_with_one_partition();
        let op = create_op_with(&used, |s| s.style = Style::Mbr);
        assert!(verify(&scan_with(used), &op).unwrap_err().contains("estilo"));
        // MBR allows 4 primaries in total.
        let mbr = |primaries: usize| {
            let mut items: Vec<Item> = (0..primaries)
                .map(|i| {
                    let mut it = item(None, Kind::Primary);
                    it.offset = MIB + i as u64 * 100 * MIB;
                    it
                })
                .collect();
            items.push(gap(MIB + primaries as u64 * 100 * MIB, 1 << 39));
            let mut d = disk(items);
            d.style = "MBR".into();
            d
        };
        let (two, three) = (mbr(2), mbr(3));
        assert!(verify(&scan_with(two.clone()), &create_op(&two)).is_ok());
        assert!(verify(&scan_with(three.clone()), &create_op(&three)).unwrap_err().contains("4"));
    }

    #[test]
    fn queue_rejects_a_second_creation_on_the_disk_and_reused_letters() {
        let d = blank_disk();
        let first = create_op(&d);
        // Another creation on the same disk is not accepted.
        assert!(check_queue(std::slice::from_ref(&first), &create_op(&d)).is_err());
        // On another disk and with other letters, it is.
        let mut other = create_op_with(&d, |s| {
            s.volumes[0].letter = Some('H');
            s.volumes[1].letter = Some('I');
        });
        other.disk = 2;
        assert!(check_queue(std::slice::from_ref(&first), &other).is_ok());
        // With a letter that another operation already reserved, it is not.
        let letter = QueuedOp { disk: 1, part: 1, size: 1, letter: 'F', kind: OpKind::Letter { new: 'E' } };
        assert!(check_queue(std::slice::from_ref(&letter), &create_op(&d)).unwrap_err().contains("E:"));
        // Operations on volumes have nothing to check here.
        assert!(check_queue(std::slice::from_ref(&first), &letter).is_ok());
    }

    #[test]
    fn free_letters_skip_letters_claimed_by_a_creation() {
        let free = free_letters(&scan(), &[create_op(&blank_disk())]);
        assert!(!free.contains(&'E') && !free.contains(&'G'));
        assert!(free.contains(&'H'));
    }

    #[test]
    fn creation_values_travel_in_environment_variables_as_json() {
        let d = blank_disk();
        let mut spec = spec_for(&d);
        spec.volumes[0].label = "Año \"2024\"".into();
        spec.volumes[1].letter = None;
        let env = create_env(1, &spec);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!((get("PM_DISK").as_str(), get("PM_STYLE").as_str(), get("PM_DISK_STYLE").as_str()), ("1", "GPT", "GPT"));
        assert_eq!((get("PM_SERIAL").as_str(), get("PM_NAME").as_str()), ("SN-TEST", "Test"));
        assert_eq!(get("PM_DISK_SIZE"), (1u64 << 40).to_string());
        let vols: serde_json::Value = serde_json::from_str(&get("PM_VOLUMES")).unwrap();
        assert_eq!(vols[0]["label"], "Año \"2024\"");
        assert_eq!((&vols[0]["letter"], &vols[0]["fs"]), (&serde_json::json!("E"), &serde_json::json!("NTFS")));
        assert!(vols[1]["letter"].is_null());
        assert_eq!((&vols[0]["offset"], &vols[1]["size"]), (&serde_json::json!(MIB), &serde_json::json!(5 * GIB)));
    }

    #[test]
    fn creation_script_never_contains_anything_that_deletes_or_wipes() {
        for banned in ["Clear-Disk", "Remove-Partition", "Remove-Volume", "Reset-PhysicalDisk", "diskpart", "-RemoveData", "Format-Disk"] {
            assert!(!CREATE_SCRIPT.contains(banned), "the script must not use {banned}");
        }
        // The data arrives only through the environment: the script carries no concrete value.
        assert!(CREATE_SCRIPT.contains("$env:PM_VOLUMES") && CREATE_SCRIPT.contains("$env:PM_SERIAL"));
    }

    /// Windows PowerShell 5.1 delivers a JSON array as a single object: the script must walk it
    /// without nesting it (real failure: "System.Object[]" cannot be converted to UInt64). The
    /// script's own reading line is run, so it touches no disk.
    #[test]
    fn creation_script_reads_each_volume_once_from_the_json() {
        let read = CREATE_SCRIPT.lines().find(|l| l.starts_with("$vols = ")).expect("the script must read the volumes");
        let probe = format!(
            "{read}\nforeach ($v in $vols) {{ ('{{0}}|{{1}}|{{2}}|{{3}}|{{4}}' -f [uint64]$v.offset, [uint64]$v.size, $v.letter, $v.label, $v.fs) }}"
        );
        let d = blank_disk();
        let mut spec = spec_for(&d);
        spec.volumes[1].letter = None;
        spec.volumes[1].label = "Año \"2\"".into();
        let third = vol(spec.volumes[1].offset + 5 * GIB, GIB, Some('H'));
        spec.volumes.push(third);

        for count in [1, 2, 3] {
            let mut s = spec.clone();
            s.volumes.truncate(count);
            let env = create_env(1, &s);
            let out = crate::disks::run_powershell(&probe, &env).unwrap();
            let got: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
            let want: Vec<String> = s
                .volumes
                .iter()
                .map(|v| format!("{}|{}|{}|{}|{}", v.offset, v.size, v.letter.map(String::from).unwrap_or_default(), v.label, v.fs))
                .collect();
            assert_eq!(got, want, "with {count} volume(s)");
        }
    }

    /// What the later scan would see if Windows had created everything exactly as requested.
    fn created(d: &Disk, spec: &CreateSpec) -> Scan {
        let mut after = d.clone();
        for (i, v) in spec.volumes.iter().enumerate() {
            let mut it = item(v.letter, Kind::Data);
            it.number = Some(i as u32 + 1);
            it.offset = v.offset;
            it.size = v.size;
            it.fs = v.fs.clone();
            it.label = v.label.clone();
            after.items.push(it);
        }
        scan_with(after)
    }

    #[test]
    fn check_created_compares_what_windows_made_with_what_was_asked() {
        let d = blank_disk();
        let spec = spec_for(&d);
        assert_eq!(check_created(&created(&d, &spec), 1, &spec), Ok(()));

        type Change = fn(&mut Scan);
        let wrong: Vec<(&str, Change)> = vec![
            ("one missing", |s| { s.disks[0].items.pop(); }),
            ("different size", |s| s.disks[0].items[1].size -= MIB),
            ("different format", |s| s.disks[0].items[1].fs = "exFAT".into()),
            ("different label", |s| s.disks[0].items[1].label = "Otra".into()),
            ("different letter", |s| s.disks[0].items[1].letter = Some('H')),
        ];
        for (what, change) in wrong {
            let mut s = created(&d, &spec);
            change(&mut s);
            assert!(check_created(&s, 1, &spec).is_err(), "should have detected: {what}");
        }
        assert!(check_created(&scan(), 1, &spec).is_err(), "the disk disappeared");
    }

    /// Operation on partition 1 of `item` (with letter F:) and what a later scan would see.
    fn done(kind: OpKind, change: impl FnOnce(&mut Item)) -> (QueuedOp, Scan) {
        let mut it = item(Some('F'), Kind::Data);
        change(&mut it);
        let op = QueuedOp { disk: 1, part: 1, size: it.size, letter: 'F', kind };
        (op, scan_with(disk(vec![it])))
    }

    #[test]
    fn check_done_notices_what_windows_ignored() {
        let format = || OpKind::Format { fs: "exFAT".into(), label: "Datos".into() };
        let ok = |it: &mut Item| {
            it.fs = "exFAT".into();
            it.label = "Datos".into();
        };
        let (op, after) = done(format(), ok);
        assert_eq!(check_done(&after, &op), Ok(()));

        // Real failure: with a label that was too long, Windows formatted and left the label empty.
        let (op, after) = done(format(), |it| {
            ok(it);
            it.label.clear();
        });
        assert!(check_done(&after, &op).unwrap_err().contains("etiqueta"));
        let (op, after) = done(format(), |it| {
            ok(it);
            it.fs = "NTFS".into();
        });
        assert!(check_done(&after, &op).unwrap_err().contains("formato"));

        // Changing the label: it is compared with the file system the partition already has.
        let (op, after) = done(OpKind::Label { label: "Datos".into() }, |it| it.label = "Datos".into());
        assert_eq!(check_done(&after, &op), Ok(()));
        let (op, after) = done(OpKind::Label { label: "Datos".into() }, |_| {});
        assert!(check_done(&after, &op).is_err());
        // On FAT32, Windows stores the label in uppercase.
        let (op, after) = done(OpKind::Label { label: "Datos".into() }, |it| {
            it.fs = "FAT32".into();
            it.label = "DATOS".into();
        });
        assert_eq!(check_done(&after, &op), Ok(()));

        let (op, after) = done(OpKind::Letter { new: 'H' }, |it| it.letter = Some('H'));
        assert_eq!(check_done(&after, &op), Ok(()));
        let (op, after) = done(OpKind::Letter { new: 'H' }, |_| {});
        assert!(check_done(&after, &op).is_err());

        // The partition disappeared.
        let (op, _) = done(OpKind::Letter { new: 'H' }, |_| {});
        assert!(check_done(&scan(), &op).is_err());
    }

    #[test]
    fn check_created_ignores_case_in_fat_labels_only() {
        let d = blank_disk();
        let mut spec = spec_for(&d);
        spec.volumes[0].fs = "FAT32".into();
        spec.volumes[0].label = "Datos".into();
        let mut after = created(&d, &spec);
        after.disks[0].items[1].label = "DATOS".into(); // Windows stores FAT labels in uppercase
        assert_eq!(check_created(&after, 1, &spec), Ok(()));

        spec.volumes[0].fs = "NTFS".into();
        let mut after = created(&d, &spec);
        after.disks[0].items[1].label = "DATOS".into();
        assert!(check_created(&after, 1, &spec).is_err(), "on NTFS they are distinguished");
    }
}
