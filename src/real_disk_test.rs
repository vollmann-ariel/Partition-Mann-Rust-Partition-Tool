//! Tests against a REAL disk. They are only launched by hand: they never run on their own.
//!
//! * `real_disk_stacked_changes_and_delete` works inside a free gap of a GPT disk, which may already
//!   hold partitions (they are never touched). It does what a user does in the window: queues changes one
//!   on top of the other, each planned on the preview of the previous ones (create three partitions,
//!   label one, change another one's letter, reformat, delete one in the middle, create again in the space
//!   that frees up reusing the letter that freed up, delete one that has no letter), applies the whole
//!   queue in a single call to `apply::run_queue`, which is what the "Aplicar" button runs, and
//!   compares what the preview predicted with what Windows left. It then deletes what is left of its own
//!   the same way and checks that the disk is exactly as it was.
//! * `real_disk_delete_named_partition` deletes ONE partition the user asked to get rid of, found by its
//!   start (`PM_REAL_PART_OFFSET`) and drive letter (`PM_REAL_PART_LETTER`), and only if it is the only
//!   partition on the disk. It goes through `apply::run_queue`, like the "Aplicar" button.
//! * `real_disk_create_format_and_cleanup` needs an EMPTY disk: it creates and formats test partitions,
//!   runs the format, change-label and change-letter operations on them, and switches the table style
//!   (MBR and back to GPT, which makes Windows add a 16 MiB reserved partition that is removed afterwards).
//!
//! Safeguards:
//! * They are marked `#[ignore]`: a normal `cargo test` does not run them.
//! * They require administrator rights.
//! * The disk is given by number, name and serial number, and all three must match.
//! * The disk must be online and not the Windows one.
//! * Every operation they queue is checked to lie inside the free gap chosen at the start; nothing that
//!   was on the disk is a target. At the end the partitions that were already there must be unchanged.
//! * The partitions they created are removed on exit, even if a test fails halfway, by their exact
//!   position and only if the disk's serial number is still the expected one.
//!
//! Usage, in an administrator console:
//!
//! ```text
//! set PM_REAL_DISK=0
//! set PM_REAL_DISK_NAME=<disk name exactly as the application shows it>
//! set PM_REAL_DISK_SERIAL=<serial number>
//! cargo test real_disk -- --ignored --nocapture --test-threads=1
//! ```

use crate::apply;
use crate::disks::{self, Disk, Item, Kind, Scan};
use crate::ops::{self, OpKind, QueuedOp};
use crate::plan::{self, Plan, Style, GIB, MIB};
use crate::preview::{self, Preview};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("missing environment variable {name}"))
}

/// Partitions of every disk except `skip`: (disk, number, start, size).
fn snapshot(scan: &Scan, skip: u32) -> Vec<(u32, Option<u32>, u64, u64)> {
    scan.disks
        .iter()
        .filter(|d| d.number != skip)
        .flat_map(|d| d.items.iter().map(move |i| (d.number, i.number, i.offset, i.size)))
        .collect()
}

fn fresh(number: u32) -> (Scan, Disk) {
    let scan = disks::scan().expect("could not read the disks");
    let disk = scan.disks.iter().find(|d| d.number == number).expect("the disk no longer exists").clone();
    (scan, disk)
}

fn disk_of(scan: &Scan, number: u32) -> &Disk {
    scan.disks.iter().find(|d| d.number == number).expect("the disk is not in the scan")
}

fn item_at(disk: &Disk, offset: u64) -> &Item {
    disk.items
        .iter()
        .find(|i| i.number.is_some() && i.offset == offset)
        .unwrap_or_else(|| panic!("no partition at offset {offset}"))
}

fn show(disk: &Disk) {
    println!("   style {}", disk.style);
    for i in &disk.items {
        println!(
            "   {:?} n={:?} start={} size={} letter={:?} format={} label={:?}",
            i.kind, i.number, i.offset, i.size, i.letter, i.fs, i.label
        );
    }
}

