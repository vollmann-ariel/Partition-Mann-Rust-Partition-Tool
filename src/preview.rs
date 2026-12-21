//! What the disks will look like once the queued operations have run.
//!
//! The queue is applied, in order, to a copy of the scan: each operation sees what the earlier ones
//! leave. The window draws that copy, and every new operation is planned on it, so the changes pile up
//! on the map (create a partition, format it, delete another one, create again in the space that frees
//! up...) and the whole list can then be applied step by step.
//!
//! Nothing here touches a disk. Each step is first checked with `ops::verify`, the same check that
//! runs again against the real disks right before the operation is executed.

use std::collections::HashSet;

use crate::disks::{with_gaps, Disk, Item, Kind, Scan};
use crate::ops::{self, OpKind, QueuedOp};
use crate::plan::{Style, GPT_RESERVED};

/// Partitions that the queue creates or changes, as (disk number, start): the map marks them as pending.
pub type Touched = HashSet<(u32, u64)>;

#[derive(Clone, Debug, Default)]
pub struct Preview {
    pub scan: Scan,
    pub touched: Touched,
}

impl Preview {
    pub fn is_pending(&self, disk: &Disk, it: &Item) -> bool {
        self.touched.contains(&(disk.number, it.offset))
    }
}

/// Where the first partition of a GPT table can start: after its header and entries (34 sectors of 512 bytes).
const GPT_TABLE: u64 = 17_408;

fn partition(disk: &mut Disk, offset: u64) -> Result<&mut Item, String> {
    disk.items
        .iter_mut()
        .find(|i| i.number.is_some() && i.offset == offset)
        .ok_or_else(|| "La partición ya no existe.".to_string())
}

/// Next partition number: the real ones are not known until Windows creates them, and no operation uses
/// the number to find a partition (they use where it starts), so this one is only for show.
fn next_number(items: &[Item]) -> u32 {
    items.iter().filter_map(|i| i.number).max().unwrap_or(0) + 1
}

fn new_item(number: u32, offset: u64, size: u64, kind: Kind) -> Item {
    Item {
        number: Some(number),
        offset,
        size,
        letter: None,
        label: String::new(),
        fs: String::new(),
        free: None,
        kind,
        is_boot: false,
        is_system: false,
        is_active: false,
        is_hidden: false,
        bitlocker: None,
    }
}

/// Gives an empty disk the table style `to` (`items` are its partitions, taken out of the disk). Going to GPT
/// makes Windows add a Microsoft Reserved partition that takes up everything from the table up to 16 MiB
/// (checked on a real disk); a MBR table has no such partition, so the one a GPT disk had goes with the table.
fn switch_style(disk: &mut Disk, items: &mut Vec<Item>, touched: &mut Touched, to: Style) {
    if disk.style.eq_ignore_ascii_case(to.name()) {
        return;
    }
    disk.style = to.name().to_string();
    items.retain(|i| i.kind != Kind::Msr);
    touched.remove(&(disk.number, GPT_TABLE));
    if to == Style::Gpt {
        let mut msr = new_item(next_number(items), GPT_TABLE, GPT_RESERVED - GPT_TABLE, Kind::Msr);
        msr.fs = "Otro".into();
        items.push(msr);
        touched.insert((disk.number, GPT_TABLE));
    }
}

