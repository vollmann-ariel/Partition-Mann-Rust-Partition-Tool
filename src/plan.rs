//! Layout of new partitions: divides a block of unallocated space among one or
//! several partitions (the split-disk and create-partition dialogs, "Particionar disco" and
//! "Crear partición", which share everything). It is only calculation: it writes nothing to any disk.
//!
//! All positions and sizes are multiples of 1 MiB (the usual Windows
//! alignment). The plan's positions are relative to the start of the area.

use crate::disks::{Disk, Item, Kind};
use crate::ops;

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
/// Minimum size of a new partition.
pub const MIN_PART: u64 = 32 * MIB;
/// Partitions divided at once (the dialog's strip has to fit).
pub const MAX_PARTS: usize = 8;
/// FAT32 does not support very small volumes and Windows will not format more than 32 GB with it.
pub const FAT32_MIN: u64 = 64 * MIB;
pub const FAT32_MAX: u64 = 32 * GIB;
/// The last MiB of the disk is left free (backup copy of the GPT table).
const TAIL: u64 = MIB;
/// When an empty disk is converted to GPT, Windows adds a Microsoft Reserved partition that takes up
/// everything from the start of the table up to 16 MiB. Checked on a real disk: with a first
/// partition at 1 MiB, `New-Partition` fails with "The specified offset is not valid".
pub const GPT_RESERVED: u64 = 16 * MIB;
/// A free area smaller than this is not worth dividing.
const MIN_AREA: u64 = 2 * MIN_PART;
/// Primaries an MBR table supports.
const MBR_PRIMARIES: usize = 4;

/// Cluster sizes offered: (text, bytes). 0 = Windows decides.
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

// ---------------------------------------------------------------- types

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

    /// Style the disk ends up with: the one it already has, or GPT if it is not initialized yet.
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
    /// Position within the area.
    pub start: u64,
    pub size: u64,
    pub letter: Option<char>,
    pub label: String,
    pub fs: String,
    pub kind: PartType,
    /// Bytes per cluster; 0 = automatic.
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

    /// As in the partition list: "E: Datos(NTFS)"; with no letter, "*: (NTFS)".
    pub fn title(&self) -> String {
        match self.letter {
            Some(l) => format!("{l}: {}({})", self.label, self.fs),
            None => format!("*: {}({})", self.label, self.fs),
        }
    }
}

