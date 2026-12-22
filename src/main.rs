#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod apply;
mod diag;
mod disks;
mod handoff;
mod ops;
mod plan;
mod preview;
#[cfg(test)]
mod real_disk_test;

use disks::{fmt_bytes, Disk, Item, Kind, Scan};
use ops::{OpKind, QueuedOp};
use plan::{PartType, Seg, Style};
use preview::Preview;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::sync::{Arc, Mutex, MutexGuard};

slint::include_modules!();

/// Application state, shared between the UI and the worker threads.
#[derive(Default)]
struct State {
    /// The disks as Windows reported them the last time they were read.
    scan: Option<Scan>,
    /// What they will look like once `pending` has been applied. The window draws this, and every new
    /// operation is planned on it, so the changes pile up one on top of the other.
    view: Preview,
    /// For each table row: (disk index, item index) in `view`. `None` on the disk headers.
    index: Vec<Option<(usize, usize)>>,
    /// Selected partition: (disk number, offset). Survives refreshes.
    selected: Option<(u32, u64)>,
    /// Disk chosen by clicking its header (disk number). Mutually exclusive with `selected`.
    selected_disk: Option<u32>,
    /// The split-disk / create-partition dialog ("Particionar disco" / "Crear partición"), when open.
    plan: Option<PlanSession>,
    /// Counts the scans taken as the new truth (refresh, end of an apply). The change watcher drops what it
    /// read if this moved while it was reading, so a slow check cannot flag a change the app already knows.
    scan_gen: u64,
    pending: Vec<QueuedOp>,
    undone: Vec<QueuedOp>,
    /// `--simulate`: everything is validated against the real disks but no write is executed.
    dry_run: bool,
    /// How many operations the previous window (the one that restarted this one as administrator) handed
    /// over. They are in `pending` and go through the same check as any queue once the disks have been read;
    /// the window says what became of them after that first read.
    handed_over: Option<usize>,
}

impl State {
    fn set_scan(&mut self, scan: Scan) {
        self.scan = Some(scan);
        self.scan_gen += 1;
    }

    fn item(&self, id: i32) -> Option<(&Disk, &Item)> {
        let (di, ii) = (*self.index.get(usize::try_from(id).ok()?)?)?;
        let disk = self.view.scan.disks.get(di)?;
        Some((disk, disk.items.get(ii)?))
    }

    fn row_of(&self, key: (u32, u64)) -> Option<i32> {
        let scan = &self.view.scan;
        self.index.iter().position(|e| match e {
            Some((di, ii)) => {
                let d = &scan.disks[*di];
                (d.number, d.items[*ii].offset) == key
            }
            None => false,
        }).map(|p| p as i32)
    }

    /// Recomputes the preview from the disks and the queue. If the queue no longer fits the disks (they
    /// changed after it was queued), the operations from the first one that does not fit are dropped and
    /// the reason is returned.
    fn refresh_view(&mut self) -> Option<String> {
        let Some(real) = self.scan.as_ref() else {
            self.view = Preview::default();
            return None;
        };
        let (view, fit, why) = preview::project(real, &self.pending);
        self.view = view;
        let dropped = self.pending.len() - fit;
        if dropped == 0 {
            return None;
        }
        self.pending.truncate(fit);
        self.undone.clear();
        Some(format!(
            "Se descartaron {dropped} operación(es) pendiente(s) porque ya no encajan con el estado de los discos: {}",
            why.unwrap_or_default()
        ))
    }

    /// If the selected partition is not in the preview any more (it was deleted, or the operation that made
    /// it was undone), selects whatever is at that position now, usually the free space left in its place.
    fn settle_selection(&mut self) {
        let Some((disk, offset)) = self.selected else { return };
        let found = self
            .view
            .scan
            .disks
            .iter()
            .find(|d| d.number == disk)
            .and_then(|d| d.items.iter().find(|i| i.offset <= offset && offset < i.offset + i.size));
        self.selected = found.map(|i| (disk, i.offset));
    }