/// Applies one operation to the scan, if it fits the state the scan describes.
pub fn step(scan: &mut Scan, touched: &mut Touched, op: &QueuedOp) -> Result<(), String> {
    ops::verify(scan, op)?;
    let Scan { disks, used_letters, .. } = scan;
    let disk = disks.iter_mut().find(|d| d.number == op.disk).ok_or("El disco ya no existe.")?;
    let key = (op.disk, op.target.offset);
    match &op.kind {
        OpKind::Format { fs, label } => {
            let it = partition(disk, op.target.offset)?;
            it.fs = fs.clone();
            it.label = ops::stored_label(fs, label);
            it.free = None; // how much it will hold afterwards is not known yet
            touched.insert(key);
        }
        OpKind::Label { label } => {
            let it = partition(disk, op.target.offset)?;
            it.label = ops::stored_label(&it.fs, label);
            touched.insert(key);
        }
        OpKind::Letter { new } => {
            let it = partition(disk, op.target.offset)?;
            if let Some(old) = it.letter {
                used_letters.retain(|c| *c != old);
            }
            it.letter = Some(*new);
            used_letters.push(*new);
            touched.insert(key);
        }
        OpKind::Delete => {
            let at = disk
                .items
                .iter()
                .position(|i| i.number.is_some() && i.offset == op.target.offset)
                .ok_or("La partición ya no existe.")?;
            let gone = disk.items.remove(at);
            if let Some(l) = gone.letter {
                used_letters.retain(|c| *c != l);
            }
            // The last logical partition takes the extended one with it (the delete script does the same).
            if gone.kind == Kind::Logical && !disk.items.iter().any(|i| i.kind == Kind::Logical) {
                disk.extended = None;
            }
            // Its space joins the free space around it.
            disk.items = with_gaps(std::mem::take(&mut disk.items), disk.size);
            touched.remove(&key);
        }
        OpKind::SetStyle { to, .. } => {
            let mut items = std::mem::take(&mut disk.items);
            switch_style(disk, &mut items, touched, *to);
            disk.items = with_gaps(items, disk.size);
        }
        OpKind::Create(spec) => {
            let mut items = std::mem::take(&mut disk.items);
            switch_style(disk, &mut items, touched, spec.style);
            // On MBR they come out as primaries (the script asks for it), on GPT as basic data partitions.
            let kind = if spec.style == Style::Mbr { Kind::Primary } else { Kind::Data };
            for v in &spec.volumes {
                let mut it = new_item(next_number(&items), v.offset, v.size, kind);
                it.letter = v.letter;
                it.label = ops::stored_label(&v.fs, &v.label);
                it.fs = v.fs.clone();
                items.push(it);
                used_letters.extend(v.letter);
                touched.insert((op.disk, v.offset));
            }
            disk.items = with_gaps(items, disk.size);
        }
    }
    Ok(())
}

