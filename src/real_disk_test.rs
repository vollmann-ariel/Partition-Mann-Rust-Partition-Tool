//! Test against a REAL disk. It is only launched by hand: it never runs on its own.
//!
//! Creates and formats test partitions on an empty disk, runs the format, change-label and
//! change-letter operations on them, checks each result with a fresh scan and, when done,
//! deletes what it created and leaves the disk as it was (also if something fails halfway).
//!
//! Phases: (1) create three partitions, (2) label, letter and format on them, (3) create on the
//! empty disk switching it to MBR and (4) create on the empty disk switching it back to GPT, which
//! makes Windows add a 16 MiB reserved partition at the start that is removed afterwards.
//!
//! Safeguards:
//! * It is marked `#[ignore]`: a normal `cargo test` does not run it.
//! * It requires administrator rights.
//! * The disk is given by number, name and serial number, and all three must match.
//! * The disk must be online, not the Windows one, and have no partitions.
//! * Only the partitions the test itself created are deleted (by their exact position) and, when
//!   returning the disk to GPT, the reserved partition that Windows adds on its own; all of it only
//!   if the disk's serial number is still the expected one.
//!
//! Usage, in an administrator console:
//!
//! ```text
//! set PM_REAL_DISK=0
//! set PM_REAL_DISK_NAME=<disk name exactly as the application shows it>
//! set PM_REAL_DISK_SERIAL=<serial number>
//! cargo test real_disk -- --ignored --nocapture --test-threads=1
//! ```

use crate::disks::{self, Disk, Item, Kind, Scan};
use crate::ops::{self, OpKind, QueuedOp};
use crate::plan::{self, Plan, Style, GIB, MIB};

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
fn plan_with(area: &plan::Area, scan: &Scan, style: Style, layout: &Layout) -> Plan {
    let mut plan = Plan::new(area.size, style, layout.len(), ops::free_letters(scan, &[]), area.existing_primaries);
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
    let letters = ops::free_letters(&scan0, &[]);
    let layout: &Layout = &[
        (0, 2 * GIB, "NTFS", "PMT-NTFS", 4096, Some(letters[0])),
        (3 * GIB, GIB, "FAT32", "PMT-FAT32", 0, Some(letters[1])),
        (4 * GIB + 512 * MIB, 512 * MIB, "exFAT", "PMT-EXFAT", 0, None),
    ];
    let spec = plan_with(&area, &scan0, Style::of_disk(&original_style), layout)
        .to_spec(&area, &disk0)
        .expect("the plan does not become an operation");
    let op = QueuedOp::create(number, spec.clone());
    ops::check_queue(&[], &op).expect("queue");
    ops::verify(&scan0, &op).expect("the pre-check rejected the plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("the creation failed");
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
    let queued = |it: &Item, kind: OpKind| QueuedOp {
        disk: number,
        part: it.number.expect("partition without a number"),
        size: it.size,
        letter: it.letter.expect("partition without a letter"),
        kind,
    };
    let (first, second) = (spec.volumes[0].offset, spec.volumes[1].offset);

    let op = queued(item_at(&disk1, first), OpKind::Label { label: "PMT-RENAMED".into() });
    println!("{}", op.describe());
    ops::verify(&scan1, &op).expect("label: pre-check");
    ops::execute(&op, false).expect("label");
    let (scan2, disk2) = fresh(number);
    assert_eq!(item_at(&disk2, first).label, "PMT-RENAMED");

    let new = ops::free_letters(&scan2, &[]).into_iter().find(|c| !spec.volumes.iter().any(|v| v.letter == Some(*c))).unwrap();
    let op = queued(item_at(&disk2, second), OpKind::Letter { new });
    println!("{}", op.describe());
    ops::verify(&scan2, &op).expect("letter: pre-check");
    ops::execute(&op, false).expect("letter");
    let (scan3, disk3) = fresh(number);
    assert_eq!(item_at(&disk3, second).letter, Some(new));

    // exFAT stores 11 characters at most: with 12, Windows formats and leaves the label empty without
    // warning (that is how the first run failed), so the pre-check must reject it.
    let too_long = OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMAT".into() };
    assert!(
        ops::verify(&scan3, &queued(item_at(&disk3, first), too_long)).is_err(),
        "a 12-character label on exFAT must be rejected before touching the disk"
    );
    let op = queued(item_at(&disk3, first), OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMA".into() });
    println!("{}", op.describe());
    ops::verify(&scan3, &op).expect("format: pre-check");
    ops::execute(&op, false).expect("format (includes the post-check)");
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
    let layout: &Layout = &[
        (0, GIB, "NTFS", "PMT-MBR1", 0, Some(ops::free_letters(&scan5, &[])[0])),
        (2 * GIB, 512 * MIB, "FAT32", "PMT-MBR2", 0, Some(ops::free_letters(&scan5, &[])[1])),
    ];
    let spec = plan_with(&area, &scan5, Style::Mbr, layout).to_spec(&area, &disk5).expect("MBR plan");
    let op = QueuedOp::create(number, spec.clone());
    ops::verify(&scan5, &op).expect("the pre-check rejected the MBR plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("the creation on MBR failed");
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
    let layout: &Layout = &[(0, GIB, "NTFS", "PMT-GPT1", 0, Some(ops::free_letters(&scan7, &[])[0]))];
    let spec = plan_with(&area, &scan7, Style::Gpt, layout).to_spec(&area, &disk7).expect("GPT plan");
    let op = QueuedOp::create(number, spec.clone());
    ops::verify(&scan7, &op).expect("the pre-check rejected the GPT plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("the creation on GPT failed");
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