    /// Everything that follows from the disks and the queue, except pushing it to the window: the preview,
    /// the rows and cards it is drawn as, and the selection. Also returns the notice, if the queue had to
    /// be trimmed.
    fn recompute(&mut self) -> (Option<String>, Models) {
        let notice = self.refresh_view();
        let models = build_models(&self.view);
        self.index.clone_from(&models.2);
        self.settle_selection();
        (notice, models)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn strings<I: IntoIterator<Item = String>>(it: I) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(it.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

// ---------------------------------------------------------------- view

fn kind_text(it: &Item) -> &'static str {
    match it.kind {
        Kind::Data => "GPT (Datos)",
        Kind::Efi => "GPT (Sistema EFI)",
        Kind::Msr => "GPT (Reservada)",
        Kind::Recovery => "Recuperación",
        Kind::Primary => "Primaria",
        Kind::Logical => "Lógica",
        Kind::Unallocated => "No asignado",
    }
}

/// Bar colour: 0 primary (blue), 1 logical (green), 2 unallocated (checkered).
fn tone(k: Kind) -> i32 {
    match k {
        Kind::Logical => 1,
        Kind::Unallocated => 2,
        _ => 0,
    }
}

/// Title of the operations panel: "Unidad (C:)". A partition the queue is going to create has no real
/// number yet, so it is not given one.
fn sel_title(disk: &Disk, it: &Item, pending: bool) -> String {
    match (it.kind, it.letter, it.number) {
        (Kind::Unallocated, _, _) => "Espacio sin asignar".into(),
        (_, Some(l), _) => format!("Unidad ({l}:)"),
        (_, None, Some(_)) if pending => format!("Partición nueva (Disco {})", disk.number),
        (_, None, Some(n)) => format!("Partición {n} (Disco {})", disk.number),
        _ => "Partición".into(),
    }
}

fn status_text(it: &Item) -> String {
    let mut f = Vec::new();
    if it.is_boot { f.push("Arranque"); }
    if it.is_system { f.push("Sistema"); }
    if it.is_active { f.push("Activo"); }
    if it.is_hidden { f.push("Oculto"); }
    match it.bitlocker {
        Some(true) => f.push("BitLocker"),
        Some(false) => f.push("BitLocker (sin protección)"),
        None => {}
    }
    if f.is_empty() { "Ninguno".into() } else { f.join(", ") }
}

fn item_row(disk: &Disk, di: usize, it: &Item, id: i32, pending: bool) -> Row {
    let dash = || SharedString::from("-");
    let unalloc = it.kind == Kind::Unallocated;
    Row {
        id,
        header: false,
        title: it.title().into(),
        fs: if unalloc { dash() } else { it.fs.clone().into() },
        total: fmt_bytes(it.size).into(),
        used: it.used().map_or_else(dash, |u| fmt_bytes(u).into()),
        free: it.free.map_or_else(dash, |f| fmt_bytes(f).into()),
        kind: kind_text(it).into(),
        status: status_text(it).into(),
        weight: (it.size as f64 / disk.size.max(1) as f64) as f32,
        used_frac: match (it.kind, it.used(), it.size) {
            (Kind::Msr, _, _) => 1.0, // the reserved partition counts as full by definition
            (_, Some(u), s) if s > 0 => (u as f64 / s as f64).clamp(0.0, 1.0) as f32,
            _ => 0.0,
        },
        tone: tone(it.kind),
        disk: di as i32,
        locked: false,
        pending,
        bitlocker: match it.bitlocker {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
    }
}

type Models = (Vec<Row>, Vec<DiskItem>, Vec<Option<(usize, usize)>>);

/// The rows of the list and the cards of the map, drawn from the preview.
fn build_models(view: &Preview) -> Models {
    let (mut rows, mut maps, mut index) = (Vec::new(), Vec::new(), Vec::new());
    for (di, d) in view.scan.disks.iter().enumerate() {
        let subtitle = format!("(Básico, {} {}/{})", d.style, fmt_bytes(d.size), d.name);
        rows.push(Row {
            id: -2,
            header: true,
            title: format!("Disco {} {}", d.number, subtitle).into(),
            disk: di as i32,
            ..Default::default()
        });
        index.push(None);
        let mut parts = Vec::new();
        for (ii, it) in d.items.iter().enumerate() {
            let row = item_row(d, di, it, rows.len() as i32, view.is_pending(d, it));
            parts.push(row.clone());
            rows.push(row);
            index.push(Some((di, ii)));
        }
        maps.push(DiskItem {
            title: format!("Disco {}", d.number).into(),
            subtitle: subtitle.into(),
            parts: ModelRc::new(VecModel::from(parts)),
        });
    }
    (rows, maps, index)
}

/// Pushes the whole state to the window.
fn sync(ui: &MainWindow, st: &mut State) {
    let (notice, (rows, maps, _)) = st.recompute();
    // The colour legend lists only what the map is showing right now.
    let shown = |keep: &dyn Fn(&Row) -> bool| rows.iter().any(|r| !r.header && keep(r));
    ui.set_legend_primary(shown(&|r| r.tone == 0));
    ui.set_legend_logical(shown(&|r| r.tone == 1));
    ui.set_legend_free(shown(&|r| r.tone == 2));
    ui.set_legend_pending(shown(&|r| r.pending));
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_disks(ModelRc::new(VecModel::from(maps)));
    ui.set_selected(st.selected.and_then(|k| st.row_of(k)).unwrap_or(-1));
    let disk_row = st.selected_disk.and_then(|n| st.view.scan.disks.iter().position(|d| d.number == n));
    ui.set_selected_disk(disk_row.map_or(-1, |p| p as i32));
    sync_selection(ui, st);
    ui.set_pending(strings(st.pending.iter().map(|op| op.describe())));
    ui.set_can_undo(!st.pending.is_empty());
    ui.set_can_redo(!st.undone.is_empty());
    ui.set_elevated(st.dry_run || st.scan.as_ref().is_some_and(|s| s.elevated));
    sync_pages(ui, st.scan.as_ref());
    if let Some(why) = notice {
        ui.set_dlg_title("".into());
        ui.set_dlg_message(why.into());
        ui.set_dialog("message".into());
    }
}

/// Data for the welcome, clone and clean-up screens (all of it comes from the latest scan).
fn sync_pages(ui: &MainWindow, scan: Option<&Scan>) {
    let Some(scan) = scan else { return };
    let list = diag::checks(scan);
    ui.set_diag_alerts(i32::try_from(diag::alerts(&list)).unwrap_or(i32::MAX));
    ui.set_diag(ModelRc::new(VecModel::from(
        list.into_iter()
            .map(|c| DiagItem { ok: c.ok, title: c.title.into(), detail: c.detail.into() })
            .collect::<Vec<_>>(),
    )));
    ui.set_os_name(scan.os_name.clone().into());
    match diag::sys_drive(scan) {
        Some(s) => {
            ui.set_sys_known(true);
            ui.set_sys_name(format!("{}:", s.letter).into());
            ui.set_sys_total(fmt_bytes(s.total).into());
            ui.set_sys_free(fmt_bytes(s.free).into());
            ui.set_sys_used(fmt_bytes(s.used()).into());
            ui.set_sys_free_frac(s.free_frac() as f32);
        }
        None => ui.set_sys_known(false),
    }
}

/// Data for the panel of a disk chosen by its header.
fn disk_lines(disk: &Disk) -> Vec<String> {
    let free: u64 = disk.items.iter().filter(|i| i.kind == Kind::Unallocated).map(|i| i.size).sum();
    let state = if disk.offline {
        "Sin conexión"
    } else if disk.read_only {
        "Solo lectura"
    } else {
        "En línea"
    };
    let mut lines = vec![
        format!("Modelo: {}", disk.name),
        format!("Capacidad: {}", fmt_bytes(disk.size)),
        format!("Interfaz: {}  ·  Tabla: {}", disk.bus, disk.style),
        format!("Estado: {state}"),
        format!("Espacio sin asignar: {}", fmt_bytes(free)),
    ];
    match disk.health.as_str() {
        "" => {}
        "Healthy" => lines.push("Salud: correcta".into()),
        "Warning" => lines.push("Salud: advertencia".into()),
        "Unhealthy" => lines.push("Salud: con errores".into()),
        other => lines.push(format!("Salud: {other}")),
    }
    lines
}

/// Updates the operations panel according to the selected disk or partition, as the preview shows them.
fn sync_selection(ui: &MainWindow, st: &State) {
    ui.set_has_disk_selection(false);
    if st.scan.is_none() {
        ui.set_has_selection(false);
        return;
    }
    let scan = &st.view.scan;
    if let Some(disk) = st.selected_disk.and_then(|n| scan.disks.iter().find(|d| d.number == n)) {
        ui.set_has_selection(false);
        ui.set_has_disk_selection(true);
        ui.set_dsel_title(format!("Disco {}", disk.number).into());
        ui.set_dsel_lines(strings(disk_lines(disk)));
        ui.set_reason_split(plan_blocker(scan, disk, None).unwrap_or_default().into());
        ui.set_reason_delete_all(ops::check_delete_all(scan, disk).err().unwrap_or_default().into());
        ui.set_reason_init(ops::check_set_style(scan, disk).err().unwrap_or_default().into());
        ui.set_init_text(ops::set_style_text(disk).into());
        return;
    }
    let Some((disk, it)) = st.item(ui.get_selected()) else {
        ui.set_has_selection(false);
        return;
    };
    let pending = st.view.is_pending(disk, it);
    let reason = |r: Result<(), String>| -> SharedString { r.err().unwrap_or_default().into() };
    ui.set_reason_format(reason(ops::check_format(scan, disk, it)));
    ui.set_reason_label(reason(ops::check_label(scan, disk, it)));
    ui.set_reason_letter(reason(ops::check_letter(scan, disk, it)));
    ui.set_reason_delete(reason(ops::check_delete(scan, disk, it)));
    let split_reason = if it.kind == Kind::Unallocated { plan_blocker(scan, disk, Some(it.offset)) } else { None };
    ui.set_reason_split(split_reason.unwrap_or_default().into());
    ui.set_free_space(it.kind == Kind::Unallocated);
    ui.set_sel_title(sel_title(disk, it, pending).into());
    let mut lines = vec![format!("Capacidad: {}", fmt_bytes(it.size))];
    if let (Some(u), Some(f)) = (it.used(), it.free) {
        lines.push(format!("Usado: {}  ·  Libre: {}", fmt_bytes(u), fmt_bytes(f)));
    }
    if it.kind != Kind::Unallocated {
        lines.push(format!("Sistema de archivos: {}", if it.fs.is_empty() { "-" } else { &it.fs }));
    }
    lines.push(format!("Tipo: {}", kind_text(it)));
    match it.bitlocker {
        Some(true) => lines.push("Cifrado con BitLocker".into()),
        Some(false) => lines.push("Cifrado con BitLocker, protección desactivada".into()),
        None => {}
    }
    if let Some(n) = it.number {
        let sys = if disk.is_system { ", disco del sistema" } else { "" };
        if pending {
            lines.push(format!("Disco {} ({}), partición nueva{sys}", disk.number, disk.bus));
        } else {
            lines.push(format!("Disco {} ({}), partición {n}{sys}", disk.number, disk.bus));
        }
    }
    if pending {
        lines.push("Cambio pendiente: aún no se ha escrito en el disco.".into());
    }
    ui.set_sel_lines(strings(lines));
    ui.set_has_selection(true);
}

// ---------------------------------------------------------------- new partitions

/// Why partitions cannot be created right now on this disk (or in the `prefer` gap).
/// `None` if they can.
fn plan_blocker(scan: &Scan, disk: &Disk, prefer: Option<u64>) -> Option<String> {
    ops::check_create_disk(scan, disk).err().or_else(|| plan::find_area(disk, prefer).err())
}

/// The "Particionar disco" dialog, which "Crear partición" opens too: the same window, only it starts with one
/// partition instead of two.
/// Holds the chosen free area, the plan and the partition being edited.
struct PlanSession {
    area: plan::Area,
    /// The disk the area comes from, to work the area out again when the table style changes.
    disk: Disk,
    plan: plan::Plan,
    sel: usize,
    /// Reason the last "Aceptar" (OK) failed; cleared when any field is edited.
    error: String,
}

impl PlanSession {
    /// `scan` is the preview of the queue: the free space it offers, and the letters, are what is left once the
    /// operations already queued have run.
    fn new(scan: &Scan, disk: &Disk, prefer: Option<u64>, parts: usize) -> Result<Self, String> {
        if let Some(reason) = plan_blocker(scan, disk, prefer) {
            return Err(reason);
        }
        let area = plan::find_area(disk, prefer)?;
        let letters = ops::free_letters(scan);
        let plan = plan::Plan::new(area.size, area.style, parts, letters, area.existing_primaries);
        Ok(PlanSession { disk: disk.clone(), area, plan, sel: 0, error: String::new() })
    }

    /// The operation that will be put in the queue on accepting. Fails if the plan is not valid or if
    /// it does not fit the preview of the queue (the state it will run on).
    fn to_op(&self, scan: &Scan) -> Result<QueuedOp, String> {
        let disk = scan.disks.iter().find(|d| d.number == self.area.disk).ok_or("El disco ya no existe.")?;
        let op = QueuedOp::create(disk, self.plan.to_spec(&self.area, disk)?);
        ops::verify(scan, &op)?;
        Ok(op)
    }

    /// The partition being edited (there is always at least one).
    fn selected(&self) -> usize {
        self.sel.min(self.plan.count() - 1)
    }

    /// Applies what the user typed or chose in a field.
    fn set_field(&mut self, field: &str, value: &str) {
        let i = self.selected();
        let v = value.trim();
        match field {
            "count" => {
                if let Ok(n) = v.parse::<usize>() {
                    self.plan.set_count(n);
                }
            }
            "style" if self.area.empty_disk => {
                if let Some(style) = Style::parse(v) {
                    // The free space at the start depends on the style (GPT leaves 16 MiB for the reserved
                    // partition Windows adds when it converts the disk): the area is worked out again for it.
                    match plan::find_area_for(&self.disk, Some(self.area.raw_offset), style) {
                        Ok(area) => {
                            if (area.offset, area.size) != (self.area.offset, self.area.size) {
                                self.plan.set_total(area.size);
                            }
                            self.area = area;
                            self.plan.set_style(style);
                        }
                        Err(_) => {} // there would be no room with that style: the choice stays as it was
                    }
                }
            }
            "size" => {
                if let Some(b) = plan::parse_size(v) {
                    self.plan.set_size(i, b);
                }
            }
            "before" => {
                if let Some(b) = plan::parse_size(v) {
                    self.plan.set_before(i, b);
                }
            }
            "after" => {
                if let Some(b) = plan::parse_size(v) {
                    self.plan.set_after(i, b);
                }
            }
            "letter" => {
                // A single letter with an optional ":" ("H", "h:") or "Ninguna" (none); anything else is ignored.
                // (Looking only at the first character mistook "Ninguna" for the letter N.)
                let mut chars = v.trim_end_matches(':').chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_alphabetic() => self.plan.set_letter(i, Some(c.to_ascii_uppercase())),
                    _ if v == "Ninguna" => self.plan.set_letter(i, None),
                    _ => {}
                }
            }
            "label" => self.plan.set_label(i, value),
            "fs" => self.plan.set_fs(i, v),
            "kind" => {
                if let Some(k) = PartType::parse(v) {
                    self.plan.set_kind(i, k);
                }
            }
            "cluster" => {
                if let Some((_, bytes)) = plan::CLUSTERS.iter().find(|(text, _)| *text == v) {
                    self.plan.set_cluster(i, *bytes);
                }
            }
            _ => {}
        }
        self.sel = self.selected();
    }

    /// Arrows of the numeric fields: a positive `dir` adds, a negative one subtracts.
    fn step(&mut self, field: &str, dir: i32) {
        let i = self.selected();
        let by = plan::step_for(self.plan.total);
        let nudge = |v: u64| if dir >= 0 { v.saturating_add(by) } else { v.saturating_sub(by) };
        match field {
            "count" => {
                let n = self.plan.count();
                self.plan.set_count(if dir >= 0 { n + 1 } else { n.saturating_sub(1) });
            }
            "size" => self.plan.set_size(i, nudge(self.plan.parts[i].size)),
            "before" => self.plan.set_before(i, nudge(self.plan.before(i))),
            "after" => self.plan.set_after(i, nudge(self.plan.after(i))),
            _ => {}
        }
        self.sel = self.selected();
    }

    /// Drag over the bar: `frac` is the pointer position within the editable span (0 to 1).
    fn drag(&mut self, mode: &str, frac: f32) {
        let i = self.selected();
        let (lo, hi) = (self.plan.lo(i), self.plan.hi(i));
        let pos = lo + ((hi - lo) as f64 * f64::from(frac.clamp(0.0, 1.0))) as u64;
        match mode {
            "left" => self.plan.set_left(i, pos),
            "right" => self.plan.set_right(i, pos),
            "body" => self.plan.move_to(i, pos),
            _ => {}
        }
    }
}

/// Which disk and which gap get divided: the chosen disk (its largest gap) or the selected gap, as the
/// preview of the queue shows them.
fn start_plan(st: &State, row: i32, parts: usize) -> Result<PlanSession, String> {
    if st.scan.is_none() {
        return Err("Aún no se han leído los discos.".into());
    }
    let scan = &st.view.scan;
    let (disk, prefer) = match (st.selected_disk, st.item(row)) {
        (Some(n), _) => (scan.disks.iter().find(|d| d.number == n), None),
        (None, Some((d, it))) => (Some(d), (it.kind == Kind::Unallocated).then_some(it.offset)),
        (None, None) => (None, None),
    };
    let disk = disk.ok_or("Elige primero un disco o un espacio sin asignar.")?;
    PlanSession::new(scan, disk, prefer, parts)
}

/// Everything the dialog draws, computed from the session.
fn plan_state(scan: &Scan, s: &PlanSession) -> PlanState {
    let Some(disk) = scan.disks.iter().find(|d| d.number == s.area.disk) else {
        return PlanState::default();
    };
    let plan = &s.plan;
    let i = s.selected();
    let p = &plan.parts[i];
    let weight = |bytes: u64| (bytes as f64 / disk.size.max(1) as f64) as f32;

    // Disk strip: what already exists before the area, the plan, and what comes after.
    let existing = |it: &Item| {
        let mut row = item_row(disk, 0, it, -1, false);
        row.locked = it.kind != Kind::Unallocated;
        row
    };
    let area_end = s.area.raw_offset + s.area.raw_size;
    let mut cells: Vec<Row> = disk.items.iter().filter(|it| it.offset < s.area.raw_offset).map(&existing).collect();
    for seg in plan.segments() {
        cells.push(match seg {
            Seg::Gap(bytes) => Row {
                id: -1,
                title: "(Sin asignar)".into(),
                total: fmt_bytes(bytes).into(),
                weight: weight(bytes),
                tone: 2,
                ..Default::default()
            },
            Seg::Part(n) => {
                let q = &plan.parts[n];
                Row {
                    id: n as i32,
                    title: q.title().into(),
                    fs: q.fs.clone().into(),
                    total: fmt_bytes(q.size).into(),
                    weight: weight(q.size),
                    tone: i32::from(q.kind == PartType::Logical),
                    ..Default::default()
                }
            }
        });
    }
    cells.extend(disk.items.iter().filter(|it| it.offset >= area_end).map(&existing));

    // Span in which the chosen partition can move.
    let range = (plan.hi(i) - plan.lo(i)).max(1) as f64;
    // What prevents accepting: the plan (sizes, formats...) or something that cannot really be applied yet.
    let spec = plan.to_spec(&s.area, disk);
    let issue = if s.error.is_empty() { spec.as_ref().err().cloned().unwrap_or_default() } else { s.error.clone() };
    let disk_style = Style::of_disk(&disk.style);
    let style_note = if disk.style.eq_ignore_ascii_case("RAW") {
        "El disco no está inicializado: se inicializará con este estilo."
    } else if !s.area.empty_disk {
        "El disco ya tiene particiones: no se puede cambiar el estilo."
    } else if plan.style != disk_style {
        "El disco vacío se reinicializará con este estilo."
    } else {
        ""
    };
    let mut letters: Vec<String> = plan.letters_for(i).iter().map(|c| format!("{c}:")).collect();
    letters.push("Ninguna".into());
    let kinds: Vec<String> = if plan.style == Style::Mbr {
        vec![PartType::Primary.name().into(), PartType::Logical.name().into()]
    } else {
        vec![PartType::Primary.name().into()]
    };

    PlanState {
        count: plan.count().to_string().into(),
        style: plan.style.name().into(),
        style_locked: !s.area.empty_disk,
        style_note: style_note.into(),
        disk_title: format!("Disco {}", disk.number).into(),
        disk_size: fmt_bytes(disk.size).into(),
        disk_kind: format!("Básico, {}", plan.style.name()).into(),
        cells: ModelRc::new(VecModel::from(cells)),
        sel: i as i32,
        has_sel: true,
        sel_title: p.title().into(),
        sel_size: fmt_bytes(p.size).into(),
        before_frac: (plan.before(i) as f64 / range) as f32,
        size_frac: (p.size as f64 / range) as f32,
        f_size: plan::field_size(p.size).into(),
        f_before: plan::field_size(plan.before(i)).into(),
        f_after: plan::field_size(plan.after(i)).into(),
        f_letter: p.letter.map_or_else(|| "Ninguna".to_string(), |l| format!("{l}:")).into(),
        letters: strings(letters),
        f_label: p.label.clone().into(),
        f_fs: p.fs.clone().into(),
        fs_list: strings(ops::FS_LIST.iter().map(|f| f.to_string())),
        f_kind: p.kind.name().into(),
        kinds: strings(kinds),
        f_cluster: plan::CLUSTERS.iter().find(|(_, b)| *b == p.cluster).map_or("Automático", |(t, _)| *t).into(),
        clusters: strings(plan::CLUSTERS.iter().map(|(t, _)| t.to_string())),
        issue: issue.into(),
        can_accept: spec.is_ok(),
    }
}

fn push_plan(ui: &MainWindow, st: &State) {
    if let Some(s) = st.plan.as_ref() {
        ui.set_plan(plan_state(&st.view.scan, s));
    }
}

/// Applies a change to the partitions dialog and redraws it.
fn edit_plan(ui: &MainWindow, shared: &Shared, change: impl FnOnce(&mut PlanSession)) {
    let mut st = lock(shared);
    if let Some(s) = st.plan.as_mut() {
        s.error.clear();
        change(s);
    }
    push_plan(ui, &st);
}

// ---------------------------------------------------------------- actions

fn start_refresh(ui: &MainWindow, shared: &Shared) {
    ui.set_disks_changed(false);
    ui.set_busy(true);
    ui.set_busy_text("Leyendo discos…".into());
    let weak = ui.as_weak();
    let shared = shared.clone();
    std::thread::spawn(move || {
        let scan = disks::scan();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let mut st = lock(&shared);
            match scan {
                Ok(s) => {
                    st.set_scan(s);
                    ui.set_status("".into());
                }
                Err(e) => ui.set_status(format!("Error al leer los discos: {e}").into()),
            }
            sync(&ui, &mut st);
            if let Some(handed) = st.handed_over.take().filter(|_| st.scan.is_some()) {
                ui.set_status(handed_over_note(handed, st.pending.len()).into());
            }
            ui.set_busy(false);
        });
    });
}