/// Deletes the test partitions (by their exact position) on exit, even if the test fails.
struct Cleanup {
    disk: u32,
    serial: String,
    offsets: Vec<u64>,
}

impl Cleanup {
    fn run(&mut self) -> Result<(), String> {
        if self.offsets.is_empty() {
            return Ok(());
        }
        let list = self.offsets.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        disks::run_powershell(
            "$d = Get-Disk -Number ([int]$env:PM_DISK)\n\
             if (([string]$d.SerialNumber).Trim() -ne $env:PM_SERIAL) { throw 'This is not the test disk.' }\n\
             $offs = @($env:PM_OFFSETS -split ',' | ForEach-Object { [uint64]$_ })\n\
             Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | Where-Object { $offs -contains [uint64]$_.Offset } | Remove-Partition -Confirm:$false",
            &[("PM_DISK", self.disk.to_string()), ("PM_SERIAL", self.serial.clone()), ("PM_OFFSETS", list)],
        )?;
        self.offsets.clear();
        Ok(())
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Err(e) = self.run() {
            eprintln!("CLEAN-UP FAILED! Delete the test partitions of disk {} by hand: {e}", self.disk);
        }
    }
}

/// Returns the (empty) disk to its original table style on exit, even if the test fails.
struct RestoreStyle {
    disk: u32,
    serial: String,
    style: String,
}

impl RestoreStyle {
    fn run(&self) -> Result<(), String> {
        disks::run_powershell(
            "$d = Get-Disk -Number ([int]$env:PM_DISK)\n\
             if (([string]$d.SerialNumber).Trim() -ne $env:PM_SERIAL) { throw 'This is not the test disk.' }\n\
             if ($d.PartitionStyle.ToString() -ne $env:PM_STYLE) {\n\
                 if (@(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue).Count -ne 0) { throw 'The disk has partitions.' }\n\
                 Set-Disk -Number $d.Number -PartitionStyle $env:PM_STYLE\n\
             }\n\
             # Converting an empty disk to GPT makes Windows add a reserved partition; the disk started with none.\n\
             if ($env:PM_STYLE -eq 'GPT') {\n\
                 Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue | Where-Object { $_.Type -eq 'Reserved' } | Remove-Partition -Confirm:$false\n\
             }",
            &[("PM_DISK", self.disk.to_string()), ("PM_SERIAL", self.serial.clone()), ("PM_STYLE", self.style.clone())],
        )
        .map(|_| ())
    }
}

impl Drop for RestoreStyle {
    fn drop(&mut self) {
        if let Err(e) = self.run() {
            eprintln!("COULD NOT RESTORE STYLE {} of disk {}!: {e}", self.style, self.disk);
        }
    }
}

type Layout = [(u64, u64, &'static str, &'static str, u32, Option<char>)];

/// A plan with the partitions placed by hand: (start, size, format, label, cluster size, letter).
/// `scan` is what the plan is made on: the real disks or the preview of the queue so far.
fn plan_with(area: &plan::Area, scan: &Scan, style: Style, layout: &Layout) -> Plan {
    let mut plan = Plan::new(area.size, style, layout.len(), ops::free_letters(scan), area.existing_primaries);
    for (part, &(start, size, fs, label, cluster, letter)) in plan.parts.iter_mut().zip(layout) {
        part.start = start;
        part.size = size;
        part.fs = fs.into();
        part.label = label.into();
        part.cluster = cluster;
        part.letter = letter;
    }
    assert!(plan.issues().is_empty(), "invalid test plan: {:?}", plan.issues());
    plan
}

// ---------------------------------------------------------------- stacked changes

/// What the map shows of a disk, to compare a prediction with what Windows left: where each span starts
/// and how long it is, what it is, its letter, its format and its label. Not the partition number (the
/// preview makes it up) nor the free space inside a volume (the preview cannot know it).
type Shape = Vec<(u64, u64, Kind, Option<char>, String, String)>;