/// Applies the queue to a copy of `real`. If an operation does not fit the state that the ones before it
/// leave, it stops there: it returns the preview up to that point, how many operations fit and why the
/// next one does not.
pub fn project(real: &Scan, queue: &[QueuedOp]) -> (Preview, usize, Option<String>) {
    let mut now = Preview { scan: real.clone(), touched: Touched::new() };
    for (i, op) in queue.iter().enumerate() {
        let mut next = now.clone();
        if let Err(e) = step(&mut next.scan, &mut next.touched, op) {
            return (now, i, Some(e));
        }
        now = next;
    }
    (now, queue.len(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{CreateSpec, NewVolume};
    use crate::plan::{GIB, MIB};

    fn part(letter: Option<char>, number: u32, offset: u64, size: u64) -> Item {
        let mut it = new_item(number, offset, size, Kind::Data);
        it.letter = letter;
        it.label = format!("P{number}");
        it.fs = "NTFS".into();
        it.free = Some(size / 2);
        it
    }

    /// 100 GiB GPT disk number 1 with F: (10 GiB) at the start, then free space.
    fn real() -> Scan {
        let items = with_gaps(vec![part(Some('F'), 1, MIB, 10 * GIB)], 100 * GIB);
        Scan {
            elevated: true,
            sys_drive: Some('C'),
            exe_drive: Some('D'),
            used_letters: vec!['C', 'D', 'F'],
            disks: vec![Disk {
                number: 1,
                name: "Disco de prueba".into(),
                size: 100 * GIB,
                style: "GPT".into(),
                bus: "SATA".into(),
                serial: "SN-1".into(),
                is_system: false,
                offline: false,
                read_only: false,
                health: "Healthy".into(),
                items,
                extended: None,
            }],
            ..Default::default()
        }
    }

    /// The same disk with nothing on it.
    fn blank(style: &str) -> Scan {
        let mut s = real();
        s.used_letters = vec!['C', 'D'];
        s.disks[0].style = style.into();
        s.disks[0].items = with_gaps(Vec::new(), 100 * GIB);
        s
    }

    fn vol(offset: u64, size: u64, letter: Option<char>, fs: &str, label: &str) -> NewVolume {
        NewVolume { offset, size, letter, label: label.into(), fs: fs.into(), cluster: 0 }
    }

    /// Create operation in the first free gap of the disk as `view` shows it, from where the plan could start.
    fn create(view: &Scan, style: Style, volumes: impl FnOnce(u64) -> Vec<NewVolume>) -> QueuedOp {
        let disk = &view.disks[0];
        let gap = disk.items.iter().find(|i| i.kind == Kind::Unallocated).expect("no free gap");
        let start = crate::plan::usable_for(disk, gap, style).expect("the gap is not usable").0;
        let spec = CreateSpec {
            disk_style: disk.style.clone(),
            style,
            gap_offset: gap.offset,
            gap_size: gap.size,
            volumes: volumes(start),
        };
        QueuedOp::create(disk, spec)
    }

    /// Operation on the partition that starts at `offset` in the preview of `queue`, as the window builds it.
    fn on(real: &Scan, queue: &[QueuedOp], offset: u64, kind: OpKind) -> QueuedOp {
        let (view, fit, why) = project(real, queue);
        assert_eq!((fit, why), (queue.len(), None), "the queue so far must fit");
        let disk = &view.scan.disks[0];
        let it = disk.items.iter().find(|i| i.number.is_some() && i.offset == offset).expect("no partition there");
        QueuedOp::on_partition(disk, it, kind)
    }

    fn layout(s: &Scan) -> Vec<(Kind, u64, u64, Option<char>, String, String)> {
        s.disks[0].items.iter().map(|i| (i.kind, i.offset, i.size, i.letter, i.fs.clone(), i.label.clone())).collect()
    }

    #[test]
    fn an_empty_queue_shows_the_disks_as_they_are() {
        let (view, fit, why) = project(&real(), &[]);
        assert_eq!((fit, why), (0, None));
        assert_eq!(layout(&view.scan), layout(&real()));
        assert!(view.touched.is_empty());
    }

    #[test]
    fn changes_pile_up_one_on_top_of_the_other() {
        let r = real();
        let first = 10 * GIB + MIB;
        let mut q = vec![create(&r, Style::Gpt, |s| {
            vec![vol(s, 20 * GIB, Some('E'), "NTFS", "Datos"), vol(s + 20 * GIB, 5 * GIB, Some('G'), "exFAT", "Copias")]
        })];
        // The new partitions are on the map, so they can be changed before anything is written.
        q.push(on(&r, &q, first, OpKind::Label { label: "Trabajo".into() }));
        q.push(on(&r, &q, first + 20 * GIB, OpKind::Format { fs: "NTFS".into(), label: "Nueva".into() }));
        q.push(on(&r, &q, first, OpKind::Letter { new: 'H' }));

        let (view, fit, why) = project(&r, &q);
        assert_eq!((fit, why), (4, None));
        let l = layout(&view.scan);
        let (g, u) = (GIB, Kind::Unallocated);
        assert_eq!(
            l,
            [
                (Kind::Data, MIB, 10 * g, Some('F'), "NTFS".into(), "P1".into()),
                (Kind::Data, first, 20 * g, Some('H'), "NTFS".into(), "Trabajo".into()),
                (Kind::Data, first + 20 * g, 5 * g, Some('G'), "NTFS".into(), "Nueva".into()),
                (u, first + 25 * g, 100 * g - (first + 25 * g), None, String::new(), String::new()),
            ]
        );
        // The letters follow: E went back to being free when H replaced it.
        let used = &view.scan.used_letters;
        assert!(used.contains(&'H') && used.contains(&'G') && !used.contains(&'E'), "{used:?}");
        // What the queue made or changed is marked; what was already there is not.
        assert!(view.touched.contains(&(1, first)) && view.touched.contains(&(1, first + 20 * g)));
        assert!(!view.touched.contains(&(1, MIB)));
        // The real scan was not touched.
        assert_eq!(layout(&r), layout(&real()));
    }

    #[test]
    fn created_partitions_get_the_kind_and_values_the_real_scan_will_show() {
        let r = blank("MBR");
        let q = [create(&r, Style::Mbr, |s| vec![vol(s, GIB, Some('E'), "FAT32", "Datos")])];
        let (view, ..) = project(&r, &q);
        let it = view.scan.disks[0].items.iter().find(|i| i.number.is_some()).unwrap();
        assert_eq!((it.kind, it.fs.as_str(), it.label.as_str(), it.free), (Kind::Primary, "FAT32", "DATOS", None));
        let gpt = [create(&blank("GPT"), Style::Gpt, |s| vec![vol(s, GIB, None, "NTFS", "")])];
        let it = project(&blank("GPT"), &gpt).0.scan.disks[0].items.iter().find(|i| i.number.is_some()).unwrap().clone();
        assert_eq!((it.kind, it.letter), (Kind::Data, None));
    }

    /// 100 GiB MBR disk: a primary F: and, after it, an extended partition (20 GiB) with logical G: and H: inside.
    fn with_logicals() -> Scan {
        let mut s = real();
        let ext_start = 11 * GIB;
        let mut f = part(Some('F'), 1, MIB, 10 * GIB);
        f.kind = Kind::Primary;
        let mut g = part(Some('G'), 5, ext_start + MIB, 8 * GIB);
        g.kind = Kind::Logical;
        let mut h = part(Some('H'), 6, ext_start + 9 * GIB + MIB, 8 * GIB);
        h.kind = Kind::Logical;
        s.used_letters = vec!['C', 'D', 'F', 'G', 'H'];
        let d = &mut s.disks[0];
        d.style = "MBR".into();
        d.items = with_gaps(vec![f, g, h], 100 * GIB);
        d.extended = Some((ext_start, ext_start + 20 * GIB));
        s
    }

    #[test]
    fn deleting_logicals_takes_the_extended_partition_with_the_last_one() {
        let r = with_logicals();
        let g = 11 * GIB + MIB;
        let h = 11 * GIB + 9 * GIB + MIB;
        // One logical partition goes: the other keeps the extended partition, and its space stays inside it.
        let q = vec![on(&r, &[], g, OpKind::Delete)];
        let (view, fit, why) = project(&r, &q);
        assert_eq!((fit, why), (1, None));
        assert_eq!(view.scan.disks[0].extended, r.disks[0].extended);
        assert!(view.scan.disks[0].items.iter().any(|i| i.kind == Kind::Logical && i.offset == h));
        // The last one goes too: the extended partition is gone and a primary can be created there again.
        let mut q = q;
        q.push(on(&r, &q, h, OpKind::Delete));
        let (view, fit, why) = project(&r, &q);
        assert_eq!((fit, why), (2, None));
        assert_eq!(view.scan.disks[0].extended, None);
        assert!(!view.scan.used_letters.contains(&'G') && !view.scan.used_letters.contains(&'H'));
        let last = view.scan.disks[0].items.last().unwrap();
        assert_eq!((last.kind, last.offset), (Kind::Unallocated, 10 * GIB + MIB));
        assert_eq!(crate::plan::primaries(&view.scan.disks[0]), 1, "only F: is left");
    }

    #[test]
    fn free_space_inside_the_extended_partition_is_not_offered_for_new_partitions() {
        let r = with_logicals();
        let disk = &r.disks[0];
        // The gap between the primary and the first logical lies half outside the extended partition: only that
        // half is usable. The space after the extended partition is usable whole.
        let gaps: Vec<&Item> = disk.items.iter().filter(|i| i.kind == Kind::Unallocated).collect();
        for gap in gaps {
            if let Some((start, size)) = crate::plan::usable_for(disk, gap, Style::of_disk(&disk.style)) {
                let (from, to) = disk.extended.unwrap();
                assert!(start + size <= from || start >= to, "{start} + {size} overlaps the extended partition");
            }
        }
    }

    #[test]
    fn deleting_turns_a_partition_into_free_space_that_joins_its_neighbours() {
        let r = real();
        let a = 10 * GIB + MIB;
        let q0 = vec![create(&r, Style::Gpt, |s| {
            vec![vol(s, 5 * GIB, Some('E'), "NTFS", "A"), vol(s + 5 * GIB, 5 * GIB, Some('G'), "NTFS", "B"), vol(s + 10 * GIB, 5 * GIB, Some('H'), "NTFS", "C")]
        })];
        // Take away the middle one: a gap opens between A and C.
        let mut q = q0.clone();
        q.push(on(&r, &q, a + 5 * GIB, OpKind::Delete));
        let (view, fit, why) = project(&r, &q);
        assert_eq!((fit, why), (2, None));
        let kinds: Vec<(Kind, u64, u64)> = view.scan.disks[0].items.iter().map(|i| (i.kind, i.offset, i.size)).collect();
        assert_eq!(kinds[2], (Kind::Unallocated, a + 5 * GIB, 5 * GIB), "{kinds:?}");
        // Its letter is free again and it no longer counts as touched.
        assert!(!view.scan.used_letters.contains(&'G') && view.scan.used_letters.contains(&'E'));
        assert!(!view.touched.contains(&(1, a + 5 * GIB)));
        // Take away the last one too: its space joins the free space at the end of the disk.
        q.push(on(&r, &q, a + 10 * GIB, OpKind::Delete));
        let (view, ..) = project(&r, &q);
        let last = view.scan.disks[0].items.last().unwrap();
        assert_eq!((last.kind, last.offset), (Kind::Unallocated, a + 5 * GIB));
        assert_eq!(last.offset + last.size, 100 * GIB, "one gap up to the end of the disk");
        // Take away what was already on the disk: the gap starts at the beginning.
        q.push(on(&r, &q, MIB, OpKind::Delete));
        let (view, ..) = project(&r, &q);
        let items = &view.scan.disks[0].items;
        assert_eq!((items[0].kind, items[0].offset, items[0].size), (Kind::Unallocated, MIB, a - MIB), "the gap starts at the beginning");
        assert_eq!((items[1].kind, items[1].offset), (Kind::Data, a));
        assert_eq!(items.iter().filter(|i| i.kind == Kind::Unallocated).count(), 2);
    }

    #[test]
    fn a_letter_and_a_gap_freed_earlier_in_the_queue_can_be_used_later() {
        let r = real();
        // F: is in use on the real disk, so a creation that asks for it does not fit by itself...
        let wants_f = create(&r, Style::Gpt, |s| vec![vol(s, GIB, Some('F'), "NTFS", "")]);
        assert!(project(&r, std::slice::from_ref(&wants_f)).2.unwrap().contains("F:"));
        // ...but it does after F: is deleted in the queue, and the new partition can use the freed space.
        let del = on(&r, &[], MIB, OpKind::Delete);
        let (view, ..) = project(&r, std::slice::from_ref(&del));
        let again = create(&view.scan, Style::Gpt, |s| {
            assert_eq!(s, MIB, "the gap starts where F: was");
            vec![vol(s, 10 * GIB, Some('F'), "exFAT", "Otra")]
        });
        let (view, fit, why) = project(&r, &[del, again]);
        assert_eq!((fit, why), (2, None));
        let it = &view.scan.disks[0].items[0];
        assert_eq!((it.letter, it.fs.as_str(), it.label.as_str()), (Some('F'), "exFAT", "Otra"));
    }

    #[test]
    fn a_second_creation_goes_into_what_the_first_left_free() {
        let r = real();
        let first = create(&r, Style::Gpt, |s| vec![vol(s, 10 * GIB, Some('E'), "NTFS", "Uno")]);
        let (view, ..) = project(&r, std::slice::from_ref(&first));
        let second = create(&view.scan, Style::Gpt, |s| {
            assert_eq!(s, 20 * GIB + MIB, "right after the first one");
            vec![vol(s, 10 * GIB, Some('G'), "NTFS", "Dos")]
        });
        let (view, fit, why) = project(&r, &[first.clone(), second]);
        assert_eq!((fit, why), (2, None));
        assert_eq!(view.scan.disks[0].items.iter().filter(|i| i.number.is_some()).count(), 3);
        // The same plan twice does not fit: its gap is no longer there.
        assert!(project(&r, &[first.clone(), first]).2.is_some());
    }

    #[test]
    fn a_partition_cannot_be_changed_after_it_was_deleted_in_the_queue() {
        let r = real();
        let del = on(&r, &[], MIB, OpKind::Delete);
        let label = QueuedOp { kind: OpKind::Label { label: "X".into() }, ..del.clone() };
        let (view, fit, why) = project(&r, &[del, label]);
        assert_eq!(fit, 1);
        assert!(why.unwrap().contains("ya no existe"));
        // The preview is what the part that fits leaves, not an error.
        assert_eq!(view.scan.disks[0].items.iter().filter(|i| i.number.is_some()).count(), 0);
    }

    #[test]
    fn a_letter_taken_in_the_queue_cannot_be_taken_again() {
        let r = real();
        let q = vec![create(&r, Style::Gpt, |s| {
            vec![vol(s, GIB, Some('E'), "NTFS", ""), vol(s + GIB, GIB, Some('G'), "NTFS", "")]
        })];
        let off = 10 * GIB + MIB;
        let mut q2 = q.clone();
        q2.push(on(&r, &q, off, OpKind::Letter { new: 'H' }));
        // G: is claimed by the second partition: it cannot also be H→G.
        let steal = on(&r, &q2, MIB, OpKind::Letter { new: 'G' });
        q2.push(steal);
        let (_, fit, why) = project(&r, &q2);
        assert_eq!(fit, 2);
        assert!(why.unwrap().contains("G:"));
    }

    #[test]
    fn protected_partitions_do_not_fit_even_when_queued_directly() {
        let mut r = real();
        r.disks[0].items[0].letter = Some('D'); // the drive the application runs from
        r.used_letters = vec!['C', 'D'];
        let del = on(&r, &[], MIB, OpKind::Delete);
        let (_, fit, why) = project(&r, &[del]);
        assert_eq!(fit, 0);
        assert!(why.is_some());
    }

    #[test]
    fn an_empty_disk_changes_style_and_gets_the_reserved_partition_when_it_goes_to_gpt() {
        // MBR (or uninitialized) → GPT: Windows adds the 16 MiB reserved partition, and the free space starts after it.
        for from in ["MBR", "RAW"] {
            let r = blank(from);
            let q = [create(&r, Style::Gpt, |s| {
                assert_eq!(s, GPT_RESERVED, "the plan starts after the reserved area");
                vec![vol(s, 10 * GIB, Some('E'), "NTFS", "")]
            })];
            let (view, fit, why) = project(&r, &q);
            assert_eq!((fit, why), (1, None), "{from}");
            let items = &view.scan.disks[0].items;
            assert_eq!(view.scan.disks[0].style, "GPT");
            assert_eq!((items[0].kind, items[0].offset, items[0].offset + items[0].size), (Kind::Msr, GPT_TABLE, GPT_RESERVED));
            assert_eq!((items[1].kind, items[1].offset), (Kind::Data, GPT_RESERVED));
            assert!(items.iter().all(|i| !(i.kind == Kind::Unallocated && i.offset < GPT_RESERVED)), "no phantom gap before it");
            assert!(view.touched.contains(&(1, GPT_TABLE)));
        }
        // GPT → MBR adds nothing.
        let r = blank("GPT");
        let q = [create(&r, Style::Mbr, |s| vec![vol(s, 10 * GIB, None, "NTFS", "")])];
        let (view, ..) = project(&r, &q);
        assert_eq!(view.scan.disks[0].style, "MBR");
        assert!(view.scan.disks[0].items.iter().all(|i| i.kind != Kind::Msr));
        // An empty GPT disk that stays GPT adds nothing either.
        let q = [create(&r, Style::Gpt, |s| vec![vol(s, 10 * GIB, None, "NTFS", "")])];
        assert!(project(&r, &q).0.scan.disks[0].items.iter().all(|i| i.kind != Kind::Msr));
    }

    #[test]
    fn initializing_an_empty_disk_flips_its_style_and_only_gpt_gets_the_reserved_partition() {
        let r = blank("MBR");
        let to_gpt = QueuedOp::set_style(&r.disks[0], Style::Mbr, Style::Gpt);
        let (view, fit, why) = project(&r, std::slice::from_ref(&to_gpt));
        assert_eq!((fit, why), (1, None));
        let d = &view.scan.disks[0];
        assert_eq!(d.style, "GPT");
        assert_eq!((d.items[0].kind, d.items[0].offset, d.items[0].offset + d.items[0].size), (Kind::Msr, GPT_TABLE, GPT_RESERVED));
        assert_eq!((d.items[1].kind, d.items[1].offset), (Kind::Unallocated, GPT_RESERVED), "free space starts after it");
        assert!(view.touched.contains(&(1, GPT_TABLE)));

        // Back to MBR: the table and its reserved partition are gone, and the disk is one free gap again.
        let back = QueuedOp::set_style(&view.scan.disks[0], Style::Gpt, Style::Mbr);
        let (view, fit, why) = project(&r, &[to_gpt.clone(), back]);
        assert_eq!((fit, why), (2, None));
        let d = &view.scan.disks[0];
        assert_eq!(d.style, "MBR");
        assert_eq!(layout(&view.scan), layout(&r), "the disk is as it was before");
        assert!(view.touched.is_empty());

        // A partition can be created on the freshly initialized disk, with no second reserved partition.
        let (view, ..) = project(&r, std::slice::from_ref(&to_gpt));
        let make = create(&view.scan, Style::Gpt, |s| vec![vol(s, 10 * GIB, Some('E'), "NTFS", "")]);
        let (view, fit, why) = project(&r, &[to_gpt.clone(), make]);
        assert_eq!((fit, why), (2, None));
        assert_eq!(view.scan.disks[0].items.iter().filter(|i| i.kind == Kind::Msr).count(), 1);

        // Once it has a partition the style is locked: the same operation no longer fits.
        let flip = QueuedOp::set_style(&view.scan.disks[0], Style::Gpt, Style::Mbr);
        let mut q = vec![to_gpt];
        q.push(create(&project(&r, &q).0.scan, Style::Gpt, |s| vec![vol(s, 10 * GIB, None, "NTFS", "")]));
        q.push(flip);
        let (_, fit, why) = project(&r, &q);
        assert_eq!(fit, 2);
        assert!(why.unwrap().contains("particiones"));
    }

    #[test]
    fn once_partitioned_the_style_is_locked_until_the_disk_is_empty_again() {
        let r = blank("GPT");
        let make = create(&r, Style::Mbr, |s| vec![vol(s, 10 * GIB, Some('E'), "NTFS", "")]);
        let (view, ..) = project(&r, std::slice::from_ref(&make));
        assert_eq!(view.scan.disks[0].style, "MBR");
        // With a partition on it, a second creation cannot switch the table back.
        let back = create(&view.scan, Style::Gpt, |s| vec![vol(s, GIB, None, "NTFS", "")]);
        let q = [make.clone(), back];
        assert!(project(&r, &q).2.unwrap().contains("estilo"));
        // After deleting it the disk is empty again and can.
        let del = on(&r, std::slice::from_ref(&make), MIB, OpKind::Delete);
        let (view, ..) = project(&r, &[make.clone(), del.clone()]);
        let back = create(&view.scan, Style::Gpt, |s| vec![vol(s, GIB, None, "NTFS", "")]);
        let (view, fit, why) = project(&r, &[make, del, back]);
        assert_eq!((fit, why), (3, None));
        assert_eq!(view.scan.disks[0].style, "GPT");
    }

    #[test]
    fn only_the_part_of_the_queue_that_fits_is_kept() {
        let r = real();
        let a = on(&r, &[], MIB, OpKind::Label { label: "Uno".into() });
        let bad = QueuedOp { kind: OpKind::Letter { new: 'F' }, ..a.clone() }; // F: is already its letter
        let c = QueuedOp { kind: OpKind::Label { label: "Tres".into() }, ..a.clone() };
        let (view, fit, why) = project(&r, &[a, bad, c]);
        assert_eq!(fit, 1);
        assert!(why.is_some());
        assert_eq!(view.scan.disks[0].items[0].label, "Uno", "what fit before the failure is shown");
    }

    #[test]
    fn labels_on_fat32_are_shown_in_uppercase_like_windows_stores_them() {
        let r = real();
        let q = vec![on(&r, &[], MIB, OpKind::Format { fs: "FAT32".into(), label: "Fotos".into() })];
        let (view, ..) = project(&r, &q);
        assert_eq!((view.scan.disks[0].items[0].fs.as_str(), view.scan.disks[0].items[0].label.as_str()), ("FAT32", "FOTOS"));
        let q2 = [q[0].clone(), on(&r, &q, MIB, OpKind::Label { label: "Otra".into() })];
        assert_eq!(project(&r, &q2).0.scan.disks[0].items[0].label, "OTRA");
        assert_eq!(project(&r, &q2).0.scan.disks[0].items[0].free, None, "what it holds is unknown after formatting");
    }

    #[test]
    fn a_pending_partition_deleted_in_the_same_queue_leaves_no_trace() {
        let r = real();
        let make = create(&r, Style::Gpt, |s| vec![vol(s, GIB, Some('E'), "NTFS", "Temporal")]);
        let del = on(&r, std::slice::from_ref(&make), 10 * GIB + MIB, OpKind::Delete);
        let (view, fit, why) = project(&r, &[make, del]);
        assert_eq!((fit, why), (2, None));
        assert!(view.touched.is_empty());
        assert!(!view.scan.used_letters.contains(&'E'));
        assert_eq!(layout(&view.scan), layout(&r), "the disk looks as it did");
    }
}