/// A span of the area, in order: a gap or a partition (index).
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
    /// Letters free on the system; the plan only hands out these.
    available: Vec<char>,
    /// Primary partitions the disk already has (they count toward the MBR limit).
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

    /// Divides the area into `n` equal parts. Keeps the format, label, etc. of those that already
    /// existed; the new ones take the next free letter.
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

    /// How far it can grow to the left (end of the previous one).
    pub fn lo(&self, i: usize) -> u64 {
        if i == 0 { 0 } else { self.end(i - 1) }
    }

    /// How far it can grow to the right (start of the next one).
    pub fn hi(&self, i: usize) -> u64 {
        self.parts.get(i + 1).map_or(self.total, |p| p.start)
    }

    /// Unallocated space right before the partition.
    pub fn before(&self, i: usize) -> u64 {
        self.parts[i].start - self.lo(i)
    }

    /// Unallocated space right after the partition.
    pub fn after(&self, i: usize) -> u64 {
        self.hi(i) - self.end(i)
    }

    /// Moves the left edge (changes the size). Does not go past its neighbour or leave less than the minimum.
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

    /// Moves the right edge (changes the size).
    pub fn set_right(&mut self, i: usize, to: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (start, hi) = (self.parts[i].start, self.hi(i));
        let min = (start + MIN_PART).min(hi);
        let e = round_mib(to).clamp(min, hi);
        self.parts[i].size = e - start;
    }

    /// Shifts the partition without changing its size.
    pub fn move_to(&mut self, i: usize, to: u64) {
        if i >= self.parts.len() {
            return;
        }
        let (lo, hi, size) = (self.lo(i), self.hi(i), self.parts[i].size);
        let max = hi.saturating_sub(size).max(lo);
        self.parts[i].start = round_mib(to).clamp(lo, max);
    }

    /// Sets the size: it grows to the right first and, if there is no room, to the left.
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

    /// Letters that partition `i` can choose: the free ones that no other partition of the plan uses.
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

    /// The area got a different size (another table style leaves a different amount free at the start):
    /// the partitions are divided again, keeping their format, label, letter...
    pub fn set_total(&mut self, total: u64) {
        self.total = floor_mib(total);
        self.set_count(self.parts.len());
    }

    /// Changes the table style. GPT has no logical partitions.
    pub fn set_style(&mut self, style: Style) {
        self.style = style;
        if style == Style::Gpt {
            for p in &mut self.parts {
                p.kind = PartType::Primary;
            }
        }
    }

    /// Spans in order (gaps and partitions), to draw the strip.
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

    /// "La partición" (the partition) if there is only one; with several, "La partición 2 (H:)".
    fn who(&self, i: usize) -> String {
        if self.parts.len() == 1 {
            return "La partición".into();
        }
        match self.parts[i].letter {
            Some(l) => format!("La partición {} ({l}:)", i + 1),
            None => format!("La partición {}", i + 1),
        }
    }

    /// Problems that prevent accepting the plan. Empty = all in order.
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

    /// The real operation that corresponds to this plan, or why it cannot be applied yet.
    /// It is the only place that decides what is actually written to the disk.
    pub fn to_spec(&self, area: &Area, disk: &Disk) -> Result<ops::CreateSpec, String> {
        if let Some(problem) = self.issues().into_iter().next() {
            return Err(problem);
        }
        if self.parts.iter().any(|p| p.kind == PartType::Logical) {
            return Err("Las particiones lógicas todavía no se pueden crear de verdad: elige «Primaria».".into());
        }
        Ok(ops::CreateSpec {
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

// ---------------------------------------------------------------- free area

/// Block of unallocated space that is going to be divided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Area {
    pub disk: u32,
    /// Usable start and size (aligned to 1 MiB).
    pub offset: u64,
    pub size: u64,
    /// Start and size of the gap exactly as they came out of the scan; used to recognise it.
    pub raw_offset: u64,
    pub raw_size: u64,
    pub style: Style,
    /// The disk has no partitions: another table style can be chosen.
    pub empty_disk: bool,
    /// Primaries the disk already has.
    pub existing_primaries: usize,
}

/// Usable part of an unallocated gap, as (start, size): aligned inward to 1 MiB and,
/// if the gap reaches the end of the disk, the last MiB is left free (copy of the
/// GPT table). On an empty disk that is not GPT yet, if the table is going to be GPT the first 16 MiB are
/// also left free, because Windows reserves them when it converts. `None` if it is not a gap or what is
/// left is too small. style is the table style the disk has after the operation.
pub fn usable_for(disk: &Disk, it: &Item, style: Style) -> Option<(u64, u64)> {
    if it.kind != Kind::Unallocated {
        return None;
    }
    let mut start = ceil_mib(it.offset);
    let empty = disk.items.iter().all(|i| i.kind == Kind::Unallocated);
    if empty && style == Style::Gpt && !disk.style.eq_ignore_ascii_case("GPT") {
        start = start.max(GPT_RESERVED);
    }
    let mut end = it.offset + it.size;
    if end >= disk.size {
        end = end.saturating_sub(TAIL);
    }
    // Free space inside the extended partition only takes logical partitions, which cannot be created yet:
    // keep the larger piece of the gap that lies outside it.
    if let Some((from, to)) = disk.extended.filter(|&(from, to)| start < to && end > from) {
        let before = (start, from.min(end));
        let after = (to.max(start), end);
        let (s, e) = if from.saturating_sub(start) >= end.saturating_sub(to) { before } else { after };
        start = ceil_mib(s);
        end = e;
    }
    let size = floor_mib(end).checked_sub(start)?;
    (size >= MIN_AREA).then_some((start, size))
}

/// Primary partitions the disk already has. The recovery one counts, and the logical ones
/// count as a single one (the extended partition that contains them).
pub fn primaries(disk: &Disk) -> usize {
    disk.items.iter().filter(|i| matches!(i.kind, Kind::Primary | Kind::Recovery)).count()
        + usize::from(disk.extended.is_some() || disk.items.iter().any(|i| i.kind == Kind::Logical))
}

/// Picks which gap to divide: the requested one (by its position) or, failing that, the largest. It is
/// worked out for the style the disk ends up with (see `find_area_for`).
pub fn find_area(disk: &Disk, prefer: Option<u64>) -> Result<Area, String> {
    find_area_for(disk, prefer, Style::of_disk(&disk.style))
}

/// Same, for a given table style: on an empty disk that is not GPT yet only GPT needs the first 16 MiB free.
pub fn find_area_for(disk: &Disk, prefer: Option<u64>, style: Style) -> Result<Area, String> {
    if disk.offline || disk.read_only {
        return Err("El disco está sin conexión o es de solo lectura.".into());
    }
    let blocks: Vec<(&Item, u64, u64)> =
        disk.items.iter().filter_map(|it| usable_for(disk, it, style).map(|(s, z)| (it, s, z))).collect();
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
        style,
        empty_disk: !disk.items.iter().any(|i| i.kind != Kind::Unallocated),
        existing_primaries: primaries(disk),
    })
}