fn shape(disk: &Disk) -> Shape {
    disk.items
        .iter()
        .map(|i| (i.offset, i.size, i.kind, i.letter, i.fs.to_uppercase(), i.label.clone()))
        .collect()
}

fn assert_same_shape(what: &str, predicted: &Disk, real: &Disk) {
    if shape(predicted) != shape(real) {
        println!("   PREDICTED:");
        show(predicted);
        println!("   REAL:");
        show(real);
    }
    assert_eq!(shape(predicted), shape(real), "{what}: the preview did not predict what Windows left");
}

/// The preview of the queue, which must fit all the way (as the window shows it).
fn project_all(scan: &Scan, queue: &[QueuedOp]) -> Preview {
    let (preview, fit, problem) = preview::project(scan, queue);
    assert_eq!(fit, queue.len(), "the preview stops at an operation: {problem:?}");
    preview
}

/// An operation on a partition found on the preview, as the window builds it when the user picks it on the map.
fn on_preview(preview: &Preview, disk: u32, offset: u64, kind: OpKind) -> QueuedOp {
    let (d, it) = ops::find_at(&preview.scan, disk, offset).expect("the partition is not on the preview");
    QueuedOp::on_partition(d, it, kind)
}

/// Every operation must stay inside `[start, end)` of the disk: the free gap reserved for the test.
fn assert_inside(queue: &[QueuedOp], disk: u32, start: u64, end: u64) {
    for op in queue {
        let (from, to) = match &op.kind {
            OpKind::Create(spec) => (
                spec.volumes.first().map_or(0, |v| v.offset),
                spec.volumes.last().map_or(0, |v| v.offset + v.size),
            ),
            _ => (op.target.offset, op.target.offset + op.target.size),
        };
        assert!(
            op.disk == disk && from >= start && to <= end,
            "«{}» is not inside the gap reserved for the test",
            op.describe()
        );
    }
}

/// The partitions that were on the disk before the test have to be exactly as they were.
fn assert_kept(kept: &[Item], disk: &Disk) {
    for k in kept {
        let now = item_at(disk, k.offset);
        assert_eq!(
            (k.number, k.size, k.letter, &k.label, &k.fs, k.kind, k.is_boot, k.is_system),
            (now.number, now.size, now.letter, &now.label, &now.fs, now.kind, now.is_boot, now.is_system),
            "a partition that was already on the disk has changed"
        );
    }
}

/// The deletion guards, on the real disks: what belongs to Windows or to this program must be refused.
fn assert_guards_hold(scan: &Scan) {
    let mut refused = 0;
    for d in &scan.disks {
        for it in d.items.iter().filter(|i| i.number.is_some()) {
            let letter_in_use_by_us = it.letter.is_some() && (it.letter == scan.sys_drive || it.letter == scan.exe_drive);
            if d.is_system || it.is_boot || it.is_system || letter_in_use_by_us {
                assert!(
                    ops::check_delete(scan, d, it).is_err(),
                    "deleting {} (disk {}) would be allowed",
                    it.title(),
                    d.number
                );
                refused += 1;
            }
        }
    }
    println!("   the guards refuse to delete {refused} partitions of Windows or of this program");
}

/// Runs the queue as the "Aplicar" button does, and reads the disks again.
fn apply_queue(queue: &[QueuedOp], number: u32) -> (Scan, Disk) {
    let total = queue.len();
    let ran = apply::run_queue(queue, false, &mut |i, op| println!("   [{}/{total}] {}", i + 1, op.describe()))
        .unwrap_or_else(|e| panic!("the queue failed: {e}"));
    assert_eq!(ran, total);
    fresh(number)
}