/// The status line after the first read of the disks in a window that was handed a queue: how many of the
/// `handed` operations survived the check. When none did, the notice that explains why is already on screen.
fn handed_over_note(handed: usize, kept: usize) -> String {
    match (handed, kept) {
        (_, 0) => String::new(),
        (h, k) if h == k => format!("Se recuperaron {k} operación(es) pendiente(s) de la ventana anterior: revisa la lista y pulsa Aplicar."),
        (h, k) => format!("Se recuperaron {k} de {h} operación(es) pendiente(s) de la ventana anterior: revisa la lista y pulsa Aplicar."),
    }
}

/// The free letter that a typed key stands for (any case), if it is on offer.
fn letter_for_key(free: &[String], typed: &str) -> Option<String> {
    let mut chars = typed.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return None };
    free.iter().find(|l| l.chars().next().is_some_and(|f| f.eq_ignore_ascii_case(&c))).cloned()
}

/// The command line the elevated copy is started with, as a PowerShell expression. The path goes between quotes
/// because the temp folder can have spaces in it, and travels in `PM_QUEUE`, never inside the script text.
const HANDOFF_ARGUMENTS: &str = "('--cola \"' + $env:PM_QUEUE + '\"')";

/// Starts the program again as administrator, taking the queue along if there is one. Returns the error to show;
/// on success the caller closes this window.
fn relaunch_elevated(exe: &std::path::Path, queue: &[QueuedOp]) -> Result<(), String> {
    let file = if queue.is_empty() { None } else { Some(handoff::save(queue)?) };
    let mut env = vec![("PM_EXE", exe.to_string_lossy().into_owned())];
    let script = match &file {
        Some(path) => {
            env.push(("PM_QUEUE", path.to_string_lossy().into_owned()));
            format!("Start-Process -FilePath $env:PM_EXE -ArgumentList {HANDOFF_ARGUMENTS} -Verb RunAs")
        }
        None => "Start-Process -FilePath $env:PM_EXE -Verb RunAs".to_string(),
    };
    let res = disks::run_powershell(&script, &env);
    if let (Err(_), Some(path)) = (&res, &file) {
        // The prompt was refused or the program did not start: this window stays, and keeps its queue.
        handoff::discard(path);
    }
    res.map(|_| ()).map_err(|e| format!("No se pudo reiniciar como administrador: {e}"))
}

