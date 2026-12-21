//! Applies the queue: first checks all of it, then runs it one operation at a time.
//!
//! The window uses it for "Aplicar" (Apply) and the real-disk test uses the very same function, so what
//! the test proves is what the button does.
//!
//! 1. The whole queue is checked, in order, against the preview it leads to (`preview::step`). If any
//!    operation does not fit what the ones before it leave, nothing is written.
//! 2. Then each operation is checked against a fresh scan of the real disks right before running it, and
//!    its result is checked with another scan (`ops::execute`), which is also the fresh scan for the
//!    next operation. If something is not as expected the queue stops there.

use std::time::Duration;

use crate::disks::{self, Scan};
use crate::ops::{self, QueuedOp};
use crate::preview::{self, Touched};

/// How long a step lasts when simulating, so the progress can be seen.
const SIMULATED_STEP: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_millis(700) };

/// Reads the disks and applies the queue. With `dry_run` it writes nothing: every operation is still
/// checked, one after the other, against what the previous ones would leave. `progress` is told which
/// operation (its index) is about to run. Returns how many ran.
pub fn run_queue(queue: &[QueuedOp], dry_run: bool, progress: &mut dyn FnMut(usize, &QueuedOp)) -> Result<usize, String> {
    run_from(disks::scan()?, queue, dry_run, progress)
}

pub fn run_from(first: Scan, queue: &[QueuedOp], dry_run: bool, progress: &mut dyn FnMut(usize, &QueuedOp)) -> Result<usize, String> {
    let mut model = first.clone();
    let mut touched = Touched::new();
    for op in queue {
        preview::step(&mut model, &mut touched, op).map_err(|e| format!("No se aplicó nada. «{}»: {e}", op.describe()))?;
    }

    let mut state = first;
    for (i, op) in queue.iter().enumerate() {
        progress(i, op);
        if dry_run {
            std::thread::sleep(SIMULATED_STEP);
            preview::step(&mut state, &mut touched, op).map_err(|e| format!("Falló «{}»: {e}", op.describe()))?;
            continue;
        }
        ops::verify(&state, op).map_err(|e| {
            format!("«{}» ya no encaja con el estado real de los discos: {e}\nLas operaciones restantes no se ejecutaron.", op.describe())
        })?;
        state = ops::execute(op, &state)
            .map_err(|e| format!("Falló «{}»: {e}\nLas operaciones restantes no se ejecutaron.", op.describe()))?;
    }
    Ok(queue.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::{with_gaps, Disk, Item, Kind};
    use crate::ops::{CreateSpec, NewVolume, OpKind};
    use crate::plan::{Style, GIB, MIB};

    fn part(letter: char, offset: u64, size: u64) -> Item {
        Item {
            number: Some(1),
            offset,
            size,
            letter: Some(letter),
            label: "Vieja".into(),
            fs: "NTFS".into(),
            free: Some(size / 2),
            kind: Kind::Data,
            is_boot: false,
            is_system: false,
            is_active: false,
            is_hidden: false,
            bitlocker: None,
        }
    }

    fn real() -> Scan {
        Scan {
            elevated: true,
            sys_drive: Some('C'),
            exe_drive: Some('D'),
            used_letters: vec!['C', 'D', 'F'],
            disks: vec![Disk {
                number: 1,
                name: "Disco".into(),
                size: 100 * GIB,
                style: "GPT".into(),
                bus: "SATA".into(),
                serial: "SN".into(),
                is_system: false,
                offline: false,
                read_only: false,
                health: "Healthy".into(),
                items: with_gaps(vec![part('F', MIB, 10 * GIB)], 100 * GIB),
                extended: None,
            }],
            ..Default::default()
        }
    }

    fn create(s: &Scan) -> QueuedOp {
        let d = &s.disks[0];
        let gap = d.items.iter().find(|i| i.kind == Kind::Unallocated).unwrap();
        let start = gap.offset;
        let volume = |offset, letter| NewVolume { offset, size: 2 * GIB, letter, label: "Nueva".into(), fs: "NTFS".into(), cluster: 0 };
        let spec = CreateSpec {
            disk_style: d.style.clone(),
            style: Style::Gpt,
            gap_offset: gap.offset,
            gap_size: gap.size,
            volumes: vec![volume(start, Some('E')), volume(start + 2 * GIB, Some('G'))],
        };
        QueuedOp::create(d, spec)
    }

    /// Operation on the partition that starts at `offset` in the preview of `queue`.
    fn on(real: &Scan, queue: &[QueuedOp], offset: u64, kind: OpKind) -> QueuedOp {
        let (view, ..) = preview::project(real, queue);
        let d = &view.scan.disks[0];
        QueuedOp::on_partition(d, d.items.iter().find(|i| i.number.is_some() && i.offset == offset).unwrap(), kind)
    }

    #[test]
    fn a_stacked_queue_runs_in_order_and_reports_each_step() {
        let r = real();
        let mut q = vec![create(&r)];
        let created = 10 * GIB + MIB;
        q.push(on(&r, &q, created, OpKind::Label { label: "Otra".into() }));
        q.push(on(&r, &q, created + 2 * GIB, OpKind::Delete));
        q.push(on(&r, &q, MIB, OpKind::Delete));

        let mut seen = Vec::new();
        let ran = run_from(r, &q, true, &mut |i, op| seen.push((i, op.describe()))).unwrap();
        assert_eq!(ran, 4);
        assert_eq!(seen.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 1, 2, 3]);
        assert!(seen[2].1.starts_with("Eliminar G: Nueva(NTFS)"), "{}", seen[2].1);
    }

    #[test]
    fn nothing_runs_when_an_operation_does_not_fit_the_ones_before_it() {
        let r = real();
        let q = [on(&r, &[], MIB, OpKind::Delete)];
        let bad = on(&r, &[], MIB, OpKind::Label { label: "Tarde".into() }); // the partition is gone by then
        let mut called = false;
        let err = run_from(r, &[q[0].clone(), bad], true, &mut |_, _| called = true).unwrap_err();
        assert!(err.starts_with("No se aplicó nada. «Cambiar etiqueta de F: a \"Tarde\"»"), "{err}");
        assert!(!called, "not even the first one starts");
    }

    #[test]
    fn an_empty_queue_runs_nothing() {
        assert_eq!(run_from(real(), &[], true, &mut |_, _| panic!("nothing to report")), Ok(0));
    }
}
