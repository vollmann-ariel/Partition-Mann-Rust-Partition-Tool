//! Diseño de particiones nuevas: reparte un bloque de espacio sin asignar entre una o
//! varias particiones (diálogos «Dividir disco» y «Crear partición», que comparten todo).
//! Es solo cálculo: no escribe nada en ningún disco.
//!
//! Todas las posiciones y tamaños son múltiplos de 1 MiB (la alineación habitual de
//! Windows). Las posiciones del plan son relativas al inicio de la zona.

use crate::disks::{Disk, Item, Kind};
use crate::ops;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
/// Tamaño mínimo de una partición nueva.
pub const MIN_PART: u64 = 32 * MIB;
/// Particiones que se reparten de una vez (la tira del diálogo tiene que caber).
pub const MAX_PARTS: usize = 8;
/// FAT32 no admite volúmenes muy pequeños y Windows no formatea más de 32 GB con él.
pub const FAT32_MIN: u64 = 64 * MIB;
pub const FAT32_MAX: u64 = 32 * GIB;
/// Se deja libre el último MiB del disco (copia de seguridad de la tabla GPT).
const TAIL: u64 = MIB;
/// Al pasar un disco vacío a GPT, Windows añade una partición reservada de Microsoft que ocupa
/// desde el inicio de la tabla hasta los 16 MiB. Comprobado en un disco real: con una primera
/// partición en 1 MiB, `New-Partition` falla con «el desplazamiento no es válido».
pub const GPT_RESERVED: u64 = 16 * MIB;
/// Una zona libre menor que esto no merece repartirse.
const MIN_AREA: u64 = 2 * MIN_PART;
/// Primarias que admite una tabla MBR.
const MBR_PRIMARIES: usize = 4;

/// Tamaños de clúster que se ofrecen: (texto, bytes). 0 = lo decide Windows.
pub const CLUSTERS: [(&str, u32); 9] = [
    ("Automático", 0),
    ("512 B", 512),
    ("1 KB", 1024),
    ("2 KB", 2048),
    ("4 KB", 4096),
    ("8 KB", 8192),
    ("16 KB", 16384),
    ("32 KB", 32768),
    ("64 KB", 65536),
];

fn round_mib(v: u64) -> u64 {
    v.saturating_add(MIB / 2) / MIB * MIB
}
fn floor_mib(v: u64) -> u64 {
    v / MIB * MIB
}
fn ceil_mib(v: u64) -> u64 {
    v.div_ceil(MIB) * MIB
}

// ---------------------------------------------------------------- tipos

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Gpt,
    Mbr,
}

