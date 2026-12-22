//! Real operations on disks and volumes, with their safeguards.
//!
//! Safety rules:
//! * Formatting, changing a label or a letter: only volumes with a drive letter that are not
//!   system/boot, not the Windows drive, and not the drive this application runs from.
//! * Creating partitions: only inside unallocated space and never on the Windows disk.
//! * Deleting a partition: only the one the user chose, never on the Windows disk, never a
//!   system/boot partition, the Windows drive or the drive this application runs from. No command
//!   in this module cleans a disk, and `DELETE_SCRIPT` is the only one that removes a partition.
//! * Switching the table style (MBR ⇄ GPT, "Inicializar") only on a disk with no partitions (the reserved one
//!   Windows adds on GPT aside), never on the Windows disk, and with `Set-Disk` alone (`STYLE_SCRIPT`).
//! * Each operation is identified against a scan (disk: name, serial and size; partition: start,
//!   size, letter and type) and checked again against a fresh one right before running it. A
//!   partition is found by where it starts, not by its number, so an operation can also point at a
//!   partition that an earlier operation of the same queue is going to create.
//! * The user's values travel through environment variables, never inside the script.
//! * After running, another scan is made to check that Windows left what was asked: there
//!   are values it ignores without raising an error (a label that is too long ends up empty).

use crate::disks::{fmt_bytes, run_powershell, Disk, Item, Kind, Scan};
use crate::plan::{self, Style, MIB};

pub const FS_LIST: [&str; 3] = ["NTFS", "exFAT", "FAT32"];
/// Typed to apply a queue that formats or creates...
const WORD_FORMAT: &str = "FORMATEAR";
/// ...and to apply one that deletes a partition.
const WORD_DELETE: &str = "BORRAR";

/// A new partition inside a free gap. The position is absolute (bytes from the start of the disk).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreateSpec {
    /// Table style the disk had when planning ("GPT", "MBR" or "RAW") and the one it must have when creating.
    pub disk_style: String,
    pub style: Style,
    /// The chosen free gap, exactly as it came out of the scan.
    pub gap_offset: u64,
    pub gap_size: u64,
    pub volumes: Vec<NewVolume>,
}

/// How a disk is recognised: its number can change (a USB disk plugged in or out, a reboot), these cannot.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiskId {
    pub name: String,
    pub serial: String,
    pub size: u64,
}

impl DiskId {
    pub fn of(disk: &Disk) -> DiskId {
        DiskId { name: disk.name.clone(), serial: disk.serial.clone(), size: disk.size }
    }

    fn matches(&self, disk: &Disk) -> bool {
        self.name == disk.name && self.serial == disk.serial && self.size == disk.size
    }
}

/// What an operation acts on, as it was when the operation was queued: a partition or, for a
/// creation, the free gap. Where it starts never changes while the queue runs (nothing in it moves
/// or resizes a partition), so the start identifies it even before it exists.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    pub offset: u64,
    pub size: u64,
    /// Letter it has at that point of the queue.
    pub letter: Option<char>,
    pub kind: Kind,
    /// How the partition is named in the list: "F: Fotos(NTFS)".
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OpKind {
    Format { fs: String, label: String },
    Label { label: String },
    Letter { new: char },
    /// Removes the partition; its space becomes unallocated.
    Delete,
    Create(CreateSpec),
    /// Rewrites the (empty) partition table of the disk in the other style: "Inicializar a GPT / MBR".
    SetStyle { from: Style, to: Style },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedOp {
    pub disk: u32,
    pub id: DiskId,
    pub target: Target,
    pub kind: OpKind,
}

impl QueuedOp {
    /// Operation on a partition of `disk`'s list: one that exists or one an earlier operation of the queue creates.
    pub fn on_partition(disk: &Disk, it: &Item, kind: OpKind) -> QueuedOp {
        QueuedOp {
            disk: disk.number,
            id: DiskId::of(disk),
            target: Target { offset: it.offset, size: it.size, letter: it.letter, kind: it.kind, title: it.title() },
            kind,
        }
    }

    /// Operation that creates partitions: it acts on the free gap, not on a partition.
    pub fn create(disk: &Disk, spec: CreateSpec) -> QueuedOp {
        QueuedOp {
            disk: disk.number,
            id: DiskId::of(disk),
            target: Target {
                offset: spec.gap_offset,
                size: spec.gap_size,
                letter: None,
                kind: Kind::Unallocated,
                title: "(Sin asignar)".into(),
            },
            kind: OpKind::Create(spec),
        }
    }

    /// Operation that changes the table style of the whole disk: it acts on the disk, not on a partition.
    pub fn set_style(disk: &Disk, from: Style, to: Style) -> QueuedOp {
        QueuedOp {
            disk: disk.number,
            id: DiskId::of(disk),
            target: Target { offset: 0, size: disk.size, letter: None, kind: Kind::Unallocated, title: "(Disco)".into() },
            kind: OpKind::SetStyle { from, to },
        }
    }

    pub fn describe(&self) -> String {
        let letter = || self.target.letter.map_or_else(|| "la partición".to_string(), |l| format!("{l}:"));
        match &self.kind {
            OpKind::Format { fs, label } => format!("Formatear {} como {fs}, etiqueta \"{label}\"", letter()),
            OpKind::Label { label } => format!("Cambiar etiqueta de {} a \"{label}\"", letter()),
            OpKind::Letter { new } => format!("Cambiar letra de {} a {new}:", letter()),
            OpKind::Delete => {
                format!("Eliminar {}, {} (disco {})", self.target.title, fmt_bytes(self.target.size), self.disk)
            }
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
            OpKind::SetStyle { to, .. } => format!("Inicializar el disco {} como {}", self.disk, to.name()),
        }
    }

    /// Requires typing the confirmation word: it formats, deletes or rewrites the table, and therefore
    /// can destroy data.
    pub fn is_destructive(&self) -> bool {
        matches!(self.kind, OpKind::Format { .. } | OpKind::Create(_) | OpKind::Delete)
    }
}

/// The word to type to apply this queue; empty if it asks for none. Deleting a partition asks for its own.
pub fn confirm_word(pending: &[QueuedOp]) -> &'static str {
    if pending.iter().any(|o| matches!(o.kind, OpKind::Delete)) {
        WORD_DELETE
    } else if pending.iter().any(QueuedOp::is_destructive) {
        WORD_FORMAT
    } else {
        ""
    }
}