/// What a double click on a partition opens: the root of its drive, as the disk really is. Only a partition that
/// exists on the disk (same start and size) and has a letter qualifies: one the queue is going to create is not
/// there yet, and one whose letter the queue changes still answers to the letter it has now.
fn folder_to_open(st: &State, id: i32) -> Option<String> {
    let (disk, it) = st.item(id)?;
    let real = st.scan.as_ref()?.disks.iter().find(|d| d.number == disk.number)?;
    let real = real.items.iter().find(|i| i.number.is_some() && i.offset == it.offset && i.size == it.size)?;
    real.letter.map(|l| format!("{l}:\\"))
}

/// "Borrar todo" on the chosen disk: one delete per partition, each checked the same way as a single delete.
fn build_delete_all(st: &State) -> Result<Vec<QueuedOp>, String> {
    if st.scan.is_none() {
        return Err("Aún no se han leído los discos.".into());
    }
    let scan = &st.view.scan;
    let disk = st
        .selected_disk
        .and_then(|n| scan.disks.iter().find(|d| d.number == n))
        .ok_or("No hay ningún disco seleccionado.")?;
    let mut list = Vec::new();
    for it in ops::check_delete_all(scan, disk)? {
        let op = QueuedOp::on_partition(disk, it, OpKind::Delete);
        ops::verify(scan, &op)?;
        list.push(op);
    }
    Ok(list)
}

/// "Inicializar a GPT / MBR" on the chosen disk.
fn build_set_style(st: &State) -> Result<QueuedOp, String> {
    if st.scan.is_none() {
        return Err("Aún no se han leído los discos.".into());
    }
    let scan = &st.view.scan;
    let disk = st
        .selected_disk
        .and_then(|n| scan.disks.iter().find(|d| d.number == n))
        .ok_or("No hay ningún disco seleccionado.")?;
    let (from, to) = ops::check_set_style(scan, disk)?;
    let op = QueuedOp::set_style(disk, from, to);
    ops::verify(scan, &op)?;
    Ok(op)
}

/// What the "initialize" dialog tells about the style the disk is going to get.
fn set_style_note(to: plan::Style) -> &'static str {
    match to {
        plan::Style::Gpt => {
            "El disco tendrá una tabla GPT: admite más de 2 TB y más de 4 particiones, y la usan los equipos con \
             UEFI. Windows añade una partición reservada de 16 MB al principio. Una BIOS clásica no arranca \
             desde GPT. Se escribe al pulsar Aplicar."
        }
        plan::Style::Mbr => {
            "El disco tendrá una tabla MBR: la leen todos los sistemas, pero admite como máximo 2 TB y 4 \
             particiones primarias (o 3 y una extendida). Se escribe al pulsar Aplicar."
        }
    }
}

/// Builds the operation the dialog asked for on the selected partition. It is planned on the preview of
/// the queue, so it can also be about a partition that an operation already queued is going to create.
fn build_op(st: &State, id: i32, kind: &str, a: &str, b: &str) -> Result<QueuedOp, String> {
    if st.scan.is_none() {
        return Err("Aún no se han leído los discos.".into());
    }
    let scan = &st.view.scan;
    let (disk, it) = st.item(id).ok_or("No hay ninguna partición seleccionada.")?;
    if it.number.is_none() {
        return Err("El espacio no asignado no admite esta operación.".into());
    }
    let kind = match kind {
        "format" => {
            ops::check_format(scan, disk, it)?;
            if !ops::FS_LIST.contains(&b) {
                return Err("Sistema de archivos no válido.".into());
            }
            ops::validate_label(b, a)?;
            OpKind::Format { fs: b.to_string(), label: a.trim().to_string() }
        }
        "label" => {
            ops::check_label(scan, disk, it)?;
            ops::validate_label(&it.fs, a)?;
            OpKind::Label { label: a.trim().to_string() }
        }
        "letter" => {
            ops::check_letter(scan, disk, it)?;
            let new = a.chars().next().map(|c| c.to_ascii_uppercase()).ok_or("Elige una letra.")?;
            if !ops::free_letters(scan).contains(&new) {
                return Err(format!("La letra {new}: no está disponible."));
            }
            OpKind::Letter { new }
        }
        "delete" => {
            ops::check_delete(scan, disk, it)?;
            OpKind::Delete
        }
        _ => return Err("Operación desconocida.".into()),
    };
    let op = QueuedOp::on_partition(disk, it, kind);
    ops::verify(scan, &op)?; // the same check that runs again, on the real disks, before it is executed
    Ok(op)
}