#[test]
#[ignore = "writes to a real disk: see the documentation of this module"]
fn real_disk_stacked_changes_and_delete() {
    let number: u32 = var("PM_REAL_DISK").parse().expect("PM_REAL_DISK must be a number");
    let (name, serial) = (var("PM_REAL_DISK_NAME"), var("PM_REAL_DISK_SERIAL"));

    // ---- Starting conditions: it aborts before touching anything if something does not add up.
    let (scan0, disk0) = fresh(number);
    assert!(scan0.elevated, "administrator rights are required");
    assert_eq!((disk0.name.as_str(), disk0.serial.as_str()), (name.as_str(), serial.as_str()), "not the expected disk");
    assert!(!disk0.is_system && !disk0.offline && !disk0.read_only, "the disk is not suitable");
    assert_eq!(disk0.style, "GPT", "this test needs a GPT disk, so that the table never changes");
    ops::check_create_disk(&scan0, &disk0).expect("the application would not create partitions on this disk");
    let others = snapshot(&scan0, number);
    let before = shape(&disk0);
    let kept: Vec<Item> = disk0.items.iter().filter(|i| i.number.is_some()).cloned().collect();
    println!("Disk {number}: {} ({}), {} bytes, with {} partitions that stay untouched", disk0.name, disk0.bus, disk0.size, kept.len());
    assert_guards_hold(&scan0);

    // The test works only inside this free gap.
    let area = plan::find_area(&disk0, None).expect("no free gap");
    assert!(area.size >= 3 * GIB, "the free gap is too small for the test");
    let (start, end) = (area.offset, area.offset + area.size);
    println!("Free gap used: from {start} to {end}");
    let free = ops::free_letters(&scan0);
    assert!(free.len() >= 3, "not enough free drive letters");
    let (l1, l2, l3) = (free[free.len() - 1], free[free.len() - 2], free[free.len() - 3]);

    // Where everything goes, known beforehand so that the clean-up guard exists before the first write.
    let (a, b, c) = (start, start + GIB, start + 2 * GIB);
    let d = a + 512 * MIB; // the space B leaves, right after A
    assert!([a, b, c, d].iter().all(|&o| kept.iter().all(|k| o < k.offset || o >= k.offset + k.size)), "a test position falls on a partition");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: vec![a, b, c, d] };

    // ---- Phase 1: the queue, built the way the window builds it: every change planned on the preview of the previous ones.
    println!("\n== Phase 1: stack the changes on the preview ==");
    let mut queue: Vec<QueuedOp> = Vec::new();

    // 1. Three partitions in a row: NTFS with a letter, FAT32 with a letter and exFAT without one.
    let layout: &Layout = &[
        (0, 512 * MIB, "NTFS", "PMT-A", 4096, Some(l1)),
        (GIB, 256 * MIB, "FAT32", "PMT-B", 0, Some(l2)),
        (2 * GIB, 256 * MIB, "exFAT", "PMT-C", 0, None),
    ];
    let spec = plan_with(&area, &scan0, Style::Gpt, layout).to_spec(&area, &disk0).expect("the plan does not become an operation");
    assert_eq!(spec.volumes.iter().map(|v| v.offset).collect::<Vec<_>>(), [a, b, c]);
    let op = QueuedOp::create(&disk0, spec);
    ops::verify(&scan0, &op).expect("the pre-check rejected the creation");
    queue.push(op);

    // 2. Label the first partition, which does not exist yet.
    let pv = project_all(&scan0, &queue);
    queue.push(on_preview(&pv, number, a, OpKind::Label { label: "PMT-A2".into() }));

    // 3. Another letter for the second one.
    let pv = project_all(&scan0, &queue);
    queue.push(on_preview(&pv, number, b, OpKind::Letter { new: l3 }));

    // 4. Format the first one again, as exFAT.
    let pv = project_all(&scan0, &queue);
    queue.push(on_preview(&pv, number, a, OpKind::Format { fs: "exFAT".into(), label: "PMT-A3".into() }));

    // 5. Delete the second one, in the middle: its space and its letter (l3) are free again.
    let pv = project_all(&scan0, &queue);
    queue.push(on_preview(&pv, number, b, OpKind::Delete));

    // 6. Create in the space that freed up, with the letter that freed up. The plan is made on the preview.
    let pv = project_all(&scan0, &queue);
    let pdisk = disk_of(&pv.scan, number);
    let freed = pdisk.items.iter().find(|i| i.kind == Kind::Unallocated && i.offset == d).expect("the preview does not show the freed space");
    println!("Freed space on the preview: from {} to {}", freed.offset, freed.offset + freed.size);
    assert!(ops::free_letters(&pv.scan).contains(&l3), "the preview does not free the letter of the deleted partition");
    let area2 = plan::find_area(pdisk, Some(freed.offset)).expect("no area on the freed space");
    assert_eq!(area2.offset, d);
    let layout2: &Layout = &[(0, 128 * MIB, "NTFS", "PMT-D", 0, Some(l3))];
    let spec2 = plan_with(&area2, &pv.scan, Style::Gpt, layout2).to_spec(&area2, pdisk).expect("the second plan does not become an operation");
    let op = QueuedOp::create(pdisk, spec2);
    ops::verify(&pv.scan, &op).expect("the pre-check rejected the second creation");
    queue.push(op);

    // 7. Delete the one that has no letter.
    let pv = project_all(&scan0, &queue);
    queue.push(on_preview(&pv, number, c, OpKind::Delete));

    let predicted = project_all(&scan0, &queue);
    println!("Queue:");
    for (i, op) in queue.iter().enumerate() {
        println!("   {}. {}", i + 1, op.describe());
    }
    println!("Preview of the result:");
    show(disk_of(&predicted.scan, number));
    assert_inside(&queue, number, start, end);

    // ---- Phase 2: an operation that cannot be done stops everything before anything is written.
    println!("\n== Phase 2: a queue with an impossible operation writes nothing ==");
    let mut impossible = queue.clone();
    // C has no letter and does not even exist on the last preview: it is no longer there.
    impossible.push(on_preview(&project_all(&scan0, &queue[..1]), number, c, OpKind::Label { label: "NOPE".into() }));
    let error = apply::run_queue(&impossible, false, &mut |_, op| panic!("«{}» ran although the queue cannot be applied", op.describe()))
        .expect_err("a queue with an impossible operation was accepted");
    println!("   refused: {error}");
    assert!(error.starts_with("No se aplicó nada"), "{error}");
    assert_eq!(shape(&fresh(number).1), before, "the failed pre-check changed the disk");

    // ---- Phase 3: apply the whole queue in one go and compare it with what was predicted.
    println!("\n== Phase 3: apply the queue ==");
    let (scan1, disk1) = apply_queue(&queue, number);
    show(&disk1);
    assert_same_shape("after the queue", disk_of(&predicted.scan, number), &disk1);
    for l in [l1, l2, l3] {
        assert_eq!(scan1.used_letters.contains(&l), predicted.scan.used_letters.contains(&l), "the preview got the use of letter {l}: wrong");
    }
    assert_kept(&kept, &disk1);
    assert_eq!(snapshot(&scan1, number), others, "other disks changed");
    assert_eq!(item_at(&disk1, a).letter, Some(l1));
    assert_eq!(item_at(&disk1, d).letter, Some(l3), "the freed letter did not go to the new partition");
    assert!(disk1.items.iter().all(|i| i.number.is_none() || i.offset != b && i.offset != c), "a deleted partition is still there");

    // ---- Phase 4: delete what is left of the test, picking the partitions on the map as the user would.
    println!("\n== Phase 4: delete the test partitions ==");
    let mut cleanup_queue = Vec::new();
    for offset in [d, a] {
        let pv = project_all(&scan1, &cleanup_queue);
        cleanup_queue.push(on_preview(&pv, number, offset, OpKind::Delete));
    }
    // Deleting what the test created must give the disk back as it was: the preview has to say so too.
    let predicted = project_all(&scan1, &cleanup_queue);
    if shape(disk_of(&predicted.scan, number)) != before {
        show(disk_of(&predicted.scan, number));
    }
    assert_eq!(shape(disk_of(&predicted.scan, number)), before, "the preview of the clean-up does not give the original disk back");
    assert_inside(&cleanup_queue, number, start, end);
    let (scan2, disk2) = apply_queue(&cleanup_queue, number);
    show(&disk2);
    assert_eq!(shape(&disk2), before, "the disk is not as it was");
    assert_eq!(disk2.style, disk0.style);
    assert_kept(&kept, &disk2);
    assert_eq!(snapshot(&scan2, number), others, "other disks changed");
    for l in [l1, l2, l3] {
        assert!(!scan2.used_letters.contains(&l), "the letter {l}: was not freed");
    }

    // What the guard would still have deleted: nothing, because the application already did.
    cleanup.run().expect("the clean-up guard failed");
    let (_, disk3) = fresh(number);
    assert_eq!(shape(&disk3), before, "the clean-up guard found something left over");
    println!("\nAll correct: disk {number} is as it was, with its {} partitions untouched.", kept.len());
}