/// Warning shown when applying the queue, depending on what it contains.
pub fn apply_warning(pending: &[QueuedOp]) -> String {
    let word = confirm_word(pending);
    if pending.iter().any(|o| matches!(o.kind, OpKind::Delete)) {
        format!("Se van a eliminar particiones, y con ellas todos sus datos, de forma irreversible. Escribe {word} para confirmar.")
    } else if pending.iter().any(|o| matches!(o.kind, OpKind::Format { .. })) {
        format!("Hay operaciones que borran datos de forma irreversible. Escribe {word} para confirmar.")
    } else if pending.iter().any(|o| matches!(o.kind, OpKind::Create(_))) {
        format!("Se va a modificar la tabla de particiones del disco y a formatear las particiones nuevas. Escribe {word} para confirmar.")
    } else {
        String::new()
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

/// Windows' own partitions, the Windows drive and the drive this application runs from.
fn protected_check(scan: &Scan, it: &Item, letter: Option<char>) -> Result<(), String> {
    if it.is_boot || it.is_system {
        return Err("Es una partición de sistema o de arranque de Windows.".into());
    }
    if letter.is_some() && letter == scan.sys_drive {
        return Err("Es la unidad donde está instalado Windows.".into());
    }
    if letter.is_some() && letter == scan.exe_drive {
        return Err("Es la unidad desde la que se ejecuta esta aplicación.".into());
    }
    Ok(())
}

/// Does the disk hold Windows or boot it?
fn holds_windows(scan: &Scan, disk: &Disk) -> bool {
    disk.is_system || disk.items.iter().any(|i| i.is_boot || i.is_system || (i.letter.is_some() && i.letter == scan.sys_drive))
}

pub fn check_format(scan: &Scan, disk: &Disk, it: &Item) -> Result<(), String> {
    let letter = base_check(disk, it)?;
    protected_check(scan, it, Some(letter))?;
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
    protected_check(scan, it, Some(letter))
}

/// Can this partition be deleted? Unlike the others it needs no drive letter (an old Linux partition has none),
/// but it is stricter about the disk: never the one that holds Windows. A logical partition can go too; the
/// extended partition around it goes with the last one (see `DELETE_SCRIPT`).
pub fn check_delete(scan: &Scan, disk: &Disk, it: &Item) -> Result<(), String> {
    if it.kind == Kind::Unallocated || it.number.is_none() {
        return Err("El espacio no asignado no se puede eliminar.".into());
    }
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    if holds_windows(scan, disk) {
        return Err("Este disco contiene Windows o es de arranque: de momento no se eliminan particiones en él.".into());
    }
    protected_check(scan, it, it.letter)
}

/// "Borrar todo": every partition of the disk, each one under the rules of `check_delete`. If a single one
/// cannot be deleted the whole action is refused, naming it, so a disk is never left half emptied by surprise.
pub fn check_delete_all<'a>(scan: &Scan, disk: &'a Disk) -> Result<Vec<&'a Item>, String> {
    let parts: Vec<&Item> = disk.items.iter().filter(|i| i.kind != Kind::Unallocated).collect();
    if parts.is_empty() {
        return Err("El disco no tiene particiones que eliminar.".into());
    }
    for it in &parts {
        check_delete(scan, disk, it).map_err(|why| {
            let name = it.letter.map_or_else(|| format!("La partición {}", it.number.unwrap_or(0)), |l| format!("{l}:"));
            format!("{name} no se puede eliminar. {why}")
        })?;
    }
    Ok(parts)
}

/// Can partitions be created on this disk? Never on the Windows one, nor on one that is offline or read-only.
pub fn check_create_disk(scan: &Scan, disk: &Disk) -> Result<(), String> {
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    if holds_windows(scan, disk) {
        return Err("Este disco contiene Windows o es de arranque: de momento no se crean particiones en él.".into());
    }
    Ok(())
}

/// "Inicializar a GPT / MBR": the style the empty disk would get, which is always the other one. Only a disk
/// with no partitions (the reserved partition Windows adds on GPT does not count) and never the one that holds
/// Windows. An uninitialized disk is not converted: it gets its style when its first partition is created.
pub fn check_set_style(scan: &Scan, disk: &Disk) -> Result<(Style, Style), String> {
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    if holds_windows(scan, disk) {
        return Err("Este disco contiene Windows o es de arranque: de momento no se cambia su tabla de particiones.".into());
    }
    let from = match disk.style.to_ascii_uppercase().as_str() {
        "MBR" => Style::Mbr,
        "GPT" => Style::Gpt,
        _ => return Err("El disco no está inicializado: su tabla se elige al crear la primera partición.".into()),
    };
    if disk.items.iter().any(|i| !matches!(i.kind, Kind::Unallocated | Kind::Msr)) {
        return Err("El disco tiene particiones: solo se puede cambiar la tabla de un disco sin particiones.".into());
    }
    let to = if from == Style::Gpt { Style::Mbr } else { Style::Gpt };
    Ok((from, to))
}

/// Text of the "initialize" operation for this disk: it names the style it would switch to.
pub fn set_style_text(disk: &Disk) -> String {
    match disk.style.to_ascii_uppercase().as_str() {
        "MBR" => "Inicializar a GPT".into(),
        "GPT" => "Inicializar a MBR".into(),
        _ => "Inicializar disco".into(),
    }
}