/// Applies the queue: it is checked as a whole first and then run one operation at a time (`apply`).
fn run_batch(list: &[QueuedOp], weak: &slint::Weak<MainWindow>, dry_run: bool) -> Result<usize, String> {
    apply::run_queue(list, dry_run, &mut |i, op| {
        let text = format!("Aplicando {}/{}: {}", i + 1, list.len(), op.describe());
        let _ = weak.upgrade_in_event_loop(move |ui| ui.set_busy_text(text.into()));
    })
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    let args: Vec<String> = std::env::args().collect();
    let dry_run = args.iter().any(|a| a == "--simulate");
    let mut state = State { dry_run, ..State::default() };
    // Started by the previous window with its queue: take the operations over (they are checked, not applied).
    let mut handoff_error = None;
    if let Some(path) = handoff::path_from_args(&args) {
        match handoff::load(&path) {
            Ok(ops) => {
                state.handed_over = Some(ops.len()).filter(|n| *n > 0);
                state.pending = ops;
            }
            Err(e) => handoff_error = Some(e),
        }
    }
    let shared: Shared = Arc::new(Mutex::new(state));
    ui.set_simulate(dry_run);
    if let Some(e) = handoff_error {
        ui.set_dlg_title("".into());
        ui.set_dlg_message(e.into());
        ui.set_dialog("message".into());
    }

    ui.on_refresh({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let ui = weak.unwrap();
            if !ui.get_busy() {
                start_refresh(&ui, &shared);
            }
        }
    });

    ui.on_select({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |id| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            let key = st.item(id).map(|(d, i)| (d.number, i.offset));
            st.selected = key;
            st.selected_disk = None;
            ui.set_selected(id);
            ui.set_selected_disk(-1);
            sync_selection(&ui, &st);
        }
    });

    ui.on_undo({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            if let Some(op) = st.pending.pop() {
                st.undone.push(op);
            }
            sync(&ui, &mut st);
        }
    });

    // The "x" of the task list: drops every queued change (they can still be brought back with redo, in order).
    ui.on_clear_queue({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            while let Some(op) = st.pending.pop() {
                st.undone.push(op);
            }
            sync(&ui, &mut st);
            ui.set_status("Se descartaron las tareas de la lista".into());
        }
    });

    ui.on_redo({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            if let Some(op) = st.undone.pop() {
                st.pending.push(op);
            }
            sync(&ui, &mut st);
        }
    });

    ui.on_open_op({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |kind| {
            let ui = weak.unwrap();
            let st = lock(&shared);
            ui.set_dlg_error("".into());
            if kind == "apply" {
                if st.pending.is_empty() {
                    return;
                }
                let word = ops::confirm_word(&st.pending);
                ui.set_apply_needs_word(!word.is_empty());
                ui.set_apply_word(word.into());
                ui.set_apply_warning(ops::apply_warning(&st.pending).into());
                ui.set_confirm_text("".into());
                ui.set_dialog("apply".into());
                return;
            }
            if kind == "delete-all" {
                let scan = &st.view.scan;
                let Some(disk) = st.selected_disk.and_then(|n| scan.disks.iter().find(|d| d.number == n)) else { return };
                match ops::check_delete_all(scan, disk) {
                    Ok(parts) => {
                        ui.set_dlg_lines(strings(parts.iter().map(|p| format!("{} · {}", p.title(), fmt_bytes(p.size)))));
                        ui.set_dlg_heading(format!("Disco {}", disk.number).into());
                        ui.set_dialog("delete-all".into());
                    }
                    Err(e) => {
                        ui.set_dlg_message(e.into());
                        ui.set_dialog("message".into());
                    }
                }
                return;
            }
            if kind == "set-style" {
                let scan = &st.view.scan;
                let Some(disk) = st.selected_disk.and_then(|n| scan.disks.iter().find(|d| d.number == n)) else { return };
                match ops::check_set_style(scan, disk) {
                    Ok((from, to)) => {
                        ui.set_dlg_lines(strings([
                            format!("Disco {}: {}", disk.number, disk.name),
                            format!("Capacidad: {}", fmt_bytes(disk.size)),
                            format!("Tabla: {} → {}", from.name(), to.name()),
                        ]));
                        ui.set_dlg_note(set_style_note(to).into());
                        ui.set_dialog("set-style".into());
                    }
                    Err(e) => {
                        ui.set_dlg_message(e.into());
                        ui.set_dialog("message".into());
                    }
                }
                return;
            }
            let scan = &st.view.scan;
            let Some((disk, it)) = st.item(ui.get_selected()) else {
                return;
            };
            let blocked = |r: Result<(), String>| -> bool {
                if let Err(e) = r {
                    ui.set_dlg_message(e.into());
                    ui.set_dialog("message".into());
                    true
                } else {
                    false
                }
            };
            match kind.as_str() {
                "format" => {
                    if !blocked(ops::check_format(scan, disk, it)) {
                        ui.set_dlg_label(it.label.clone().into());
                        ui.set_dlg_fs("NTFS".into());
                        ui.set_dialog("format".into());
                    }
                }
                "label" => {
                    if !blocked(ops::check_label(scan, disk, it)) {
                        ui.set_dlg_label(it.label.clone().into());
                        ui.set_dialog("label".into());
                    }
                }
                "letter" => {
                    if !blocked(ops::check_letter(scan, disk, it)) {
                        let free = ops::free_letters(scan);
                        if free.is_empty() {
                            blocked(Err("No quedan letras de unidad libres.".into()));
                        } else {
                            ui.set_dlg_letter(free[0].to_string().into());
                            ui.set_free_letters(strings(free.iter().map(char::to_string)));
                            ui.set_dialog("letter".into());
                        }
                    }
                }
                "delete" => {
                    let refused = blocked(ops::check_delete(scan, disk, it));
                    if !refused {
                        ui.set_dialog("delete".into());
                    }
                }
                _ => {}
            }
        }
    });

    ui.on_queue_op({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |kind, a, b| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            if kind == "delete-all" {
                match build_delete_all(&st) {
                    Ok(list) => {
                        ui.set_status(format!("En cola: eliminar {} partición(es)", list.len()).into());
                        st.undone.clear();
                        st.pending.extend(list);
                        ui.set_dialog("".into());
                        sync(&ui, &mut st);
                    }
                    Err(e) => ui.set_dlg_error(e.into()),
                }
                return;
            }
            let built = if kind == "set-style" { build_set_style(&st) } else { build_op(&st, ui.get_selected(), &kind, &a, &b) };
            match built {
                Ok(op) => {
                    ui.set_status(format!("En cola: {}", op.describe()).into());
                    st.undone.clear();
                    st.pending.push(op);
                    ui.set_dialog("".into());
                    sync(&ui, &mut st);
                }
                Err(e) => ui.set_dlg_error(e.into()),
            }
        }
    });

    ui.on_apply({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |word| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            if st.pending.is_empty() {
                ui.set_dialog("".into());
                return;
            }
            let dry_run = st.dry_run;
            if !dry_run && !st.scan.as_ref().is_some_and(|s| s.elevated) {
                ui.set_dlg_error("Se necesitan permisos de administrador.".into());
                return;
            }
            let needed = ops::confirm_word(&st.pending);
            if !needed.is_empty() && word.trim() != needed {
                ui.set_dlg_error(format!("Escribe {needed} para confirmar.").into());
                return;
            }
            // The queue is emptied right here, so an operation can never run twice.
            let list = std::mem::take(&mut st.pending);
            st.undone.clear();
            sync(&ui, &mut st);
            drop(st);

            ui.set_dialog("".into());
            ui.set_busy(true);
            ui.set_busy_text("Comprobando las operaciones…".into());
            let (weak, shared) = (ui.as_weak(), shared.clone());
            std::thread::spawn(move || {
                let outcome = run_batch(&list, &weak, dry_run);
                let scan = disks::scan();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    let mut st = lock(&shared);
                    if let Ok(s) = scan {
                        st.set_scan(s);
                    }
                    sync(&ui, &mut st);
                    ui.set_disks_changed(false);
                    ui.set_busy(false);
                    match outcome {
                        Ok(n) if dry_run => ui.set_status(format!("Simulación: {n} operación(es) comprobadas, no se escribió nada.").into()),
                        Ok(n) => ui.set_status(format!("{n} operación(es) aplicadas correctamente.").into()),
                        Err(e) => {
                            ui.set_status("La aplicación de cambios no se completó.".into());
                            ui.set_dlg_message(e.into());
                            ui.set_dialog("message".into());
                        }
                    }
                });
            });
        }
    });

    ui.on_relaunch_admin({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let Ok(exe) = std::env::current_exe() else { return };
            let queue = lock(&shared).pending.clone();
            let weak = weak.clone();
            std::thread::spawn(move || {
                let res = relaunch_elevated(&exe, &queue);
                let _ = weak.upgrade_in_event_loop(move |ui| match res {
                    Ok(()) => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => {
                        ui.set_dlg_title("".into());
                        ui.set_dlg_message(e.into());
                        ui.set_dialog("message".into());
                    }
                });
            });
        }
    });

    // A letter typed while the drive-letter dialog is open picks that letter, if it is free.
    ui.on_pick_letter({
        let weak = ui.as_weak();
        move |typed| {
            let ui = weak.unwrap();
            let free: Vec<String> = ui.get_free_letters().iter().map(|s| s.to_string()).collect();
            if let Some(letter) = letter_for_key(&free, &typed) {
                ui.set_dlg_letter(letter.into());
            }
        }
    });

    // Double click on a partition with a drive letter: its folder opens in the file explorer.
    ui.on_open_folder({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |id| {
            let ui = weak.unwrap();
            let st = lock(&shared);
            let Some(path) = folder_to_open(&st, id) else { return };
            if let Err(e) = std::process::Command::new("explorer.exe").arg(&path).spawn() {
                ui.set_status(format!("No se pudo abrir {path}: {e}").into());
            }
        }
    });

    ui.on_select_disk({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |row| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            let number = usize::try_from(row)
                .ok()
                .and_then(|i| st.view.scan.disks.get(i))
                .map(|d| d.number);
            let Some(number) = number else { return };
            st.selected = None;
            st.selected_disk = Some(number);
            ui.set_selected(-1);
            ui.set_selected_disk(row);
            sync_selection(&ui, &st);
        }
    });

    ui.on_plan_open({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |mode| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            match start_plan(&st, ui.get_selected(), if mode == "split" { 2 } else { 1 }) {
                Ok(session) => {
                    st.plan = Some(session);
                    push_plan(&ui, &st);
                    ui.set_dialog("plan".into());
                }
                Err(e) => {
                    ui.set_dlg_title("".into());
                    ui.set_dlg_message(e.into());
                    ui.set_dialog("message".into());
                }
            }
        }
    });

    ui.on_plan_select({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |i| {
            let i = usize::try_from(i).unwrap_or(0);
            edit_plan(&weak.unwrap(), &shared, |s| s.sel = i.min(s.plan.count() - 1));
        }
    });

    ui.on_plan_drag({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |mode, frac| edit_plan(&weak.unwrap(), &shared, |s| s.drag(&mode, frac))
    });

    ui.on_plan_field({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |field, value| edit_plan(&weak.unwrap(), &shared, |s| s.set_field(&field, &value))
    });

    ui.on_plan_step({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |field, dir| edit_plan(&weak.unwrap(), &shared, |s| s.step(&field, dir))
    });

    ui.on_plan_accept({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            let Some(s) = st.plan.as_ref() else { return };
            // Nothing is written here: the operation only enters the queue, and runs with "Aplicar" (Apply).
            match s.to_op(&st.view.scan) {
                Ok(op) => {
                    ui.set_status(format!("En cola: {}", op.describe()).into());
                    // The new partitions are on the map now: the first one is the one chosen.
                    if let OpKind::Create(spec) = &op.kind {
                        st.selected = spec.volumes.first().map(|v| (op.disk, v.offset));
                        st.selected_disk = None;
                    }
                    st.undone.clear();
                    st.pending.push(op);
                    st.plan = None;
                    ui.set_dialog("".into());
                    sync(&ui, &mut st);
                }
                Err(e) => {
                    if let Some(s) = st.plan.as_mut() {
                        s.error = e;
                    }
                    push_plan(&ui, &st);
                }
            }
        }
    });

    ui.on_plan_close({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move || {
            lock(&shared).plan = None;
            weak.unwrap().set_dialog("".into());
        }
    });

    // The window has no system title bar: its own buttons call these.
    ui.on_minimize({
        let weak = ui.as_weak();
        move || weak.unwrap().window().set_minimized(true)
    });
    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    // Alt+F4 and the taskbar's "Close window" must not interrupt operations that are writing to a disk.
    ui.window().on_close_requested({
        let weak = ui.as_weak();
        move || {
            if weak.upgrade().is_some_and(|ui| ui.get_busy()) {
                slint::CloseRequestResponse::KeepWindowShown
            } else {
                slint::CloseRequestResponse::HideWindow
            }
        }
    });

    start_refresh(&ui, &shared);
    watch_disks(ui.as_weak(), shared.clone());
    ui.run()
}