// ---------------------------------------------------------------- text

/// Reads a hand-typed size: "223,57", "223.57 GB", "512 MB", "1,5 TB". No unit = GB.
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
        // With both signs, the last one is the decimal and the other separates thousands.
        (Some(d), Some(c)) if d > c => num.replace(',', ""),
        (Some(_), Some(_)) => num.replace('.', "").replace(',', "."),
        (None, Some(_)) => num.replace(',', "."),
        // Several dots alone: thousands separators.
        (Some(_), None) if num.matches('.').count() > 1 => num.replace('.', ""),
        _ => num.to_string(),
    };
    let v: f64 = num.parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| (v * mult as f64).round() as u64)
}

/// Text of the size fields: "223,57 GB"; zero is shown as "0 GB".
pub fn field_size(bytes: u64) -> String {
    if bytes == 0 { "0 GB".into() } else { crate::disks::fmt_bytes(bytes) }
}

/// Step of the arrows of a size field: 1 GB on large disks, 16 MB on small ones.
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
            assert!(p.segments().iter().all(|s| matches!(s, Seg::Part(_))), "no gaps when dividing");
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
        p.set_letter(1, Some('E')); // already used by the first one: ignored
        assert_eq!(p.parts[1].letter, Some('H'));
        assert!(!p.letters_for(1).contains(&'E'));
        assert!(p.letters_for(1).contains(&'H'));
        p.set_letter(1, Some('J'));
        assert_eq!(p.parts[1].letter, Some('J'));
        p.set_letter(1, None);
        assert_eq!(p.parts[1].letter, None);
        p.set_letter(1, Some('Z')); // not free on the system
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
        // The gap after the first partition is the one before the second.
        assert_eq!(p.before(1), p.after(0));
    }

    #[test]
    fn edges_never_cross_neighbours_or_the_minimum() {
        let mut p = plan(3);
        // A gap opens on each side and it tries to go past its neighbours.
        p.set_left(1, p.parts[1].start + 10 * GIB);
        p.set_right(1, p.end(1) - 10 * GIB);
        assert!(p.before(1) >= 10 * GIB && p.after(1) >= 10 * GIB);
        p.set_left(1, 0);
        assert_eq!(p.parts[1].start, p.end(0), "does not invade the previous one");
        p.set_right(1, p.total);
        assert_eq!(p.end(1), p.parts[2].start, "does not invade the next one");
        assert_eq!((p.before(1), p.after(1)), (0, 0));
        // And inward, never below the minimum.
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
        p.set_size(1, 100 * GIB); // shrinks from the right
        assert_eq!(p.parts[1].size, 100 * GIB);
        assert_eq!(p.after(1), p.total - p.end(1));
        let before = p.before(1);
        assert_eq!(before, 0);
        p.set_size(1, 150 * GIB); // grows to the right while there is room
        assert_eq!(p.parts[1].size, 150 * GIB);
        assert_eq!(p.before(1), 0);
        p.set_size(1, p.total); // more than fits: takes the whole span
        assert_eq!(p.parts[1].size, p.total - p.end(0));
        // With a gap on the left and none on the right, it grows to the left.
        let mut q = plan(2);
        q.set_size(1, 100 * GIB);
        q.move_to(1, q.total); // flush against the right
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
        assert!(p.issues().iter().any(|e| e.contains("FAT32")), "FAT32 above 32 GB");
        assert!(p.issues().iter().all(|e| !e.contains("::")), "no double colons");
        p.set_size(0, 20 * GIB);
        assert!(p.issues().is_empty());
        p.set_label(0, "una etiqueta demasiado larga");
        assert!(!p.issues().is_empty());

        // With several partitions the warning says which one it is about.
        let mut two = plan(2);
        two.set_label(1, "una etiqueta de más de treinta y dos caracteres");
        assert!(two.issues().iter().any(|e| e.starts_with("La partición 2 (H:): ")));
        let mut m = Plan::new(TOTAL, Style::Mbr, 5, vec!['E'], 0);
        assert!(m.issues().iter().any(|e| e.contains("MBR")));
        m.set_kind(4, PartType::Logical);
        assert!(m.issues().is_empty());
        let m2 = Plan::new(TOTAL, Style::Mbr, 3, vec![], 2);
        assert!(m2.issues().iter().any(|e| e.contains("MBR")), "the primaries that already exist count");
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

    // ---- free area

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
            bitlocker: None,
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
            extended: None,
        }
    }

    #[test]
    fn empty_disk_uses_everything_but_the_ends() {
        let size = 480_103_981_056;
        let d = disk(size, "GPT", vec![item(Kind::Unallocated, MIB, size - MIB)]);
        let a = find_area(&d, None).unwrap();
        assert!(a.empty_disk);
        assert_eq!((a.offset, a.size % MIB, a.offset % MIB), (MIB, 0, 0));
        assert_eq!(a.offset + a.size, floor_mib(size - TAIL), "leaves the end free for the GPT table copy");
        assert!(a.offset + a.size + TAIL <= size);
        assert_eq!(a.style, Style::Gpt);
    }

    #[test]
    fn an_empty_mbr_disk_that_stays_mbr_offers_almost_all_of_it() {
        // The 447.13 GB disk: it shows 447,13 GB, not 447,11 GB as when the first 16 MiB were set aside.
        let size = 480_103_981_056;
        let d = disk(size, "MBR", vec![item(Kind::Unallocated, MIB, size - MIB)]);
        let a = find_area(&d, None).unwrap();
        assert_eq!((a.offset, a.style), (MIB, Style::Mbr));
        assert_eq!(crate::disks::fmt_bytes(a.size), "447,13 GB");
        let gpt = find_area_for(&d, None, Style::Gpt).unwrap();
        assert_eq!(crate::disks::fmt_bytes(gpt.size), "447,11 GB", "going to GPT does leave the 16 MiB out");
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
        // Already GPT: Windows adds nothing when creating with explicit positions, so it starts at 1 MiB.
        assert_eq!(find_area(&gap("GPT", vec![free()]), None).unwrap().offset, MIB);
        // Uninitialized disk (it ends up GPT) or empty MBR going to GPT: Windows reserves 16 MiB on converting.
        let a = find_area(&gap("RAW", vec![free()]), None).unwrap();
        assert_eq!((a.offset, a.style), (GPT_RESERVED, Style::Gpt));
        let a = find_area_for(&gap("MBR", vec![free()]), None, Style::Gpt).unwrap();
        assert_eq!((a.offset, a.style), (GPT_RESERVED, Style::Gpt));
        assert_eq!(a.offset + a.size, floor_mib(10 * GIB - TAIL), "the end does not change");
        // Empty MBR that stays MBR (the default for it), and an uninitialized disk chosen as MBR: no conversion
        // to GPT, so nothing to reserve.
        let a = find_area(&gap("MBR", vec![free()]), None).unwrap();
        assert_eq!((a.offset, a.style), (MIB, Style::Mbr));
        let a = find_area_for(&gap("RAW", vec![free()]), None, Style::Mbr).unwrap();
        assert_eq!(a.offset, MIB);
        // MBR with partitions: the style cannot change, so nothing needs to be left free.
        let used = gap("MBR", vec![item(Kind::Primary, MIB, GIB), item(Kind::Unallocated, GIB + MIB, 5 * GIB)]);
        assert_eq!(find_area(&used, None).unwrap().offset, GIB + MIB);
        // If the gap already starts after the first 16 MiB, it is left alone.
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
        assert_eq!(a.raw_offset, 25 * GIB + MIB, "the largest");
        assert!(!a.empty_disk);
        assert_eq!(a.style, Style::Mbr);
        assert_eq!(a.existing_primaries, 2, "one primary plus the extended one holding the logical");
        let b = find_area(&d, Some(MIB)).unwrap();
        assert_eq!(b.raw_offset, MIB, "the one asked for");
        let c = find_area(&d, Some(12345)).unwrap();
        assert_eq!(c.raw_offset, 25 * GIB + MIB, "if it does not exist, the largest");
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