// ---------------------------------------------------------------- delete one partition

#[test]
#[ignore = "writes to a real disk: see the documentation of this module"]
fn real_disk_delete_named_partition() {
    let number: u32 = var("PM_REAL_DISK").parse().expect("PM_REAL_DISK must be a number");
    let (name, serial) = (var("PM_REAL_DISK_NAME"), var("PM_REAL_DISK_SERIAL"));
    let offset: u64 = var("PM_REAL_PART_OFFSET").parse().expect("PM_REAL_PART_OFFSET must be a number");
    let letter: char = var("PM_REAL_PART_LETTER").chars().next().expect("PM_REAL_PART_LETTER is empty");

    // ---- Starting conditions: it aborts before touching anything if something does not add up.
    let (scan0, disk0) = fresh(number);
    assert!(scan0.elevated, "administrator rights are required");
    assert_eq!((disk0.name.as_str(), disk0.serial.as_str()), (name.as_str(), serial.as_str()), "not the expected disk");
    assert!(!disk0.is_system && !disk0.offline && !disk0.read_only, "the disk is not suitable");
    assert_guards_hold(&scan0);
    let target = item_at(&disk0, offset);
    assert_eq!(target.letter, Some(letter), "the partition at that position does not have the expected letter");
    let partitions = disk0.items.iter().filter(|i| i.number.is_some()).count();
    assert_eq!(partitions, 1, "the disk must hold no partition besides the one to delete");
    let others = snapshot(&scan0, number);
    println!("Deleting {} ({} bytes) from disk {number}: {}", target.title(), target.size, disk0.name);

    // ---- As the window builds it, and as the button runs it.
    let op = QueuedOp::on_partition(&disk0, target, OpKind::Delete);
    ops::verify(&scan0, &op).expect("the application would not delete this partition");
    let queue = [op];
    let predicted = project_all(&scan0, &queue);
    let (scan1, disk1) = apply_queue(&queue, number);
    show(&disk1);
    assert_same_shape("after deleting", disk_of(&predicted.scan, number), &disk1);
    assert!(disk1.items.iter().all(|i| i.kind == Kind::Unallocated), "a partition is left on the disk");
    assert_eq!(disk1.style, disk0.style, "the table style changed");
    assert_eq!(snapshot(&scan1, number), others, "other disks changed");
    assert!(!scan1.used_letters.contains(&letter), "the letter {letter}: was not freed");
    println!("\nAll correct: {letter}: is gone and disk {number} is empty, with nothing else changed.");
}