/// How often the disks are read again to find out whether something outside the app changed them.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// Reads the disks every `WATCH_EVERY` (read-only) and, when their layout differs from what the window is
/// showing, raises the "disks changed" notice. It never refreshes by itself: the user may be in the middle of
/// planning, and the refresh can drop queued tasks that no longer fit.
fn watch_disks(weak: slint::Weak<MainWindow>, shared: Shared) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(WATCH_EVERY);
            // Nothing to compare with yet, an operation running, or the notice already up: skip this round.
            let (tx, rx) = std::sync::mpsc::channel();
            let shared2 = shared.clone();
            let asked = weak.upgrade_in_event_loop(move |ui| {
                let gen_known = {
                    let st = lock(&shared2);
                    st.scan.as_ref().map(|s| (st.scan_gen, s.fingerprint()))
                };
                let skip = ui.get_busy() || ui.get_disks_changed();
                let _ = tx.send(if skip { None } else { gen_known });
            });
            if asked.is_err() {
                return; // the window is gone
            }
            let Ok(Some((generation, known))) = rx.recv() else { continue };
            let Ok(now) = disks::scan() else { continue };
            if now.fingerprint() == known {
                continue;
            }
            let shared = shared.clone();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if lock(&shared).scan_gen == generation && !ui.get_busy() {
                    ui.set_disks_changed(true);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use plan::{GIB, MIB};

    fn item(kind: Kind, offset: u64, size: u64) -> Item {
        Item {
            number: (kind != Kind::Unallocated).then_some(1),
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

    fn disk(items: Vec<Item>) -> Disk {
        Disk {
            number: 0,
            name: "Prueba".into(),
            size: 100 * GIB,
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

    fn empty_disk() -> Disk {
        disk(vec![item(Kind::Unallocated, MIB, 100 * GIB - MIB)])
    }

    fn scan(disks: Vec<Disk>) -> Scan {
        Scan { used_letters: vec!['C', 'D', 'F'], disks, ..Default::default() }
    }

    fn session(parts: usize) -> PlanSession {
        PlanSession::new(&scan(vec![]), &empty_disk(), None, parts).unwrap()
    }

    #[test]
    fn creating_and_splitting_are_the_same_dialog_with_a_different_starting_count() {
        let split = session(2);
        let mut create = session(1);
        assert_eq!((split.plan.count(), create.plan.count()), (2, 1));
        // The letters come from the system's free ones (C, D and F are taken).
        assert_eq!(split.plan.parts.iter().map(|p| p.letter).collect::<Vec<_>>(), [Some('E'), Some('G')]);
        // "Crear partición" has the whole dialog: it can change the number of partitions and the table style of an empty disk.
        create.set_field("count", "3");
        assert_eq!(create.plan.count(), 3);
        create.set_field("count", "1");
        create.set_field("style", "MBR");
        let state = plan_state(&scan(vec![empty_disk()]), &create);
        assert_eq!((state.style.as_str(), state.style_locked), ("MBR", false));
        assert_eq!(state.count.as_str(), "1");
    }

    #[test]
    fn typed_values_are_interpreted_and_bad_ones_ignored() {
        let mut s = session(2);
        s.set_field("count", "4");
        assert_eq!(s.plan.count(), 4);
        s.set_field("count", "abc");
        assert_eq!(s.plan.count(), 4);
        s.set_field("count", "99");
        assert_eq!(s.plan.count(), plan::MAX_PARTS);
        s.set_field("count", "1");
        s.set_field("size", "20");
        assert_eq!(s.plan.parts[0].size, 20 * GIB);
        s.set_field("size", "nada");
        assert_eq!(s.plan.parts[0].size, 20 * GIB);
        s.set_field("after", "5 GB");
        assert_eq!(s.plan.after(0), 5 * GIB);
        s.set_field("before", "1,5");
        assert_eq!(s.plan.before(0), GIB + GIB / 2);
    }

    #[test]
    fn letters_labels_formats_and_clusters() {
        let mut s = session(2);
        s.set_field("letter", "g:"); // already used by the second partition
        assert_eq!(s.plan.parts[0].letter, Some('E'));
        s.set_field("letter", "H:");
        assert_eq!(s.plan.parts[0].letter, Some('H'));
        s.set_field("letter", "Ninguna");
        assert_eq!(s.plan.parts[0].letter, None);
        s.set_field("letter", "Zeta"); // a word is not a letter
        s.set_field("letter", "9:");
        assert_eq!(s.plan.parts[0].letter, None);
        s.set_field("fs", "FAT32");
        assert_eq!(s.plan.parts[0].fs, "FAT32");
        s.set_field("fs", "ReFS");
        assert_eq!(s.plan.parts[0].fs, "FAT32");
        s.set_field("label", "Datos");
        assert_eq!(s.plan.parts[0].label, "Datos");
        s.set_field("cluster", "64 KB");
        assert_eq!(s.plan.parts[0].cluster, 65536);
        s.set_field("cluster", "3 KB");
        assert_eq!(s.plan.parts[0].cluster, 65536);
        // The chosen partition is always the one being edited.
        s.sel = 1;
        s.set_field("label", "Otra");
        assert_eq!((s.plan.parts[0].label.as_str(), s.plan.parts[1].label.as_str()), ("Datos", "Otra"));
    }

    #[test]
    fn table_style_changes_only_on_an_empty_disk_whichever_way_the_dialog_was_opened() {
        let mut s = session(2);
        s.set_field("style", "MBR");
        assert_eq!(s.plan.style, Style::Mbr);
        s.set_field("style", "otro");
        assert_eq!(s.plan.style, Style::Mbr);

        // "Crear partición" opens the same dialog, so it can change the table of an empty disk too.
        let mut create = session(1);
        create.set_field("style", "MBR");
        assert_eq!(create.plan.style, Style::Mbr);

        let used = disk(vec![
            item(Kind::Data, MIB, 10 * GIB),
            item(Kind::Unallocated, 10 * GIB + MIB, 90 * GIB - MIB),
        ]);
        let mut s = PlanSession::new(&scan(vec![]), &used, None, 2).unwrap();
        s.set_field("style", "MBR");
        assert_eq!(s.plan.style, Style::Gpt, "a disk with partitions does not change style");
    }

    #[test]
    fn changing_the_style_of_an_empty_mbr_disk_leaves_the_reserved_space_only_for_gpt() {
        let mut d = empty_disk();
        d.style = "MBR".into();
        let mut s = PlanSession::new(&scan(vec![]), &d, None, 2).unwrap();
        // It stays MBR by default: nothing is reserved, the area starts at 1 MiB.
        assert_eq!((s.area.offset, s.plan.style), (MIB, Style::Mbr));
        let whole = s.plan.total;
        s.set_field("label", "Datos");
        // Going to GPT reserves the first 16 MiB: the area starts later and is smaller by what is left out.
        s.set_field("style", "GPT");
        assert_eq!((s.area.offset, s.plan.style), (plan::GPT_RESERVED, Style::Gpt));
        assert_eq!(s.plan.total, whole - (plan::GPT_RESERVED - MIB));
        assert_eq!(s.plan.parts.iter().map(|p| p.size).sum::<u64>(), s.plan.total, "the partitions cover the new area");
        assert_eq!(s.plan.parts[0].label, "Datos", "what was typed is kept");
        let spec = s.plan.to_spec(&s.area, &d).unwrap();
        assert_eq!(spec.volumes[0].offset, plan::GPT_RESERVED);
        // And back to MBR: the whole area again.
        s.set_field("style", "MBR");
        assert_eq!((s.area.offset, s.plan.total), (MIB, whole));
        assert_eq!(s.plan.to_spec(&s.area, &d).unwrap().volumes[0].offset, MIB);
    }

    #[test]
    fn arrows_and_dragging_move_the_edges() {
        let mut s = session(2);
        s.step("count", 1);
        assert_eq!(s.plan.count(), 3);
        for _ in 0..5 {
            s.step("count", -1);
        }
        assert_eq!(s.plan.count(), 1, "never goes below one");
        let size = s.plan.parts[0].size;
        s.step("size", -1);
        assert_eq!(s.plan.parts[0].size, size - GIB);
        s.step("size", 1);
        assert_eq!(s.plan.parts[0].size, size);

        let total = s.plan.total;
        s.drag("right", 0.5);
        assert!(s.plan.end(0).abs_diff(total / 2) <= MIB);
        s.drag("left", 0.25);
        assert!(s.plan.parts[0].start.abs_diff(total / 4) <= MIB);
        let size = s.plan.parts[0].size;
        s.drag("body", 0.0);
        assert_eq!((s.plan.parts[0].start, s.plan.parts[0].size), (0, size));
        s.drag("body", 2.0); // out of range: stays at the edge
        assert_eq!(s.plan.end(0), total);
        s.drag("raro", 0.3);
        assert_eq!(s.plan.end(0), total);
    }

    #[test]
    fn selection_follows_the_partition_count() {
        let mut s = session(2);
        s.set_field("count", "3");
        s.sel = 2;
        s.set_field("count", "1");
        assert_eq!(s.sel, 0);
        s.sel = 9;
        assert_eq!(s.selected(), 0, "an out-of-range index breaks nothing");
    }

    #[test]
    fn accepting_builds_a_create_operation_with_absolute_positions() {
        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, 2).unwrap();
        s.set_field("label", "Datos");
        let op = s.to_op(&sc).unwrap();
        let OpKind::Create(spec) = &op.kind else { panic!("it had to be a creation") };
        assert_eq!(op.disk, 0);
        assert_eq!(op.target.kind, Kind::Unallocated, "it acts on a gap, not on a partition");
        assert!(op.is_destructive());
        assert_eq!(spec.volumes.len(), 2);
        // Absolute positions: the gap starts at 1 MiB and is divided entirely, one partition after another.
        assert_eq!(spec.volumes[0].offset, MIB);
        assert_eq!(spec.volumes[1].offset, spec.volumes[0].offset + spec.volumes[0].size);
        assert_eq!((spec.volumes[0].label.as_str(), spec.volumes[0].letter), ("Datos", Some('E')));
        assert_eq!((spec.gap_offset, op.id.serial.as_str()), (MIB, "SN-TEST"));
        assert!(op.describe().starts_with("Crear 2 particiones en el disco 0 (GPT): E: NTFS "), "{}", op.describe());
    }

    #[test]
    fn protected_disks_do_not_open_the_dialog() {
        let mut sys = empty_disk();
        sys.is_system = true;
        let sc = scan(vec![sys]);
        let err = PlanSession::new(&sc, &sc.disks[0], None, 2).err().unwrap();
        assert!(err.contains("Windows"), "{err}");
        let ok = scan(vec![empty_disk()]);
        assert!(plan_blocker(&ok, &ok.disks[0], None).is_none());
    }

    #[test]
    fn the_dialog_blocks_accept_for_what_cannot_be_applied_yet() {
        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, 2).unwrap();
        assert!(plan_state(&sc, &s).can_accept);
        // Logical on MBR: the layout is valid, but it cannot really be written yet.
        s.set_field("style", "MBR");
        s.set_field("kind", "Lógica");
        let state = plan_state(&sc, &s);
        assert!(!state.can_accept);
        assert!(state.issue.contains("lógicas"), "{}", state.issue);
        assert!(s.to_op(&sc).unwrap_err().contains("lógicas"));
        // An error on accepting is shown in the dialog until something is edited.
        s.set_field("kind", "Primaria");
        s.error = "El disco cambió.".into();
        assert_eq!(plan_state(&sc, &s).issue, "El disco cambió.");
    }

    #[test]
    fn style_note_explains_what_happens_to_an_empty_or_raw_disk() {
        let mut raw = empty_disk();
        raw.style = "RAW".into();
        let sc = scan(vec![raw]);
        let s = PlanSession::new(&sc, &sc.disks[0], None, 2).unwrap();
        assert!(plan_state(&sc, &s).style_note.contains("no está inicializado"));

        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, 2).unwrap();
        assert_eq!(plan_state(&sc, &s).style_note, "");
        s.set_field("style", "MBR");
        assert!(plan_state(&sc, &s).style_note.contains("reinicializará"));
    }

    /// A state that holds `disks` as the real scan and has nothing queued.
    fn state(disks: Vec<Disk>) -> State {
        let mut st = State { scan: Some(scan(disks)), ..State::default() };
        st.recompute();
        st
    }

    /// Row of the list that shows what starts at `offset` on disk 0.
    fn row_at(st: &State, offset: u64) -> i32 {
        st.row_of((0, offset)).unwrap_or_else(|| panic!("nothing at {offset} in the list"))
    }

    /// Queues an operation as the window does and checks that the whole queue still fits.
    fn queue(st: &mut State, op: QueuedOp) {
        st.undone.clear();
        st.pending.push(op);
        assert_eq!(st.recompute().0, None, "the queue must still fit");
    }

    /// Plans a creation of one partition of `size_gb` GB in the largest free space of disk 0 and queues it.
    fn queue_creation(st: &mut State, size_gb: &str) {
        st.selected_disk = Some(0);
        let mut s = start_plan(st, -1, 1).unwrap();
        s.set_field("size", size_gb);
        let op = s.to_op(&st.view.scan).unwrap();
        queue(st, op);
        st.selected_disk = None;
    }

    #[test]
    fn start_plan_uses_the_chosen_disk_or_free_block() {
        let two_blocks = disk(vec![
            item(Kind::Unallocated, MIB, 2 * GIB),
            item(Kind::Data, 2 * GIB + MIB, 10 * GIB),
            item(Kind::Unallocated, 12 * GIB + MIB, 80 * GIB),
        ]);
        let mut st = state(vec![two_blocks]);

        // With nothing chosen it is not known what to split.
        assert!(start_plan(&st, -1, 2).is_err());
        // A chosen disk: its largest gap is divided.
        st.selected_disk = Some(0);
        assert_eq!(start_plan(&st, -1, 2).unwrap().area.raw_offset, 12 * GIB + MIB);
        // A chosen gap: that one, even if it is the smallest.
        st.selected_disk = None;
        assert_eq!(start_plan(&st, 1, 1).unwrap().area.raw_offset, MIB);
        // A partition holding data cannot be split: it falls back to the disk's largest gap.
        assert_eq!(start_plan(&st, 2, 2).unwrap().area.raw_offset, 12 * GIB + MIB);
    }

    #[test]
    fn a_second_creation_goes_into_the_space_the_first_one_left() {
        let mut st = state(vec![empty_disk()]);
        queue_creation(&mut st, "20");
        // The new partition is on the map already, and the free space starts after it.
        let first = row_at(&st, MIB);
        assert!(st.item(first).unwrap().1.kind == Kind::Data && st.view.is_pending(st.item(first).unwrap().0, st.item(first).unwrap().1));
        st.selected_disk = Some(0);
        let second = start_plan(&st, -1, 1).unwrap();
        assert_eq!(second.area.raw_offset, MIB + 20 * GIB);
        // E: went to the first partition, so the second one is offered the next free letter.
        assert_eq!(second.plan.parts[0].letter, Some('G'));
        queue_creation(&mut st, "30");
        assert_eq!(st.pending.len(), 2);
        assert_eq!(st.view.scan.disks[0].items.iter().filter(|i| i.number.is_some()).count(), 2);
        // The real scan has not changed at all.
        assert!(st.scan.as_ref().unwrap().disks[0].items.iter().all(|i| i.kind == Kind::Unallocated));
    }

    #[test]
    fn what_was_just_created_can_be_formatted_relabelled_and_deleted_before_applying() {
        let mut st = state(vec![empty_disk()]);
        queue_creation(&mut st, "20");
        let new = row_at(&st, MIB);

        // Formatting and changing the letter of a partition that does not exist on the disk yet.
        let op = build_op(&st, new, "format", "Fotos", "exFAT").unwrap();
        assert_eq!(op.describe(), "Formatear E: como exFAT, etiqueta \"Fotos\"");
        queue(&mut st, op);
        let op = build_op(&st, new, "letter", "H", "").unwrap();
        queue(&mut st, op);
        let (disk, it) = st.item(new).unwrap();
        assert_eq!((it.fs.as_str(), it.label.as_str(), it.letter), ("exFAT", "Fotos", Some('H')));
        assert!(st.view.is_pending(disk, it));
        // The letter it gave up is free again for whatever comes next.
        assert!(ops::free_letters(&st.view.scan).contains(&'E'));
        assert!(!ops::free_letters(&st.view.scan).contains(&'H'));

        // Changing its label goes through the same checks as for a real partition.
        let err = build_op(&st, new, "label", &"x".repeat(12), "").unwrap_err();
        assert!(err.contains("11"), "{err}");

        // Deleting it leaves one free block again, and the list shows exactly that.
        let op = build_op(&st, new, "delete", "", "").unwrap();
        queue(&mut st, op);
        assert_eq!(st.pending.len(), 4);
        assert!(st.view.scan.disks[0].items.iter().all(|i| i.kind == Kind::Unallocated));
        assert!(st.view.touched.is_empty());
        assert!(st.scan.as_ref().unwrap().disks[0].items.iter().all(|i| i.kind == Kind::Unallocated));
    }

    #[test]
    fn the_pending_list_is_numbered_in_the_order_it_runs() {
        let mut st = state(vec![empty_disk()]);
        queue_creation(&mut st, "20");
        let op = build_op(&st, row_at(&st, MIB), "label", "Datos", "").unwrap();
        queue(&mut st, op);
        let lines: Vec<String> = st.pending.iter().enumerate().map(|(i, op)| format!("{}. {}", i + 1, op.describe())).collect();
        assert!(lines[0].starts_with("1. Crear 1 partición en el disco 0 (GPT): E: NTFS 20 GB"), "{}", lines[0]);
        assert_eq!(lines[1], "2. Cambiar etiqueta de E: a \"Datos\"");
    }

    /// Disk 0 with F: (10 GiB) at the start, a free block, G: (10 GiB) and another free block.
    fn disk_with_two_partitions() -> Disk {
        let mut f = item(Kind::Data, MIB, 10 * GIB);
        (f.letter, f.fs, f.label) = (Some('F'), "NTFS".into(), "Fotos".into());
        let mut g = item(Kind::Data, 20 * GIB + MIB, 10 * GIB);
        (g.letter, g.fs, g.label) = (Some('G'), "NTFS".into(), "Copias".into());
        disk(vec![f, item(Kind::Unallocated, 10 * GIB + MIB, 10 * GIB), g, item(Kind::Unallocated, 30 * GIB + MIB, 70 * GIB - MIB)])
    }

    #[test]
    fn deleting_selects_the_free_space_that_takes_its_place() {
        let mut st = state(vec![disk_with_two_partitions()]);
        let g = row_at(&st, 20 * GIB + MIB);
        st.selected = Some((0, 20 * GIB + MIB));
        let op = build_op(&st, g, "delete", "", "").unwrap();
        assert_eq!(op.describe(), "Eliminar G: Copias(NTFS), 10 GB (disco 0)");
        queue(&mut st, op);
        // G: and the two blocks around it are one block now, and that block is what is selected.
        let items = &st.view.scan.disks[0].items;
        assert_eq!(items.len(), 2, "F: and one free block");
        assert_eq!((items[1].kind, items[1].offset), (Kind::Unallocated, 10 * GIB + MIB));
        assert_eq!(st.selected, Some((0, 10 * GIB + MIB)));
        let (_, selected) = st.item(st.row_of(st.selected.unwrap()).unwrap()).unwrap();
        assert_eq!(selected.kind, Kind::Unallocated);
        // Undo brings the partition back and selects it again.
        st.undone.extend(st.pending.pop());
        st.recompute();
        assert_eq!(st.selected, Some((0, 10 * GIB + MIB)), "the block that was selected is now the one between F: and G:");
        assert!(st.view.scan.disks[0].items.iter().any(|i| i.letter == Some('G')));
    }

    #[test]
    fn deleting_is_not_offered_for_what_must_not_be_deleted() {
        let mut win = item(Kind::Data, MIB, 10 * GIB);
        (win.letter, win.fs, win.is_boot) = (Some('C'), "NTFS".into(), true);
        let mut st = state(vec![disk_with_two_partitions(), {
            let mut d = disk(vec![win]);
            d.number = 1;
            d
        }]);
        st.scan.as_mut().unwrap().sys_drive = Some('C');
        st.recompute();
        // The Windows partition, the drive the application runs from and a gap are refused...
        let windows = st.row_of((1, MIB)).unwrap();
        assert!(build_op(&st, windows, "delete", "", "").is_err());
        let gap = row_at(&st, 10 * GIB + MIB);
        assert!(build_op(&st, gap, "delete", "", "").unwrap_err().contains("no asignado"));
        st.scan.as_mut().unwrap().exe_drive = Some('F');
        st.recompute();
        assert!(build_op(&st, row_at(&st, MIB), "delete", "", "").unwrap_err().contains("aplicación"));
        // ...and an operation nobody knows about is too.
        assert!(build_op(&st, row_at(&st, 20 * GIB + MIB), "borrar", "", "").is_err());
    }

    #[test]
    fn initializing_is_built_for_the_selected_empty_disk_and_follows_the_queue() {
        let mut st = state(vec![empty_disk()]);
        // Nothing is selected, or the disk has partitions: nothing to build.
        assert!(build_set_style(&st).unwrap_err().contains("ningún disco"));
        st.selected_disk = Some(0);
        let op = build_set_style(&st).unwrap();
        assert_eq!(op.describe(), "Inicializar el disco 0 como MBR");
        queue(&mut st, op);
        // The preview is MBR now, so the next one flips it back, and the disk shows no reserved partition.
        assert_eq!(st.view.scan.disks[0].style, "MBR");
        let back = build_set_style(&st).unwrap();
        assert_eq!(back.describe(), "Inicializar el disco 0 como GPT");
        queue(&mut st, back);
        assert_eq!(st.view.scan.disks[0].style, "GPT");
        assert!(st.view.scan.disks[0].items.iter().any(|i| i.kind == Kind::Msr), "the reserved partition of a new GPT table");

        let mut st = state(vec![disk_with_two_partitions()]);
        st.selected_disk = Some(0);
        assert!(build_set_style(&st).unwrap_err().contains("particiones"));
        // Once the queue empties the disk, the style can be switched in the same queue.
        for op in build_delete_all(&st).unwrap() {
            queue(&mut st, op);
        }
        let op = build_set_style(&st).unwrap();
        queue(&mut st, op);
        assert_eq!(st.view.scan.disks[0].style, "MBR");
    }

    #[test]
    fn a_double_click_opens_only_real_partitions_with_a_drive_letter() {
        let mut st = state(vec![disk_with_two_partitions()]);
        assert_eq!(folder_to_open(&st, row_at(&st, MIB)).as_deref(), Some("F:\\"));
        assert_eq!(folder_to_open(&st, row_at(&st, 20 * GIB + MIB)).as_deref(), Some("G:\\"));
        // Free space has nothing to open, and neither has a row that does not exist.
        assert_eq!(folder_to_open(&st, row_at(&st, 10 * GIB + MIB)), None);
        assert_eq!(folder_to_open(&st, 99), None);
        // A queued letter change is not on the disk yet: the partition still answers to the letter it has.
        let op = build_op(&st, row_at(&st, MIB), "letter", "H", "").unwrap();
        queue(&mut st, op);
        assert_eq!(folder_to_open(&st, row_at(&st, MIB)).as_deref(), Some("F:\\"));
        // What the queue is going to create is not on the disk yet.
        queue_creation(&mut st, "5");
        let pending: Vec<i32> = (0..10).filter(|id| st.item(*id).is_some_and(|(d, it)| st.view.is_pending(d, it) && it.number.is_some())).collect();
        assert!(!pending.is_empty(), "the created partition is on the preview");
        for id in pending {
            if st.item(id).is_some_and(|(_, it)| it.offset != MIB) {
                assert_eq!(folder_to_open(&st, id), None);
            }
        }
    }

    #[test]
    fn a_letter_asked_for_by_an_operation_in_the_queue_is_not_offered_again() {
        let mut st = state(vec![disk_with_two_partitions()]);
        let op = build_op(&st, row_at(&st, MIB), "letter", "H", "").unwrap();
        queue(&mut st, op);
        assert!(build_op(&st, row_at(&st, 20 * GIB + MIB), "letter", "H", "").unwrap_err().contains("H:"));
        // F: is the one that became free.
        assert!(build_op(&st, row_at(&st, 20 * GIB + MIB), "letter", "F", "").is_ok());
    }

    #[test]
    fn when_the_disks_change_the_operations_that_no_longer_fit_are_dropped_with_a_notice() {
        let mut st = state(vec![disk_with_two_partitions()]);
        let op = build_op(&st, row_at(&st, MIB), "label", "Nueva", "").unwrap();
        queue(&mut st, op);
        let op = build_op(&st, row_at(&st, 20 * GIB + MIB), "label", "Otra", "").unwrap();
        queue(&mut st, op);
        st.undone.push(build_op(&st, row_at(&st, MIB), "label", "Rehacer", "").unwrap());

        // Somebody removed G: from outside: the second operation points at nothing.
        let mut changed = disk_with_two_partitions();
        changed.items.remove(2);
        st.scan = Some(scan(vec![changed]));
        let (notice, _) = st.recompute();
        let notice = notice.expect("the queue should have been trimmed");
        assert!(notice.contains("Se descartaron 1 operación"), "{notice}");
        assert_eq!(st.pending.len(), 1);
        assert!(st.undone.is_empty(), "redo makes no sense on a queue that changed");
        assert_eq!(st.view.scan.disks[0].items[0].label, "Nueva", "what still fits is still shown");
        // Once trimmed, recomputing again says nothing.
        assert_eq!(st.recompute().0, None);
    }

    #[test]
    fn a_queue_handed_over_by_the_previous_window_is_checked_like_any_other() {
        // The operations as the previous window held them, carried through the file.
        let mut before = state(vec![disk_with_two_partitions()]);
        let op = build_op(&before, row_at(&before, MIB), "label", "Nueva", "").unwrap();
        queue(&mut before, op);
        let op = build_op(&before, row_at(&before, 20 * GIB + MIB), "label", "Otra", "").unwrap();
        queue(&mut before, op);
        let dir = std::env::temp_dir();
        let path = handoff::save(&before.pending).unwrap();
        let handed = handoff::load(&path).unwrap();
        assert_eq!(handed, before.pending);
        assert!(path.starts_with(&dir) && !path.exists());

        // The new window starts with them and the disks as they are: everything fits, nothing was applied.
        let mut st = State { scan: Some(scan(vec![disk_with_two_partitions()])), pending: handed.clone(), ..State::default() };
        assert_eq!(st.recompute().0, None);
        assert_eq!(st.pending, before.pending);
        assert_eq!(st.view.scan.disks[0].items[0].label, "Nueva", "they are drawn as pending changes");
        assert_eq!(handed_over_note(2, st.pending.len()), "Se recuperaron 2 operación(es) pendiente(s) de la ventana anterior: revisa la lista y pulsa Aplicar.");

        // The disks changed while the window restarted: the ones that no longer fit are dropped with the usual notice.
        let mut changed = disk_with_two_partitions();
        changed.items.remove(2);
        let mut st = State { scan: Some(scan(vec![changed])), pending: handed, ..State::default() };
        let notice = st.recompute().0.expect("the queue should have been trimmed");
        assert!(notice.contains("Se descartaron 1 operación"), "{notice}");
        assert_eq!(st.pending.len(), 1);
        assert_eq!(handed_over_note(2, st.pending.len()), "Se recuperaron 1 de 2 operación(es) pendiente(s) de la ventana anterior: revisa la lista y pulsa Aplicar.");
    }

    #[test]
    fn a_typed_key_picks_the_free_letter_it_stands_for() {
        let free: Vec<String> = ["E", "G", "H"].iter().map(|s| s.to_string()).collect();
        assert_eq!(letter_for_key(&free, "g").as_deref(), Some("G"));
        assert_eq!(letter_for_key(&free, "H").as_deref(), Some("H"));
        // Taken letters, other characters and several characters pick nothing.
        for typed in ["f", "1", " ", "", "ge", "ñ"] {
            assert_eq!(letter_for_key(&free, typed), None, "{typed:?}");
        }
    }

    #[test]
    fn the_status_line_after_a_handover_stays_quiet_when_nothing_survived() {
        // The dialog that lists what was dropped already says it all.
        assert_eq!(handed_over_note(3, 0), "");
    }

    #[test]
    fn the_queue_path_reaches_the_elevated_window_whole_even_with_spaces_and_quotes() {
        let path = r"C:\Users\Nombre Apellido\AppData\Local\Temp\partition-mann-cola-0123.json";
        let out = disks::run_powershell(&format!("Write-Output {HANDOFF_ARGUMENTS}"), &[("PM_QUEUE", path.to_string())]).unwrap();
        assert_eq!(out.trim(), format!("--cola \"{path}\""));
        // And the receiving side reads back exactly that path.
        let args = vec!["partition_mann.exe".to_string(), "--cola".to_string(), path.to_string()];
        assert_eq!(handoff::path_from_args(&args), Some(std::path::PathBuf::from(path)));
    }

    #[test]
    fn no_operation_is_built_before_the_disks_are_read() {
        let st = State::default();
        assert!(build_op(&st, 0, "delete", "", "").is_err());
        assert!(start_plan(&st, -1, 2).is_err());
    }
}