/// Free letters that can be assigned (D-Z). On a preview, the letters that earlier operations of the
/// queue take are already counted as used and the ones they free as free.
pub fn free_letters(scan: &Scan) -> Vec<char> {
    ('D'..='Z').filter(|c| !scan.used_letters.contains(c)).collect()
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

/// The label as Windows ends up storing it: FAT32 keeps it in uppercase.
pub fn stored_label(fs: &str, label: &str) -> String {
    let label = label.trim();
    if matches!(fs.to_ascii_uppercase().as_str(), "FAT32" | "FAT") { label.to_uppercase() } else { label.to_string() }
}

/// The disk and the partition (not a free gap) that start at `offset`.
pub fn find_at(scan: &Scan, disk: u32, offset: u64) -> Option<(&Disk, &Item)> {
    let d = scan.disks.iter().find(|d| d.number == disk)?;
    let it = d.items.iter().find(|i| i.number.is_some() && i.offset == offset)?;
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

/// Checks a partition creation against a scan (a fresh one, or the preview the queue has reached).
fn verify_create(scan: &Scan, disk: &Disk, spec: &CreateSpec) -> Result<(), String> {
    if !disk.style.eq_ignore_ascii_case(&spec.disk_style) {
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
    let (start, size) = plan::usable_for(disk, gap, spec.style).ok_or("El espacio sin asignar elegido ya no es suficiente.")?;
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

/// Checks a queued operation against a scan: a fresh one right before running it, or the preview the
/// queue has reached when it is checked as a whole beforehand.
pub fn verify(scan: &Scan, op: &QueuedOp) -> Result<(), String> {
    let disk = scan.disks.iter().find(|d| d.number == op.disk).ok_or("El disco ya no existe.")?;
    if !op.id.matches(disk) {
        return Err("El disco cambió desde que se puso en cola (no es el mismo disco o cambió su tabla de particiones).".into());
    }
    if let OpKind::Create(spec) = &op.kind {
        return verify_create(scan, disk, spec);
    }
    if let OpKind::SetStyle { from, to } = &op.kind {
        if check_set_style(scan, disk)? != (*from, *to) {
            return Err("El disco cambió desde que se puso en cola (su tabla de particiones es otra).".into());
        }
        return Ok(());
    }
    let t = &op.target;
    let it = disk
        .items
        .iter()
        .find(|i| i.number.is_some() && i.offset == t.offset)
        .ok_or("La partición ya no existe.")?;
    if it.size != t.size || it.letter != t.letter || it.kind != t.kind {
        return Err("La partición cambió desde que se puso en cola (letra, tamaño o tipo distintos).".into());
    }
    match &op.kind {
        OpKind::Format { fs, label } => {
            check_format(scan, disk, it)?;
            if !FS_LIST.contains(&fs.as_str()) {
                return Err("Sistema de archivos no válido.".into());
            }
            // Windows only finds out when formatting, which would leave a queue half applied.
            if fs == "FAT32" && !(plan::FAT32_MIN..=plan::FAT32_MAX).contains(&it.size) {
                return Err(format!(
                    "FAT32 solo admite particiones de {} MB a {} GB: usa NTFS o exFAT.",
                    plan::FAT32_MIN / MIB,
                    plan::FAT32_MAX / plan::GIB
                ));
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
        OpKind::Delete => check_delete(scan, disk, it),
        OpKind::Create(_) | OpKind::SetStyle { .. } => unreachable!("handled above"),
    }
}

// ---------------------------------------------------------------- execution

/// Common header of the operations on a partition: it checks the disk (name, serial and size, like the
/// creation does), finds the partition by where it starts, and aborts if it is not the expected one.
const FIND_PARTITION: &str = "\
$d = Get-Disk -Number ([int]$env:PM_DISK)
if ($d.FriendlyName -ne [string]$env:PM_NAME -or ([string]$d.SerialNumber).Trim() -ne [string]$env:PM_SERIAL -or [uint64]$d.Size -ne [uint64]$env:PM_DISK_SIZE) {
    throw 'El disco cambió desde que se puso en cola.'
}
if ($d.IsOffline -or $d.IsReadOnly) {
    throw 'El disco está sin conexión o es de solo lectura.'
}
$found = @(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | Where-Object { [uint64]$_.Offset -eq [uint64]$env:PM_OFFSET })
if ($found.Count -ne 1) {
    throw 'La partición ya no está donde estaba.'
}
$p = $found[0]
# A partition without a letter reports the character NUL (not an empty string, which only compares equal
# because Windows PowerShell's string comparison ignores NUL): turn it into an empty string explicitly.
$letter = if ([int][char]$p.DriveLetter -ne 0) { [string]$p.DriveLetter } else { '' }
if ($letter -ne [string]$env:PM_LETTER -or [uint64]$p.Size -ne [uint64]$env:PM_SIZE) {
    throw 'La partición cambió desde que se puso en cola.'
}
";

/// Deletes the partition `FIND_PARTITION` found: the only place in the application that removes one. It
/// refuses, on its own account, the disk that holds Windows and any system, boot or extended partition, and
/// removes it by number only after that exact partition was found by position, size and letter.
/// A logical partition lives inside the extended one. When it is the last one left there, the (now empty)
/// extended partition is removed in the same step, so the space becomes free for real (Windows does not do it by
/// itself: checked on a real disk, where it stayed behind). Windows reports a logical partition by its file
/// system, not as "Logical", so the script tells it by lying inside the extended partition, as the scan does.
const DELETE_SCRIPT: &str = "\
if ($d.IsSystem -or $d.IsBoot) {
    throw 'El disco contiene Windows o es de arranque.'
}
if ($p.IsBoot -or $p.IsSystem) {
    throw 'Es una partición de sistema o de arranque de Windows.'
}
$type = [string]$p.Type
if ($type -like '*Extended*') {
    throw 'Las particiones extendidas no se eliminan por separado.'
}
$targets = @($p)
$all = @(Get-Partition -DiskNumber $d.Number)
$ext = @($all | Where-Object { ([string]$_.Type) -like '*Extended*' })
if ($ext.Count -eq 1) {
    $from = [uint64]$ext[0].Offset
    $to = $from + [uint64]$ext[0].Size
    # Windows reports a logical partition by its file system (IFS...), not as 'Logical': it is one if it lies inside the extended partition.
    if ([uint64]$p.Offset -ge $from -and [uint64]$p.Offset -lt $to) {
        $inside = @($all | Where-Object { ([string]$_.Type) -notlike '*Extended*' -and [uint64]$_.Offset -ne [uint64]$p.Offset -and [uint64]$_.Offset -ge $from -and [uint64]$_.Offset -lt $to })
        if ($inside.Count -eq 0) { $targets += $ext[0] }
    }
}
foreach ($t in $targets) {
    $t | Remove-Partition -Confirm:$false
}
";

/// Creates the partitions and formats them. Checks the disk again before touching it and only uses
/// `Initialize-Disk` or `Set-Disk` (Windows rejects the latter if the disk has partitions),
/// `New-Partition` and `Format-Volume`: no command deletes partitions or cleans the disk.
const CREATE_SCRIPT: &str = "\
$n = [int]$env:PM_DISK
$d = Get-Disk -Number $n
if ($d.FriendlyName -ne [string]$env:PM_NAME -or ([string]$d.SerialNumber).Trim() -ne [string]$env:PM_SERIAL -or [uint64]$d.Size -ne [uint64]$env:PM_DISK_SIZE) {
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

/// Switches the table of an empty disk between MBR and GPT with `Set-Disk`: no partition is created or removed
/// by the script. It checks the disk again (name, serial, size, style) and refuses one that has anything but
/// the reserved partition that Windows itself adds when an empty disk goes to GPT.
const STYLE_SCRIPT: &str = "\
$n = [int]$env:PM_DISK
$d = Get-Disk -Number $n
if ($d.FriendlyName -ne [string]$env:PM_NAME -or ([string]$d.SerialNumber).Trim() -ne [string]$env:PM_SERIAL -or [uint64]$d.Size -ne [uint64]$env:PM_DISK_SIZE) {
    throw 'El disco cambió desde que se puso en cola.'
}
if ($d.IsOffline -or $d.IsReadOnly -or $d.IsSystem -or $d.IsBoot) {
    throw 'El disco está sin conexión, es de solo lectura o es el de Windows.'
}
$style = $d.PartitionStyle.ToString()
if ($style -ne $env:PM_DISK_STYLE) { throw 'La tabla de particiones del disco cambió.' }
$known = @('GPT', 'MBR')
if ($known -notcontains $style -or $known -notcontains $env:PM_STYLE -or $env:PM_STYLE -eq $style) {
    throw 'Cambio de tabla de particiones no válido.'
}
$others = @(Get-Partition -DiskNumber $n -ErrorAction SilentlyContinue | Where-Object { ([string]$_.Type) -ne 'Reserved' })
if ($others.Count -ne 0) {
    throw 'El disco tiene particiones: no se puede cambiar el estilo de su tabla.'
}
Set-Disk -Number $n -PartitionStyle $env:PM_STYLE
";

/// Environment variables that `STYLE_SCRIPT` receives.
fn style_env(op: &QueuedOp, from: Style, to: Style) -> Vec<(&'static str, String)> {
    vec![
        ("PM_DISK", op.disk.to_string()),
        ("PM_NAME", op.id.name.clone()),
        ("PM_SERIAL", op.id.serial.clone()),
        ("PM_DISK_SIZE", op.id.size.to_string()),
        ("PM_DISK_STYLE", from.name().to_string()),
        ("PM_STYLE", to.name().to_string()),
    ]
}

/// Environment variables that identify the disk and the partition for `FIND_PARTITION`.
fn partition_env(op: &QueuedOp) -> Vec<(&'static str, String)> {
    vec![
        ("PM_DISK", op.disk.to_string()),
        ("PM_NAME", op.id.name.clone()),
        ("PM_SERIAL", op.id.serial.clone()),
        ("PM_DISK_SIZE", op.id.size.to_string()),
        ("PM_OFFSET", op.target.offset.to_string()),
        ("PM_SIZE", op.target.size.to_string()),
        ("PM_LETTER", op.target.letter.map(String::from).unwrap_or_default()),
    ]
}

/// Environment variables that `CREATE_SCRIPT` receives.
fn create_env(op: &QueuedOp, spec: &CreateSpec) -> Vec<(&'static str, String)> {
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
        ("PM_DISK", op.disk.to_string()),
        ("PM_NAME", op.id.name.clone()),
        ("PM_SERIAL", op.id.serial.clone()),
        ("PM_DISK_SIZE", op.id.size.to_string()),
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
    let (_, it) = find_at(scan, op.disk, op.target.offset)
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
        OpKind::Delete | OpKind::Create(_) | OpKind::SetStyle { .. } => {}
    }
    Ok(())
}

/// Checks, with a scan made after switching the table, that the disk has the new style and nothing on it
/// besides the reserved partition (which only GPT has).
pub fn check_style_done(scan: &Scan, disk: u32, to: Style) -> Result<(), String> {
    let d = scan.disks.iter().find(|d| d.number == disk).ok_or("El disco desapareció tras cambiar su tabla.")?;
    if !d.style.eq_ignore_ascii_case(to.name()) {
        return Err(format!("Tras la operación el disco tiene tabla {} en vez de {}.", d.style, to.name()));
    }
    if d.items.iter().any(|i| !matches!(i.kind, Kind::Unallocated | Kind::Msr)) {
        return Err("Tras cambiar la tabla el disco tiene particiones que no se esperaban.".into());
    }
    Ok(())
}

/// Checks, with the scans from before and after deleting, that the partition is gone and that nothing
/// else went with it: of all the partitions on all the disks, exactly that one disappeared.
pub fn check_deleted(before: &Scan, after: &Scan, op: &QueuedOp) -> Result<(), String> {
    if find_at(after, op.disk, op.target.offset).is_some() {
        return Err("La partición sigue en el disco después de eliminarla.".into());
    }
    let parts = |s: &Scan| -> Vec<(u32, u64, u64)> {
        s.disks
            .iter()
            .flat_map(|d| d.items.iter().filter(|i| i.number.is_some()).map(move |i| (d.number, i.offset, i.size)))
            .collect()
    };
    let now = parts(after);
    let gone: Vec<(u32, u64, u64)> = parts(before).into_iter().filter(|p| !now.contains(p)).collect();
    if gone != [(op.disk, op.target.offset, op.target.size)] {
        return Err(format!(
            "Se esperaba que desapareciera solo la partición eliminada, pero desaparecieron {} partición(es).",
            gone.len()
        ));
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

/// Runs the operation, which `verify` has just accepted against `before`, and checks the result with a new
/// scan, which it returns so the next operation of the queue can be checked against it.
pub fn execute(op: &QueuedOp, before: &Scan) -> Result<Scan, String> {
    if let OpKind::Create(spec) = &op.kind {
        run_powershell(CREATE_SCRIPT, &create_env(op, spec)).map_err(|e| {
            format!("{e}\nPuede que se hayan creado algunas particiones: revisa la lista de discos.")
        })?;
        let after = crate::disks::scan()?;
        check_created(&after, op.disk, spec)?;
        return Ok(after);
    }
    if let OpKind::SetStyle { from, to } = &op.kind {
        run_powershell(STYLE_SCRIPT, &style_env(op, *from, *to))?;
        let after = crate::disks::scan()?;
        check_style_done(&after, op.disk, *to)?;
        return Ok(after);
    }
    let mut env = partition_env(op);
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
        OpKind::Delete => DELETE_SCRIPT,
        OpKind::Create(_) | OpKind::SetStyle { .. } => unreachable!("handled above"),
    };
    run_powershell(&format!("{FIND_PARTITION}{body}"), &env)?;
    let after = crate::disks::scan()?;
    match &op.kind {
        OpKind::Delete => check_deleted(before, &after, op)?,
        _ => check_done(&after, op)?,
    }
    Ok(after)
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
            bitlocker: None,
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
            extended: None,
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

    /// Operation of the given kind on the only partition of a disk, and the scan that holds that disk.
    fn on(it: &Item, kind: OpKind) -> (QueuedOp, Scan) {
        let d = disk(vec![it.clone()]);
        (QueuedOp::on_partition(&d, it, kind), scan_with(d))
    }

    fn format_kind() -> OpKind {
        OpKind::Format { fs: "NTFS".into(), label: String::new() }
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
    fn free_letters_skip_the_used_ones() {
        let free = free_letters(&scan());
        assert!(!free.contains(&'C') && !free.contains(&'D') && !free.contains(&'F'));
        assert!(free.contains(&'E') && free.contains(&'G') && free.contains(&'Z'));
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
    fn formatting_as_fat32_is_refused_up_front_when_windows_would_refuse_it() {
        let fat32 = || OpKind::Format { fs: "FAT32".into(), label: String::new() };
        for (size, ok) in [(10 * GIB, true), (32 * GIB, true), (33 * GIB, false), (48 * MIB, false)] {
            let mut it = item(Some('F'), Kind::Data);
            it.size = size;
            let (op, s) = on(&it, fat32());
            assert_eq!(verify(&s, &op).is_ok(), ok, "{size}");
            // The other formats have no such limit.
            let (op, s) = on(&it, OpKind::Format { fs: "exFAT".into(), label: String::new() });
            assert!(verify(&s, &op).is_ok(), "{size}");
        }
    }

    #[test]
    fn stored_labels_are_uppercase_only_on_fat32() {
        assert_eq!(stored_label("FAT32", " Datos "), "DATOS");
        assert_eq!(stored_label("NTFS", " Datos "), "Datos");
        assert_eq!(stored_label("exFAT", "Datos"), "Datos");
    }

    #[test]
    fn verify_rejects_changed_partition() {
        let it = item(Some('F'), Kind::Data);
        let (op, s) = on(&it, format_kind());
        assert!(verify(&s, &op).is_ok());
        let wrong: [fn(&mut Target); 4] = [
            |t| t.size += 1,
            |t| t.letter = Some('G'),
            |t| t.kind = Kind::Primary,
            |t| t.offset += MIB, // there is no partition where it was said
        ];
        for change in wrong {
            let mut bad = op.clone();
            change(&mut bad.target);
            assert!(verify(&s, &bad).is_err());
        }
    }

    #[test]
    fn verify_rejects_a_different_disk_for_every_kind_of_operation() {
        let it = item(Some('F'), Kind::Data);
        let kinds = [format_kind(), OpKind::Label { label: "X".into() }, OpKind::Letter { new: 'H' }, OpKind::Delete];
        for kind in kinds {
            let (op, s) = on(&it, kind);
            assert_eq!(verify(&s, &op), Ok(()), "{}", op.describe());
            let others: [fn(&mut Disk); 3] = [|d| d.serial = "OTRO".into(), |d| d.name = "Otro modelo".into(), |d| d.size += MIB];
            for change in others {
                let mut other = s.clone();
                change(&mut other.disks[0]);
                assert!(verify(&other, &op).unwrap_err().contains("cambió"), "{}", op.describe());
            }
            assert!(verify(&scan(), &op).is_err(), "the disk is no longer there");
        }
    }

    // ------------------------------------------------------------ deleting a partition

    #[test]
    fn delete_is_allowed_on_a_partition_of_a_data_disk_with_or_without_a_letter() {
        for letter in [Some('F'), None] {
            let it = item(letter, Kind::Data);
            assert_eq!(check_delete(&scan(), &disk(vec![it.clone()]), &it), Ok(()), "{letter:?}");
        }
        // Types of partition that an old disk can carry.
        for kind in [Kind::Primary, Kind::Recovery, Kind::Msr, Kind::Efi] {
            let it = item(None, kind);
            assert_eq!(check_delete(&scan(), &disk(vec![it.clone()]), &it), Ok(()), "{kind:?}");
        }
    }

    #[test]
    fn delete_all_takes_every_partition_or_none() {
        let (a, b) = (item(Some('F'), Kind::Data), item(None, Kind::Primary));
        let gap = item(None, Kind::Unallocated);
        let d = disk(vec![a.clone(), gap, b.clone()]);
        let got = check_delete_all(&scan(), &d).unwrap();
        assert_eq!(got.len(), 2, "the free space is not a partition");

        // One partition that cannot go refuses the whole action, and says which one.
        let running = item(Some('D'), Kind::Data);
        let why = check_delete_all(&scan(), &disk(vec![a, running])).unwrap_err();
        assert!(why.starts_with("D:") && why.contains("aplicación"), "{why}");

        assert!(check_delete_all(&scan(), &disk(vec![])).is_err(), "nothing to delete");
        assert!(check_delete_all(&scan(), &disk(vec![item(None, Kind::Unallocated)])).is_err());
    }

    #[test]
    fn delete_refuses_what_belongs_to_windows_or_to_this_application() {
        let flags: [fn(&mut Item); 2] = [|i| i.is_boot = true, |i| i.is_system = true];
        for flag in flags {
            let mut it = item(Some('F'), Kind::Data);
            flag(&mut it);
            assert!(check_delete(&scan(), &disk(vec![it.clone()]), &it).is_err());
        }
        for l in ['C', 'D'] {
            let it = item(Some(l), Kind::Data);
            assert!(check_delete(&scan(), &disk(vec![it.clone()]), &it).is_err(), "{l}:");
        }
    }

    #[test]
    fn delete_refuses_the_disk_that_holds_windows_even_for_other_partitions() {
        let other = item(Some('F'), Kind::Data);
        let mut boot = item(Some('C'), Kind::Data);
        boot.offset = 500 << 20;
        let d = disk(vec![other.clone(), boot]);
        assert!(check_delete(&scan(), &d, &other).unwrap_err().contains("Windows"));
        let mut sys = disk(vec![other.clone()]);
        sys.is_system = true;
        assert!(check_delete(&scan(), &sys, &other).unwrap_err().contains("Windows"));
        // A disk with a system partition is also a boot disk, whatever the letters say.
        let mut efi = item(None, Kind::Efi);
        efi.is_system = true;
        efi.offset = 500 << 20;
        assert!(check_delete(&scan(), &disk(vec![other.clone(), efi]), &other).is_err());
    }

    #[test]
    fn delete_accepts_logical_partitions_but_refuses_gaps_and_unavailable_disks() {
        let mut gap = item(None, Kind::Unallocated);
        gap.number = None;
        assert!(check_delete(&scan(), &disk(vec![gap.clone()]), &gap).is_err());
        // A logical partition goes under the same rules as any other (letter, Windows disk...).
        let logical = item(Some('G'), Kind::Logical);
        assert_eq!(check_delete(&scan(), &disk(vec![logical.clone()]), &logical), Ok(()));
        let running = item(Some('D'), Kind::Logical);
        assert!(check_delete(&scan(), &disk(vec![running.clone()]), &running).is_err());
        let it = item(Some('F'), Kind::Data);
        let changes: [fn(&mut Disk); 2] = [|d| d.offline = true, |d| d.read_only = true];
        for change in changes {
            let mut d = disk(vec![it.clone()]);
            change(&mut d);
            assert!(check_delete(&scan(), &d, &it).is_err());
        }
    }

    #[test]
    fn verify_delete_applies_the_same_rules_to_the_scan_it_gets() {
        let it = item(None, Kind::Data);
        let (op, s) = on(&it, OpKind::Delete);
        assert_eq!(verify(&s, &op), Ok(()));
        // The partition turned into something protected since it was queued.
        let mut boot = s.clone();
        boot.disks[0].items[0].is_boot = true;
        assert!(verify(&boot, &op).is_err());
        // The disk is now the one that holds Windows.
        let mut win = s.clone();
        win.disks[0].is_system = true;
        assert!(verify(&win, &op).is_err());
    }

    #[test]
    fn delete_describes_itself_and_asks_for_its_own_word() {
        let mut it = item(Some('F'), Kind::Data);
        it.label = "Fotos".into();
        it.size = 3 * GIB;
        let (op, _) = on(&it, OpKind::Delete);
        assert_eq!(op.describe(), "Eliminar F: Fotos(NTFS), 3 GB (disco 1)");
        assert!(op.is_destructive());
        let (nameless, _) = on(&item(None, Kind::Recovery), OpKind::Delete);
        assert_eq!(nameless.describe(), "Eliminar (Recuperación), 100 MB (disco 1)");

        let label = on(&it, OpKind::Label { label: String::new() }).0;
        let format = on(&it, format_kind()).0;
        assert_eq!(confirm_word(&[]), "");
        assert_eq!(confirm_word(std::slice::from_ref(&label)), "");
        assert_eq!(confirm_word(std::slice::from_ref(&format)), "FORMATEAR");
        assert_eq!(confirm_word(std::slice::from_ref(&op)), "BORRAR");
        assert_eq!(confirm_word(&[format, op.clone(), label]), "BORRAR", "deleting wins over formatting");
        assert!(apply_warning(&[op]).contains("eliminar particiones") && apply_warning(&[]).is_empty());
    }

    #[test]
    fn check_deleted_wants_exactly_the_chosen_partition_gone() {
        let mut other = item(Some('G'), Kind::Data);
        other.offset = 500 << 20;
        let target = item(Some('F'), Kind::Data);
        let d = disk(vec![target.clone(), other.clone()]);
        let op = QueuedOp::on_partition(&d, &target, OpKind::Delete);
        let before = scan_with(d);
        let after = |items: Vec<Item>| scan_with(disk(items));

        assert_eq!(check_deleted(&before, &after(vec![other.clone()]), &op), Ok(()));
        assert!(check_deleted(&before, &after(vec![target.clone(), other.clone()]), &op).unwrap_err().contains("sigue"));
        // Windows took the neighbour as well: that must not go unnoticed.
        assert!(check_deleted(&before, &after(vec![]), &op).unwrap_err().contains("desaparecieron 2"));
        // Another disk lost a partition at the same time.
        let mut two = before.clone();
        let mut elsewhere = disk(vec![item(Some('H'), Kind::Data)]);
        elsewhere.number = 2;
        two.disks.push(elsewhere);
        assert!(check_deleted(&two, &after(vec![other]), &op).is_err());
    }

    #[test]
    fn delete_script_is_the_only_one_that_removes_a_partition_and_is_guarded() {
        assert_eq!(DELETE_SCRIPT.matches("Remove-Partition").count(), 1);
        assert!(!FIND_PARTITION.contains("Remove-"), "the header only looks");
        let whole = format!("{FIND_PARTITION}{DELETE_SCRIPT}");
        for banned in ["Clear-Disk", "Remove-Volume", "Reset-PhysicalDisk", "diskpart", "-RemoveData", "Format-Disk", "Format-Volume", "-Force"] {
            assert!(!whole.contains(banned), "the delete script must not use {banned}");
        }
        // It looks for one exact partition (by disk identity, start, size and letter) before removing it.
        for needed in ["$env:PM_SERIAL", "$env:PM_NAME", "$env:PM_DISK_SIZE", "$env:PM_OFFSET", "$env:PM_SIZE", "$env:PM_LETTER", "-ne 1"] {
            assert!(whole.contains(needed), "missing {needed}");
        }
        let at = |text: &str| whole.find(text).unwrap_or_else(|| panic!("the script lacks {text}"));
        let remove = at("Remove-Partition");
        assert!(at("$found.Count") < remove, "the partition is found and checked before anything is removed");
        // The refusals come before the removal too.
        for guard in ["$d.IsSystem", "$p.IsBoot", "Extended"] {
            assert!(at(guard) < remove, "{guard} is checked after removing");
        }
    }

    /// The extended partition is only ever removed together with the last logical one: it is added to the list
    /// of numbers to remove only when it is the single extended partition and nothing else lies inside it.
    #[test]
    fn delete_script_removes_the_extended_partition_only_when_it_is_left_empty() {
        let script = DELETE_SCRIPT;
        let at = |text: &str| script.find(text).unwrap_or_else(|| panic!("the script lacks {text}"));
        // Only a partition that lies inside the extended one can bring it along (Windows does not call it 'Logical').
        assert!(!script.contains("-eq 'Logical'"));
        assert!(at("$p.Offset -ge $from") < at("$targets += $ext[0]"));
        assert!(script.contains("$ext.Count -eq 1") && script.contains("$inside.Count -eq 0"));
        assert!(at("$inside.Count -eq 0") < at("$targets += $ext[0]"), "the extended one is added after checking it is empty");
        assert!(at("$targets += $ext[0]") < at("Remove-Partition"), "everything to remove is decided before removing");
        // It never removes an extended partition on its own account.
        assert!(at("throw 'Las particiones extendidas") < at("$targets = "));
    }

    /// Runs the real script with a disk number that does not exist: it must fail on the first line, with
    /// nothing touched. (PowerShell reads the Storage cmdlets; no disk is written.)
    #[test]
    fn delete_script_stops_at_a_disk_that_does_not_exist() {
        let it = item(None, Kind::Data);
        let (mut op, _) = on(&it, OpKind::Delete);
        op.disk = 4_000_000;
        let err = run_powershell(&format!("{FIND_PARTITION}{DELETE_SCRIPT}"), &partition_env(&op)).unwrap_err();
        assert!(!err.is_empty() && !err.contains("PowerShell terminó"), "{err}");
    }

    #[test]
    fn partition_values_travel_in_environment_variables() {
        let mut it = item(Some('F'), Kind::Data);
        it.offset = 123 * MIB;
        let d = disk(vec![it.clone()]);
        let env = partition_env(&QueuedOp::on_partition(&d, &it, OpKind::Delete));
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!((get("PM_DISK").as_str(), get("PM_NAME").as_str(), get("PM_SERIAL").as_str()), ("1", "Test", "SN-TEST"));
        assert_eq!(get("PM_DISK_SIZE"), (1u64 << 40).to_string());
        assert_eq!((get("PM_OFFSET"), get("PM_SIZE"), get("PM_LETTER").as_str()), ((123 * MIB).to_string(), (100 * MIB).to_string(), "F"));
        let none = partition_env(&QueuedOp::on_partition(&d, &item(None, Kind::Data), OpKind::Delete));
        assert_eq!(none.iter().find(|(n, _)| *n == "PM_LETTER").unwrap().1, "", "no letter travels as an empty value");
    }

    // ------------------------------------------------------------ creating partitions

    fn scan_with(d: Disk) -> Scan {
        let mut s = scan();
        s.disks = vec![d];
        s
    }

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
        let start = plan::usable_for(d, g, Style::of_disk(&d.style)).unwrap().0;
        CreateSpec {
            disk_style: d.style.clone(),
            style: Style::of_disk(&d.style),
            gap_offset: g.offset,
            gap_size: g.size,
            volumes: vec![vol(start, 10 * GIB, Some('E')), vol(start + 10 * GIB, 5 * GIB, Some('G'))],
        }
    }

    fn create_op(d: &Disk) -> QueuedOp {
        QueuedOp::create(d, spec_for(d))
    }

    /// Create operation on `d` with the plan tweaked by `change`.
    fn create_op_with(d: &Disk, change: impl FnOnce(&mut CreateSpec)) -> QueuedOp {
        let mut spec = spec_for(d);
        change(&mut spec);
        QueuedOp::create(d, spec)
    }

    #[test]
    fn create_describes_itself_and_asks_for_the_confirmation_word() {
        let op = create_op(&blank_disk());
        assert_eq!(op.describe(), "Crear 2 particiones en el disco 1 (GPT): E: NTFS 10 GB, G: NTFS 5 GB");
        assert!(op.is_destructive());
        assert_eq!(op.target.kind, Kind::Unallocated, "it acts on a gap, not on a partition");
        assert_eq!((op.target.offset, op.target.letter), (MIB, None));
        let one = create_op_with(&blank_disk(), |s| {
            s.volumes.truncate(1);
            s.volumes[0].letter = None;
        });
        assert_eq!(one.describe(), "Crear 1 partición en el disco 1 (GPT): sin letra NTFS 10 GB");
    }

    #[test]
    fn apply_warning_depends_on_what_is_queued() {
        let d = disk_with_one_partition();
        let it = d.items[0].clone();
        let create = create_op(&d);
        let format = QueuedOp::on_partition(&d, &it, format_kind());
        let label = QueuedOp::on_partition(&d, &it, OpKind::Label { label: String::new() });
        assert_eq!(apply_warning(&[]), "");
        assert_eq!(apply_warning(std::slice::from_ref(&label)), "");
        assert!(apply_warning(std::slice::from_ref(&create)).contains("tabla de particiones"));
        assert!(apply_warning(&[create, format]).contains("irreversible"));
        assert!(apply_warning(&[label]).is_empty());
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
    fn set_style_flips_an_empty_disk_to_the_other_style() {
        for (style, from, to) in [("MBR", Style::Mbr, Style::Gpt), ("GPT", Style::Gpt, Style::Mbr)] {
            let mut d = blank_disk();
            d.style = style.into();
            assert_eq!(check_set_style(&scan_with(d.clone()), &d), Ok((from, to)), "{style}");
            let op = QueuedOp::set_style(&d, from, to);
            assert!(verify(&scan_with(d.clone()), &op).is_ok(), "{style}");
            assert_eq!(op.describe(), format!("Inicializar el disco 1 como {}", to.name()));
            assert!(!op.is_destructive(), "an empty disk loses nothing");
        }
        let mut d = blank_disk();
        d.style = "MBR".into();
        assert_eq!(set_style_text(&d), "Inicializar a GPT");
        d.style = "GPT".into();
        assert_eq!(set_style_text(&d), "Inicializar a MBR");
        d.style = "RAW".into();
        assert_eq!(set_style_text(&d), "Inicializar disco");
    }

    #[test]
    fn set_style_leaves_out_what_is_not_an_empty_initialized_disk() {
        // Any partition, a disk that is not initialized, one that is offline or read-only, and the Windows disk.
        let used = disk_with_one_partition();
        assert!(check_set_style(&scan_with(used.clone()), &used).unwrap_err().contains("particiones"));
        let mut raw = blank_disk();
        raw.style = "RAW".into();
        assert!(check_set_style(&scan_with(raw.clone()), &raw).unwrap_err().contains("no está inicializado"));
        for change in [|d: &mut Disk| d.offline = true, |d: &mut Disk| d.read_only = true] {
            let mut d = blank_disk();
            change(&mut d);
            assert!(check_set_style(&scan_with(d.clone()), &d).is_err());
        }
        let mut windows = blank_disk();
        windows.is_system = true;
        assert!(check_set_style(&scan_with(windows.clone()), &windows).unwrap_err().contains("Windows"));
        let mut boot = disk_with_one_partition();
        boot.items[0].is_boot = true;
        assert!(check_set_style(&scan_with(boot.clone()), &boot).is_err());
    }

    #[test]
    fn the_reserved_partition_of_an_empty_gpt_disk_does_not_count_as_a_partition() {
        let mut d = blank_disk();
        let mut msr = item(None, Kind::Msr);
        msr.offset = 17_408;
        msr.size = 16 * MIB - 17_408;
        d.items.insert(0, msr);
        assert_eq!(check_set_style(&scan_with(d.clone()), &d), Ok((Style::Gpt, Style::Mbr)));
        // With anything else next to it, it does.
        let mut with_data = d.clone();
        with_data.items.insert(1, item(Some('E'), Kind::Data));
        assert!(check_set_style(&scan_with(with_data.clone()), &with_data).is_err());
    }

    #[test]
    fn a_queued_set_style_is_refused_once_the_disk_is_not_as_it_was() {
        let mut d = blank_disk();
        d.style = "MBR".into();
        let op = QueuedOp::set_style(&d, Style::Mbr, Style::Gpt);
        // Someone already converted it, or put a partition on it, or it is another disk.
        let mut now_gpt = d.clone();
        now_gpt.style = "GPT".into();
        assert!(verify(&scan_with(now_gpt), &op).is_err());
        let mut used = disk_with_one_partition();
        used.style = "MBR".into();
        assert!(verify(&scan_with(used), &op).is_err());
        let mut other = d.clone();
        other.serial = "OTHER".into();
        assert!(verify(&scan_with(other), &op).unwrap_err().contains("cambió"));
    }

    #[test]
    fn the_style_after_check_wants_the_new_table_and_nothing_else_on_the_disk() {
        let mut d = blank_disk();
        d.style = "MBR".into();
        assert!(check_style_done(&scan_with(d.clone()), 1, Style::Mbr).is_ok());
        assert!(check_style_done(&scan_with(d.clone()), 1, Style::Gpt).unwrap_err().contains("MBR"));
        assert!(check_style_done(&scan_with(d), 2, Style::Mbr).is_err(), "the disk is gone");
        let used = disk_with_one_partition();
        assert!(check_style_done(&scan_with(used), 1, Style::Gpt).is_err());
    }

    #[test]
    fn style_script_only_switches_the_table_and_gets_everything_from_the_environment() {
        for banned in ["Clear-Disk", "Remove-Partition", "Remove-Volume", "Reset-PhysicalDisk", "diskpart", "-RemoveData", "Format-Disk", "New-Partition"] {
            assert!(!STYLE_SCRIPT.contains(banned), "the script must not use {banned}");
        }
        assert_eq!(STYLE_SCRIPT.matches("Set-Disk").count(), 1);
        for needed in ["$env:PM_SERIAL", "$env:PM_NAME", "$env:PM_DISK_SIZE", "$env:PM_DISK_STYLE", "$env:PM_STYLE", "IsSystem"] {
            assert!(STYLE_SCRIPT.contains(needed), "the script must check {needed}");
        }
        // It looks at the partitions before it switches, so a disk with data is never rewritten.
        let at = |s: &str| STYLE_SCRIPT.find(s).unwrap_or_else(|| panic!("missing {s}"));
        assert!(at("Get-Partition") < at("Set-Disk"));
        let d = blank_disk();
        let env = style_env(&QueuedOp::set_style(&d, Style::Gpt, Style::Mbr), Style::Gpt, Style::Mbr);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!((get("PM_DISK_STYLE").as_str(), get("PM_STYLE").as_str(), get("PM_SERIAL").as_str()), ("GPT", "MBR", "SN-TEST"));
    }

    #[test]
    fn creation_values_travel_in_environment_variables_as_json() {
        let d = blank_disk();
        let mut spec = spec_for(&d);
        spec.volumes[0].label = "Año \"2024\"".into();
        spec.volumes[1].letter = None;
        let env = create_env(&QueuedOp::create(&d, spec.clone()), &spec);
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

    /// The other scripts that change a partition do not delete or wipe either.
    #[test]
    fn only_the_delete_script_removes_partitions() {
        for banned in ["Clear-Disk", "Remove-Partition", "Remove-Volume", "Reset-PhysicalDisk", "diskpart", "-RemoveData", "Format-Disk"] {
            assert!(!FIND_PARTITION.contains(banned), "the header must not use {banned}");
        }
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
            let env = create_env(&QueuedOp::create(&d, s.clone()), &s);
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

    /// Operation on the partition `item` (with letter F:) and what a later scan would see.
    fn done(kind: OpKind, change: impl FnOnce(&mut Item)) -> (QueuedOp, Scan) {
        let before = item(Some('F'), Kind::Data);
        let op = QueuedOp::on_partition(&disk(vec![before.clone()]), &before, kind);
        let mut after = before;
        change(&mut after);
        (op, scan_with(disk(vec![after])))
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