// ---------------------------------------------------------------- empty disk

#[test]
#[ignore = "writes to a real disk: see the documentation of this module"]
fn real_disk_create_format_and_cleanup() {
    let number: u32 = var("PM_REAL_DISK").parse().expect("PM_REAL_DISK must be a number");
    let (name, serial) = (var("PM_REAL_DISK_NAME"), var("PM_REAL_DISK_SERIAL"));

    // ---- Starting conditions: it aborts before touching anything if something does not add up.
    let (scan0, disk0) = fresh(number);
    assert!(scan0.elevated, "administrator rights are required");
    assert_eq!((disk0.name.as_str(), disk0.serial.as_str()), (name.as_str(), serial.as_str()), "not the expected disk");
    assert!(!disk0.is_system && !disk0.offline && !disk0.read_only, "the disk is not suitable");
    assert!(disk0.items.iter().all(|i| i.kind == Kind::Unallocated), "the disk must be empty");
    let original_style = disk0.style.clone();
    let others = snapshot(&scan0, number);
    println!("Disk {number}: {} ({}), {} bytes, style {original_style}, empty", disk0.name, disk0.bus, disk0.size);

    // Declared before anything else so that it runs last on exit.
    let _restore = RestoreStyle { disk: number, serial: serial.clone(), style: original_style.clone() };

    // ---- Phase 1: three partitions with gaps, in three different formats and one without a letter.
    println!("\n== Phase 1: create three partitions ==");
    let area = plan::find_area(&disk0, None).expect("no free gap");
    let letters = ops::free_letters(&scan0);
    let layout: &Layout = &[
        (0, 2 * GIB, "NTFS", "PMT-NTFS", 4096, Some(letters[0])),
        (3 * GIB, GIB, "FAT32", "PMT-FAT32", 0, Some(letters[1])),
        (4 * GIB + 512 * MIB, 512 * MIB, "exFAT", "PMT-EXFAT", 0, None),
    ];
    let spec = plan_with(&area, &scan0, Style::of_disk(&original_style), layout)
        .to_spec(&area, &disk0)
        .expect("the plan does not become an operation");
    let op = QueuedOp::create(&disk0, spec.clone());
    ops::verify(&scan0, &op).expect("the pre-check rejected the plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, &scan0).expect("the creation failed");
    let (scan1, disk1) = fresh(number);
    show(&disk1);
    assert_eq!(disk1.style, original_style, "the table style was not supposed to change");
    ops::check_created(&scan1, number, &spec).expect("what was created does not match what was requested");
    assert_eq!(snapshot(&scan1, number), others, "other disks changed");
    println!(
        "Letter left on the partition requested without a letter: {:?}",
        item_at(&disk1, spec.volumes[2].offset).letter
    );

    // ---- Phase 2: the usual operations, on the new partitions.
    println!("\n== Phase 2: label, letter and format on what was created ==");
    let (first, second) = (spec.volumes[0].offset, spec.volumes[1].offset);

    let op = QueuedOp::on_partition(&disk1, item_at(&disk1, first), OpKind::Label { label: "PMT-RENAMED".into() });
    println!("{}", op.describe());
    ops::verify(&scan1, &op).expect("label: pre-check");
    ops::execute(&op, &scan1).expect("label");
    let (scan2, disk2) = fresh(number);
    assert_eq!(item_at(&disk2, first).label, "PMT-RENAMED");

    let new = ops::free_letters(&scan2).into_iter().find(|c| !spec.volumes.iter().any(|v| v.letter == Some(*c))).unwrap();
    let op = QueuedOp::on_partition(&disk2, item_at(&disk2, second), OpKind::Letter { new });
    println!("{}", op.describe());
    ops::verify(&scan2, &op).expect("letter: pre-check");
    ops::execute(&op, &scan2).expect("letter");
    let (scan3, disk3) = fresh(number);
    assert_eq!(item_at(&disk3, second).letter, Some(new));

    // exFAT stores 11 characters at most: with 12, Windows formats and leaves the label empty without
    // warning (that is how the first run failed), so the pre-check must reject it.
    let too_long = OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMAT".into() };
    assert!(
        ops::verify(&scan3, &QueuedOp::on_partition(&disk3, item_at(&disk3, first), too_long)).is_err(),
        "a 12-character label on exFAT must be rejected before touching the disk"
    );
    let op = QueuedOp::on_partition(&disk3, item_at(&disk3, first), OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMA".into() });
    println!("{}", op.describe());
    ops::verify(&scan3, &op).expect("format: pre-check");
    ops::execute(&op, &scan3).expect("format (includes the post-check)");
    let (_, disk4) = fresh(number);
    show(&disk4);
    let formatted = item_at(&disk4, first);
    assert_eq!((formatted.fs.as_str(), formatted.label.as_str()), ("exFAT", "PMT-REFORMA"));

    // ---- Clean-up of phase 1.
    println!("\n== Clean-up ==");
    cleanup.run().expect("could not delete the test partitions");
    let (scan5, disk5) = fresh(number);
    assert!(disk5.items.iter().all(|i| i.kind == Kind::Unallocated), "test partitions were left over");
    assert_eq!(disk5.style, original_style);
    assert_eq!(snapshot(&scan5, number), others);

    // ---- Phase 3: the empty disk changes to MBR on creating (and is then returned to its style).
    println!("\n== Phase 3: create on an empty disk, switching its table to MBR ==");
    let area = plan::find_area(&disk5, None).expect("no free gap");
    let letters = ops::free_letters(&scan5);
    let layout: &Layout = &[
        (0, GIB, "NTFS", "PMT-MBR1", 0, Some(letters[0])),
        (2 * GIB, 512 * MIB, "FAT32", "PMT-MBR2", 0, Some(letters[1])),
    ];
    let spec = plan_with(&area, &scan5, Style::Mbr, layout).to_spec(&area, &disk5).expect("MBR plan");
    let op = QueuedOp::create(&disk5, spec.clone());
    ops::verify(&scan5, &op).expect("the pre-check rejected the MBR plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, &scan5).expect("the creation on MBR failed");
    let (scan6, disk6) = fresh(number);
    show(&disk6);
    assert_eq!(disk6.style, "MBR");
    ops::check_created(&scan6, number, &spec).expect("what was created on MBR does not match what was requested");
    for v in &spec.volumes {
        assert_eq!(item_at(&disk6, v.offset).kind, Kind::Primary);
    }
    assert_eq!(snapshot(&scan6, number), others);

    println!("\n== Phase 3 clean-up ==");
    cleanup.run().expect("could not delete the test partitions (MBR)");
    let (scan7, disk7) = fresh(number);
    assert!(disk7.items.iter().all(|i| i.kind == Kind::Unallocated), "test partitions were left over");
    assert_eq!(disk7.style, "MBR", "the disk was supposed to remain MBR");

    // ---- Phase 4: the empty disk, now MBR, goes back to GPT on creating. Windows then adds a
    // 16 MiB reserved partition, so the plan has to start after it.
    println!("\n== Phase 4: create on an empty MBR disk, switching its table to GPT ==");
    let area = plan::find_area(&disk7, None).expect("no free gap");
    assert_eq!(area.offset, plan::GPT_RESERVED, "an empty disk that is not GPT leaves the first 16 MiB free");
    let layout: &Layout = &[(0, GIB, "NTFS", "PMT-GPT1", 0, Some(ops::free_letters(&scan7)[0]))];
    let spec = plan_with(&area, &scan7, Style::Gpt, layout).to_spec(&area, &disk7).expect("GPT plan");
    let op = QueuedOp::create(&disk7, spec.clone());
    ops::verify(&scan7, &op).expect("the pre-check rejected the GPT plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, &scan7).expect("the creation on GPT failed");
    let (scan8, disk8) = fresh(number);
    show(&disk8);
    assert_eq!(disk8.style, "GPT");
    ops::check_created(&scan8, number, &spec).expect("what was created on GPT does not match what was requested");
    assert_eq!(snapshot(&scan8, number), others);

    println!("\n== Final clean-up ==");
    cleanup.run().expect("could not delete the test partitions (GPT)");
    _restore.run().expect("could not return the disk to its original state");
    let (scan9, disk9) = fresh(number);
    show(&disk9);
    assert!(disk9.items.iter().all(|i| i.kind == Kind::Unallocated), "partitions were left over (test or reserved ones)");
    assert_eq!(disk9.style, original_style, "the disk did not go back to its original style");
    assert_eq!(snapshot(&scan9, number), others, "other disks changed");
    println!("\nAll correct: disk {number} is left empty with style {original_style}, as it was.");
}