impl Style {
    pub const fn name(self) -> &'static str {
        match self {
            Style::Gpt => "GPT",
            Style::Mbr => "MBR",
        }
    }

    pub fn parse(s: &str) -> Option<Style> {
        match s.trim().to_ascii_uppercase().as_str() {
            "GPT" => Some(Style::Gpt),
            "MBR" => Some(Style::Mbr),
            _ => None,
        }
    }

    /// Estilo con el que queda un disco: el que ya tiene, o GPT si aún no está inicializado.
    pub fn of_disk(style: &str) -> Style {
        if style.eq_ignore_ascii_case("MBR") { Style::Mbr } else { Style::Gpt }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartType {
    Primary,
    Logical,
}

impl PartType {
    pub const fn name(self) -> &'static str {
        match self {
            PartType::Primary => "Primaria",
            PartType::Logical => "Lógica",
        }
    }

    pub fn parse(s: &str) -> Option<PartType> {
        match s.trim() {
            "Primaria" => Some(PartType::Primary),
            "Lógica" => Some(PartType::Logical),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct NewPart {
    /// Posición dentro de la zona.
    pub start: u64,
    pub size: u64,
    pub letter: Option<char>,
    pub label: String,
    pub fs: String,
    pub kind: PartType,
    /// Bytes por clúster; 0 = automático.
    pub cluster: u32,
}

impl NewPart {
    fn blank() -> NewPart {
        NewPart {
            start: 0,
            size: 0,
            letter: None,
            label: String::new(),
            fs: "NTFS".into(),
            kind: PartType::Primary,
            cluster: 0,
        }
    }

    /// Como en la lista de particiones: "E: Datos(NTFS)"; sin letra, "*: (NTFS)".
    pub fn title(&self) -> String {
        match self.letter {
            Some(l) => format!("{l}: {}({})", self.label, self.fs),
            None => format!("*: {}({})", self.label, self.fs),
        }
    }
}

/// Un tramo de la zona, en orden: hueco o partición (índice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seg {
    Gap(u64),
    Part(usize),
}

// ---------------------------------------------------------------- plan

#[derive(Clone, Debug)]
pub struct Plan {
    pub total: u64,
    pub style: Style,
    pub parts: Vec<NewPart>,
    /// Letras libres en el sistema; el plan solo reparte entre estas.
    available: Vec<char>,
    /// Particiones primarias que el disco ya tiene (cuentan para el límite de MBR).
    existing_primaries: usize,
}

fn equal_sizes(total: u64, n: usize) -> Vec<u64> {
    let n = n.max(1);
    let base = floor_mib(total / n as u64);
    let mut v = vec![base; n - 1];
    v.push(total - base * (n as u64 - 1));
    v
}

impl Plan {
    pub fn new(total: u64, style: Style, n: usize, available: Vec<char>, existing_primaries: usize) -> Plan {
        let mut plan = Plan { total: floor_mib(total), style, parts: Vec::new(), available, existing_primaries };
        plan.set_count(n);
        plan
    }

    pub fn max_count(&self) -> usize {
        usize::try_from(self.total / MIN_PART).unwrap_or(MAX_PARTS).clamp(1, MAX_PARTS)
    }

    pub fn count(&self) -> usize {
        self.parts.len()
    }

    /// Reparte la zona en `n` partes iguales. Conserva el formato, etiqueta, etc. de las que ya
    /// existían; las nuevas toman la siguiente letra libre.
    pub fn set_count(&mut self, n: usize) {
        let n = n.clamp(1, self.max_count());
        let old = std::mem::take(&mut self.parts);
        let mut start = 0;
        for (i, size) in equal_sizes(self.total, n).into_iter().enumerate() {
            let mut p = old.get(i).cloned().unwrap_or_else(NewPart::blank);
            p.start = start;
            p.size = size;
            start += size;
            self.parts.push(p);
        }
        let mut used: Vec<char> = self.parts.iter().filter_map(|p| p.letter).collect();
        for p in self.parts.iter_mut().skip(old.len()) {
            p.letter = self.available.iter().copied().find(|c| !used.contains(c));
            used.extend(p.letter);
        }
    }

    pub fn end(&self, i: usize) -> u64 {
        self.parts[i].start + self.parts[i].size
    }

    /// Hasta dónde puede crecer por la izquierda (fin de la anterior).
    pub fn lo(&self, i: usize) -> u64 {
        if i == 0 { 0 } else { self.end(i - 1) }
    }

    /// Hasta dónde puede crecer por la derecha (inicio de la siguiente).
    pub fn hi(&self, i: usize) -> u64 {
        self.parts.get(i + 1).map_or(self.total, |p| p.start)
    }

    /// Espacio sin asignar justo antes de la partición.
    pub fn before(&self, i: usize) -> u64 {
        self.parts[i].start - self.lo(i)
    }

    /// Espacio sin asignar justo después de la partición.
    pub fn after(&self, i: usize) -> u64 {
        self.hi(i) - self.end(i)
    }

    /// Mueve el borde izquierdo (cambia el tamaño). No pasa de la vecina ni deja menos del mínimo.
    pub fn set_left(&mut self, i: usize, to: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (lo, end) = (self.lo(i), self.end(i));
        let max = end.saturating_sub(MIN_PART).max(lo);
        let s = round_mib(to).clamp(lo, max);
        self.parts[i].start = s;
        self.parts[i].size = end - s;
    }

    /// Mueve el borde derecho (cambia el tamaño).
    pub fn set_right(&mut self, i: usize, to: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (start, hi) = (self.parts[i].start, self.hi(i));
        let min = (start + MIN_PART).min(hi);
        let e = round_mib(to).clamp(min, hi);
        self.parts[i].size = e - start;
    }

    /// Desplaza la partición sin cambiar su tamaño.
    pub fn move_to(&mut self, i: usize, to: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (lo, hi, size) = (self.lo(i), self.hi(i), self.parts[i].size);
        let max = hi.saturating_sub(size).max(lo);
        self.parts[i].start = round_mib(to).clamp(lo, max);
    }

    /// Fija el tamaño: crece primero hacia la derecha y, si no hay sitio, hacia la izquierda.
    pub fn set_size(&mut self, i: usize, size: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (lo, hi) = (self.lo(i), self.hi(i));
        let room = hi - lo;
        let size = round_mib(size).clamp(MIN_PART.min(room), room);
        if self.parts[i].start + size > hi {
            self.parts[i].start = hi - size;
        }
        self.parts[i].size = size;
    }

    pub fn set_before(&mut self, i: usize, gap: u64) {
        if i < self.parts.len() {
            self.set_left(i, self.lo(i).saturating_add(gap));
        }
    }

    pub fn set_after(&mut self, i: usize, gap: u64) {
        if i < self.parts.len() {
            self.set_right(i, self.hi(i).saturating_sub(gap));
        }
    }

    /// Letras que puede elegir la partición `i`: las libres que no usa otra partición del plan.
    pub fn letters_for(&self, i: usize) -> Vec<char> {
        self.available
            .iter()
            .copied()
            .filter(|c| {
                self.parts[i].letter == Some(*c) || !self.parts.iter().any(|p| p.letter == Some(*c))
            })
            .collect()
    }

    pub fn set_letter(&mut self, i: usize, letter: Option<char>) {
        if i >= self.parts.len() {
            return;
        }
        if letter.is_some_and(|l| !self.letters_for(i).contains(&l)) {
            return;
        }
        self.parts[i].letter = letter;
    }

    pub fn set_label(&mut self, i: usize, label: &str) {
        if let Some(p) = self.parts.get_mut(i) {
            p.label = label.to_string();
        }
    }

    pub fn set_fs(&mut self, i: usize, fs: &str) {
        if let Some(p) = self.parts.get_mut(i)
            && ops::FS_LIST.contains(&fs)
        {
            p.fs = fs.to_string();
        }
    }

    pub fn set_kind(&mut self, i: usize, kind: PartType) {
        if let Some(p) = self.parts.get_mut(i)
            && (kind == PartType::Primary || self.style == Style::Mbr)
        {
            p.kind = kind;
        }
    }

    pub fn set_cluster(&mut self, i: usize, bytes: u32) {
        if let Some(p) = self.parts.get_mut(i)
            && CLUSTERS.iter().any(|(_, b)| *b == bytes)
        {
            p.cluster = bytes;
        }
    }

    /// Cambia el estilo de tabla. GPT no tiene particiones lógicas.
    pub fn set_style(&mut self, style: Style) {
        self.style = style;
        if style == Style::Gpt {
            for p in &mut self.parts {
                p.kind = PartType::Primary;
            }
        }
    }

    /// Tramos en orden (huecos y particiones), para dibujar la tira.
    pub fn segments(&self) -> Vec<Seg> {
        let mut v = Vec::new();
        let mut cursor = 0;
        for (i, p) in self.parts.iter().enumerate() {
            if p.start > cursor {
                v.push(Seg::Gap(p.start - cursor));
            }
            v.push(Seg::Part(i));
            cursor = p.start + p.size;
        }
        if self.total > cursor {
            v.push(Seg::Gap(self.total - cursor));
        }
        v
    }

    /// "La partición" si solo hay una; si hay varias, "La partición 2 (H:)".
    fn who(&self, i: usize) -> String {
        if self.parts.len() == 1 {
            return "La partición".into();
        }
        match self.parts[i].letter {
            Some(l) => format!("La partición {} ({l}:)", i + 1),
            None => format!("La partición {}", i + 1),
        }
    }

    /// Problemas que impiden aceptar el plan. Vacío = todo en orden.
    pub fn issues(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (i, p) in self.parts.iter().enumerate() {
            let who = self.who(i);
            if p.size < MIN_PART {
                v.push(format!("{who} es demasiado pequeña (mínimo {} MB).", MIN_PART / MIB));
            }
            if p.fs == "FAT32" {
                if p.size < FAT32_MIN {
                    v.push(format!("{who} es demasiado pequeña para FAT32 (mínimo {} MB).", FAT32_MIN / MIB));
                }
                if p.size > FAT32_MAX {
                    v.push(format!("{who} es demasiado grande para FAT32: Windows solo formatea hasta {} GB; usa NTFS o exFAT.", FAT32_MAX / GIB));
                }
            }
            if let Err(e) = ops::validate_label(&p.fs, &p.label) {
                v.push(if self.parts.len() == 1 { e } else { format!("{who}: {e}") });
            }
        }
        if self.style == Style::Mbr {
            let primaries = self.existing_primaries + self.parts.iter().filter(|p| p.kind == PartType::Primary).count();
            if primaries > MBR_PRIMARIES {
                v.push(format!("MBR admite {MBR_PRIMARIES} particiones primarias como máximo: pon alguna como lógica o usa GPT."));
            }
        }
        v
    }

    /// La operación real que corresponde a este plan, o por qué todavía no puede aplicarse.
    /// Es el único sitio que decide qué se escribe de verdad en el disco.
    pub fn to_spec(&self, area: &Area, disk: &Disk) -> Result<ops::CreateSpec, String> {
        if let Some(problem) = self.issues().into_iter().next() {
            return Err(problem);
        }
        if self.parts.iter().any(|p| p.kind == PartType::Logical) {
            return Err("Las particiones lógicas todavía no se pueden crear de verdad: elige «Primaria».".into());
        }
        Ok(ops::CreateSpec {
            disk_name: disk.name.clone(),
            disk_serial: disk.serial.clone(),
            disk_size: disk.size,
            disk_style: disk.style.clone(),
            style: self.style,
            gap_offset: area.raw_offset,
            gap_size: area.raw_size,
            volumes: self
                .parts
                .iter()
                .map(|p| ops::NewVolume {
                    offset: area.offset + p.start,
                    size: p.size,
                    letter: p.letter,
                    label: p.label.trim().to_string(),
                    fs: p.fs.clone(),
                    cluster: p.cluster,
                })
                .collect(),
        })
    }
}

// ---------------------------------------------------------------- zona libre

/// Bloque de espacio sin asignar que se va a repartir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Area {
    pub disk: u32,
    /// Inicio y tamaño utilizables (alineados a 1 MiB).
    pub offset: u64,
    pub size: u64,
    /// Inicio y tamaño del hueco tal como salieron del análisis; sirven para reconocerlo.
    pub raw_offset: u64,
    pub raw_size: u64,
    pub style: Style,
    /// El disco no tiene ninguna partición: puede elegirse otro estilo de tabla.
    pub empty_disk: bool,
    /// Primarias que ya tiene el disco.
    pub existing_primaries: usize,
}

/// Parte utilizable de un hueco sin asignar, como (inicio, tamaño): se alinea a 1 MiB hacia
/// dentro y, si el hueco llega al final del disco, se deja libre el último MiB (copia de la
/// tabla GPT). En un disco vacío que todavía no es GPT también se dejan libres los primeros
/// 16 MiB, porque Windows los reserva si luego se elige GPT. `None` si no es un hueco o queda
/// demasiado pequeño.
pub fn usable(disk: &Disk, it: &Item) -> Option<(u64, u64)> {
    if it.kind != Kind::Unallocated {
        return None;
    }
    let mut start = ceil_mib(it.offset);
    let empty = disk.items.iter().all(|i| i.kind == Kind::Unallocated);
    if empty && !disk.style.eq_ignore_ascii_case("GPT") {
        start = start.max(GPT_RESERVED);
    }
    let mut end = it.offset + it.size;
    if end >= disk.size {
        end = end.saturating_sub(TAIL);
    }
    let size = floor_mib(end).checked_sub(start)?;
    (size >= MIN_AREA).then_some((start, size))
}

/// Particiones primarias que ya tiene el disco. La de recuperación cuenta, y las lógicas
/// cuentan como una sola (la extendida que las contiene).
pub fn primaries(disk: &Disk) -> usize {
    disk.items.iter().filter(|i| matches!(i.kind, Kind::Primary | Kind::Recovery)).count()
        + usize::from(disk.items.iter().any(|i| i.kind == Kind::Logical))
}

/// Elige qué hueco dividir: el que se pide (por su posición) o, si no, el mayor.
pub fn find_area(disk: &Disk, prefer: Option<u64>) -> Result<Area, String> {
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    let blocks: Vec<(&Item, u64, u64)> =
        disk.items.iter().filter_map(|it| usable(disk, it).map(|(s, z)| (it, s, z))).collect();
    let chosen = prefer
        .and_then(|off| blocks.iter().find(|(it, _, _)| it.offset == off))
        .or_else(|| blocks.iter().max_by_key(|(_, _, size)| *size))
        .ok_or_else(|| format!("No hay espacio sin asignar suficiente en este disco (hacen falta {} MB como mínimo).", MIN_AREA / MIB))?;
    let (it, offset, size) = *chosen;
    Ok(Area {
        disk: disk.number,
        offset,
        size,
        raw_offset: it.offset,
        raw_size: it.size,
        style: Style::of_disk(&disk.style),
        empty_disk: !disk.items.iter().any(|i| i.kind != Kind::Unallocated),
        existing_primaries: primaries(disk),
    })
}

// ---------------------------------------------------------------- texto

/// Lee un tamaño escrito a mano: "223,57", "223.57 GB", "512 MB", "1,5 TB". Sin unidad = GB.
pub fn parse_size(text: &str) -> Option<u64> {
    let t = text.trim().to_lowercase().replace([' ', '\u{a0}'], "");
    let cut = t.find(|c: char| c.is_alphabetic()).unwrap_or(t.len());
    let (num, unit) = t.split_at(cut);
    let mult = match unit {
        "" | "g" | "gb" | "gib" => GIB,
        "m" | "mb" | "mib" => MIB,
        "t" | "tb" | "tib" => GIB * 1024,
        _ => return None,
    };
    let num = match (num.rfind('.'), num.rfind(',')) {
        // Con los dos signos, el último es el decimal y el otro separa miles.
        (Some(d), Some(c)) if d > c => num.replace(',', ""),
        (Some(_), Some(_)) => num.replace('.', "").replace(',', "."),
        (None, Some(_)) => num.replace(',', "."),
        // Varios puntos solos: separadores de miles.
        (Some(_), None) if num.matches('.').count() > 1 => num.replace('.', ""),
        _ => num.to_string(),
    };
    let v: f64 = num.parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| (v * mult as f64).round() as u64)
}

/// Texto de los campos de tamaño: "223,57 GB"; el cero se muestra como "0 GB".
pub fn field_size(bytes: u64) -> String {
    if bytes == 0 { "0 GB".into() } else { crate::disks::fmt_bytes(bytes) }
}

/// Paso de las flechas de un campo de tamaño: 1 GB en discos grandes, 16 MB en pequeños.
pub fn step_for(total: u64) -> u64 {
    if total >= 16 * GIB { GIB } else { 16 * MIB }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 447 * GIB + 130 * MIB;

    fn plan(n: usize) -> Plan {
        Plan::new(TOTAL, Style::Gpt, n, vec!['E', 'H', 'I', 'J'], 0)
    }

    fn covers_everything(p: &Plan) -> bool {
        let sum: u64 = p.segments().iter().map(|s| match s {
            Seg::Gap(g) => *g,
            Seg::Part(i) => p.parts[*i].size,
        }).sum();
        sum == p.total
    }

    #[test]
    fn equal_split_covers_the_whole_area_in_mib_steps() {
        for n in 1..=MAX_PARTS {
            let p = plan(n);
            assert_eq!(p.count(), n);
            assert!(covers_everything(&p));
            assert!(p.parts.iter().all(|x| x.start % MIB == 0 && x.size % MIB == 0));
            assert!(p.segments().iter().all(|s| matches!(s, Seg::Part(_))), "sin huecos al repartir");
            assert_eq!(p.parts[0].start, 0);
        }
        let p = plan(2);
        assert!(p.parts[1].size >= p.parts[0].size && p.parts[1].size - p.parts[0].size < 2 * MIB);
    }

    #[test]
    fn count_is_limited_by_minimum_size() {
        let p = Plan::new(100 * MIB, Style::Gpt, 8, vec![], 0);
        assert_eq!(p.max_count(), 3);
        assert_eq!(p.count(), 3);
        assert_eq!(plan(99).count(), MAX_PARTS);
        assert_eq!(plan(0).count(), 1);
    }

    #[test]
    fn letters_follow_free_order_and_survive_count_changes() {
        let mut p = plan(2);
        assert_eq!(p.parts[0].letter, Some('E'));
        assert_eq!(p.parts[1].letter, Some('H'));
        p.set_label(0, "Datos");
        p.set_fs(1, "exFAT");
        p.set_count(3);
        assert_eq!(p.parts[2].letter, Some('I'));
        assert_eq!(p.parts[0].label, "Datos");
        assert_eq!(p.parts[1].fs, "exFAT");
        p.set_count(1);
        p.set_count(3);
        assert_eq!(p.parts.iter().map(|x| x.letter).collect::<Vec<_>>(), [Some('E'), Some('H'), Some('I')]);
    }

    #[test]
    fn without_free_letters_partitions_get_none() {
        let p = Plan::new(TOTAL, Style::Gpt, 3, vec!['E'], 0);
        assert_eq!(p.parts.iter().map(|x| x.letter).collect::<Vec<_>>(), [Some('E'), None, None]);
    }

    #[test]
    fn letters_are_unique_inside_the_plan() {
        let mut p = plan(2);
        p.set_letter(1, Some('E')); // ya la usa la primera: se ignora
        assert_eq!(p.parts[1].letter, Some('H'));
        assert!(!p.letters_for(1).contains(&'E'));
        assert!(p.letters_for(1).contains(&'H'));
        p.set_letter(1, Some('J'));
        assert_eq!(p.parts[1].letter, Some('J'));
        p.set_letter(1, None);
        assert_eq!(p.parts[1].letter, None);
        p.set_letter(1, Some('Z')); // no está libre en el sistema
        assert_eq!(p.parts[1].letter, None);
    }

    #[test]
    fn dragging_edges_makes_gaps_like_the_reference_flow() {
        let mut p = plan(2);
        let range = p.hi(0) - p.lo(0);
        p.set_before(0, 16 * GIB + 90 * MIB);
        p.set_after(0, 33 * GIB + 50 * MIB);
        assert_eq!(p.before(0), 16 * GIB + 90 * MIB);
        assert_eq!(p.after(0), 33 * GIB + 50 * MIB);
        assert_eq!(p.before(0) + p.parts[0].size + p.after(0), range);
        assert!(covers_everything(&p));
        assert_eq!(
            p.segments().iter().map(|s| matches!(s, Seg::Gap(_))).collect::<Vec<_>>(),
            [true, false, true, false]
        );
        // El hueco de después de la primera es el de antes de la segunda.
        assert_eq!(p.before(1), p.after(0));
    }

    #[test]
    fn edges_never_cross_neighbours_or_the_minimum() {
        let mut p = plan(3);
        // Se abre un hueco por cada lado y se intenta pasar de largo hacia las vecinas.
        p.set_left(1, p.parts[1].start + 10 * GIB);
        p.set_right(1, p.end(1) - 10 * GIB);
        assert!(p.before(1) >= 10 * GIB && p.after(1) >= 10 * GIB);
        p.set_left(1, 0);
        assert_eq!(p.parts[1].start, p.end(0), "no invade a la anterior");
        p.set_right(1, p.total);
        assert_eq!(p.end(1), p.parts[2].start, "no invade a la siguiente");
        assert_eq!((p.before(1), p.after(1)), (0, 0));
        // Y hacia dentro, nunca por debajo del mínimo.
        p.set_left(1, u64::MAX / 2);
        assert_eq!(p.parts[1].size, MIN_PART);
        p.set_right(1, 0);
        assert_eq!(p.parts[1].size, MIN_PART);
        assert!(covers_everything(&p));
    }

    #[test]
    fn moving_keeps_size_and_stays_inside_the_range() {
        let mut p = plan(2);
        p.set_size(0, 100 * GIB);
        let size = p.parts[0].size;
        p.move_to(0, 50 * GIB);
        assert_eq!(p.parts[0].size, size);
        assert_eq!(p.parts[0].start, 50 * GIB);
        p.move_to(0, p.total);
        assert_eq!(p.end(0), p.parts[1].start);
        p.move_to(0, 0);
        assert_eq!(p.parts[0].start, 0);
    }

    #[test]
    fn size_grows_right_first_then_left() {
        let mut p = plan(2);
        p.set_size(1, 100 * GIB); // encoge por la derecha
        assert_eq!(p.parts[1].size, 100 * GIB);
        assert_eq!(p.after(1), p.total - p.end(1));
        let before = p.before(1);
        assert_eq!(before, 0);
        p.set_size(1, 150 * GIB); // crece a la derecha mientras haya hueco
        assert_eq!(p.parts[1].size, 150 * GIB);
        assert_eq!(p.before(1), 0);
        p.set_size(1, p.total); // más de lo que cabe: se queda con todo el tramo
        assert_eq!(p.parts[1].size, p.total - p.end(0));
        // Con hueco por la izquierda y ninguno por la derecha, crece hacia la izquierda.
        let mut q = plan(2);
        q.set_size(1, 100 * GIB);
        q.move_to(1, q.total); // pegada a la derecha
        assert_eq!(q.after(1), 0);
        assert!(q.before(1) > 0);
        let end = q.end(1);
        q.set_size(1, 150 * GIB);
        assert_eq!(q.end(1), end);
        assert_eq!(q.parts[1].size, 150 * GIB);
    }

    #[test]
    fn operations_on_missing_partition_do_nothing() {
        let mut p = plan(2);
        let before = p.clone();
        p.set_left(9, 0);
        p.set_right(9, 0);
        p.set_size(9, 1);
        p.move_to(9, 1);
        p.set_before(9, 1);
        p.set_after(9, 1);
        p.set_letter(9, None);
        assert_eq!(format!("{p:?}"), format!("{before:?}"));
    }

    #[test]
    fn issues_catch_bad_formats_labels_and_mbr_limits() {
        assert!(plan(3).issues().is_empty());

        let mut p = plan(1);
        p.set_fs(0, "FAT32");
        assert!(p.issues().iter().any(|e| e.contains("FAT32")), "FAT32 por encima de 32 GB");
        assert!(p.issues().iter().all(|e| !e.contains("::")), "sin dobles dos puntos");
        p.set_size(0, 20 * GIB);
        assert!(p.issues().is_empty());
        p.set_label(0, "una etiqueta demasiado larga");
        assert!(!p.issues().is_empty());

        // Con varias particiones el aviso dice de cuál habla.
        let mut two = plan(2);
        two.set_label(1, "una etiqueta de más de treinta y dos caracteres");
        assert!(two.issues().iter().any(|e| e.starts_with("La partición 2 (H:): ")));
        let mut m = Plan::new(TOTAL, Style::Mbr, 5, vec!['E'], 0);
        assert!(m.issues().iter().any(|e| e.contains("MBR")));
        m.set_kind(4, PartType::Logical);
        assert!(m.issues().is_empty());
        let m2 = Plan::new(TOTAL, Style::Mbr, 3, vec![], 2);
        assert!(m2.issues().iter().any(|e| e.contains("MBR")), "cuentan las primarias que ya hay");
    }

    #[test]
    fn gpt_has_no_logical_partitions() {
        let mut p = plan(2);
        p.set_kind(0, PartType::Logical);
        assert_eq!(p.parts[0].kind, PartType::Primary);
        p.set_style(Style::Mbr);
        p.set_kind(0, PartType::Logical);
        assert_eq!(p.parts[0].kind, PartType::Logical);
        p.set_style(Style::Gpt);
        assert_eq!(p.parts[0].kind, PartType::Primary);
    }

    #[test]
    fn size_text_is_understood() {
        assert_eq!(parse_size("223,57"), Some((223.57 * GIB as f64).round() as u64));
        assert_eq!(parse_size("223.57 GB"), parse_size("223,57"));
        assert_eq!(parse_size("512 MB"), Some(512 * MIB));
        assert_eq!(parse_size("1,5 TB"), Some(GIB * 1536));
        assert_eq!(parse_size("2 g"), Some(2 * GIB));
        assert_eq!(parse_size("1.024,5 MB"), Some((1024.5 * MIB as f64).round() as u64));
        assert_eq!(parse_size("1.024.000 MB"), Some(1_024_000 * MIB));
        assert_eq!(parse_size("0"), Some(0));
        for bad in ["", "abc", "-3", "12 kb", "1,2,3", "NaN", "inf"] {
            assert_eq!(parse_size(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn field_text() {
        assert_eq!(field_size(0), "0 GB");
        assert_eq!(field_size(223 * GIB + GIB / 2), "223,5 GB");
        assert_eq!(field_size(512 * MIB), "512 MB");
        assert_eq!(step_for(447 * GIB), GIB);
        assert_eq!(step_for(100 * MIB), 16 * MIB);
    }

    // ---- zona libre

    fn item(kind: Kind, offset: u64, size: u64) -> Item {
        Item {
            number: (kind != Kind::Unallocated).then_some(1),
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
        }
    }

    fn disk(size: u64, style: &str, items: Vec<Item>) -> Disk {
        Disk {
            number: 0,
            name: "Prueba".into(),
            size,
            style: style.into(),
            bus: "SATA".into(),
            serial: "SN-TEST".into(),
            is_system: false,
            offline: false,
            read_only: false,
            health: "Healthy".into(),
            items,
        }
    }

    #[test]
    fn empty_disk_uses_everything_but_the_ends() {
        let size = 480_103_981_056;
        let d = disk(size, "GPT", vec![item(Kind::Unallocated, MIB, size - MIB)]);
        let a = find_area(&d, None).unwrap();
        assert!(a.empty_disk);
        assert_eq!((a.offset, a.size % MIB, a.offset % MIB), (MIB, 0, 0));
        assert_eq!(a.offset + a.size, floor_mib(size - TAIL), "deja libre el final para la copia de la tabla GPT");
        assert!(a.offset + a.size + TAIL <= size);
        assert_eq!(a.style, Style::Gpt);
    }

    #[test]
    fn uninitialized_disk_defaults_to_gpt() {
        let d = disk(10 * GIB, "RAW", vec![item(Kind::Unallocated, MIB, 10 * GIB - MIB)]);
        let a = find_area(&d, None).unwrap();
        assert_eq!(a.style, Style::Gpt);
        assert!(a.empty_disk);
    }

    #[test]
    fn empty_disks_that_are_not_gpt_yet_keep_the_first_16_mib_free() {
        let gap = |style: &str, items: Vec<Item>| disk(10 * GIB, style, items);
        let free = || item(Kind::Unallocated, MIB, 10 * GIB - MIB);
        // Ya es GPT: Windows no añade nada al crear con posiciones explícitas, se empieza en 1 MiB.
        assert_eq!(find_area(&gap("GPT", vec![free()]), None).unwrap().offset, MIB);
        // Sin inicializar o MBR vacío: si luego se elige GPT, Windows reserva 16 MiB al convertir.
        for style in ["RAW", "MBR"] {
            let a = find_area(&gap(style, vec![free()]), None).unwrap();
            assert_eq!(a.offset, GPT_RESERVED, "{style}");
            assert_eq!(a.offset + a.size, floor_mib(10 * GIB - TAIL), "el final no cambia");
        }
        // MBR con particiones: el estilo no puede cambiar, no hace falta dejar nada.
        let used = gap("MBR", vec![item(Kind::Primary, MIB, GIB), item(Kind::Unallocated, GIB + MIB, 5 * GIB)]);
        assert_eq!(find_area(&used, None).unwrap().offset, GIB + MIB);
        // Si el hueco ya empieza después de los 16 MiB, no se toca.
        let late = gap("RAW", vec![item(Kind::Unallocated, 32 * MIB, 5 * GIB)]);
        assert_eq!(find_area(&late, None).unwrap().offset, 32 * MIB);
    }

    #[test]
    fn picks_requested_block_or_the_largest() {
        let items = vec![
            item(Kind::Unallocated, MIB, 5 * GIB),
            item(Kind::Primary, 5 * GIB + MIB, 20 * GIB),
            item(Kind::Unallocated, 25 * GIB + MIB, 8 * GIB),
            item(Kind::Logical, 33 * GIB + MIB, 1 * GIB),
        ];
        let d = disk(40 * GIB, "MBR", items);
        let a = find_area(&d, None).unwrap();
        assert_eq!(a.raw_offset, 25 * GIB + MIB, "el mayor");
        assert!(!a.empty_disk);
        assert_eq!(a.style, Style::Mbr);
        assert_eq!(a.existing_primaries, 2, "una primaria y la extendida de la lógica");
        let b = find_area(&d, Some(MIB)).unwrap();
        assert_eq!(b.raw_offset, MIB, "el que se pide");
        let c = find_area(&d, Some(12345)).unwrap();
        assert_eq!(c.raw_offset, 25 * GIB + MIB, "si no existe, el mayor");
    }

    #[test]
    fn unaligned_block_is_trimmed_inwards() {
        let d = disk(10 * GIB, "GPT", vec![
            item(Kind::Data, MIB, GIB + 300),
            item(Kind::Unallocated, MIB + GIB + 300, 4 * GIB),
        ]);
        let a = find_area(&d, None).unwrap();
        assert_eq!(a.offset % MIB, 0);
        assert!(a.offset >= MIB + GIB + 300);
        assert!(a.offset + a.size <= MIB + GIB + 300 + 4 * GIB);
    }

    #[test]
    fn refuses_when_nothing_usable() {
        let full = disk(10 * GIB, "GPT", vec![item(Kind::Data, MIB, 10 * GIB - MIB)]);
        assert!(find_area(&full, None).is_err());
        let tiny = disk(10 * GIB, "GPT", vec![
            item(Kind::Data, MIB, 5 * GIB),
            item(Kind::Unallocated, 5 * GIB + MIB, 40 * MIB),
        ]);
        assert!(find_area(&tiny, None).is_err());
        let mut off = disk(10 * GIB, "GPT", vec![item(Kind::Unallocated, MIB, 9 * GIB)]);
        off.offline = true;
        assert!(find_area(&off, None).is_err());
        off.offline = false;
        off.read_only = true;
        assert!(find_area(&off, None).is_err());
    }
}
