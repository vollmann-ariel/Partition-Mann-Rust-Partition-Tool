#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod diag;
mod disks;
mod ops;
mod plan;
#[cfg(test)]
mod real_disk_test;

use disks::{fmt_bytes, Disk, Item, Kind, Scan};
use ops::{OpKind, QueuedOp};
use plan::{PartType, Seg, Style};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::sync::{Arc, Mutex, MutexGuard};

slint::include_modules!();

/// Estado de la aplicación, compartido entre la interfaz y los hilos de trabajo.
#[derive(Default)]
struct State {
    scan: Option<Scan>,
    /// Para cada fila de la tabla: (índice de disco, índice de elemento). `None` en las cabeceras.
    index: Vec<Option<(usize, usize)>>,
    /// Partición seleccionada: (número de disco, offset). Sobrevive a las actualizaciones.
    selected: Option<(u32, u64)>,
    /// Disco elegido pulsando su cabecera (número de disco). Excluye a `selected`.
    selected_disk: Option<u32>,
    /// Diálogo «Dividir disco» / «Crear partición» abierto.
    plan: Option<PlanSession>,
    pending: Vec<QueuedOp>,
    undone: Vec<QueuedOp>,
    /// `--simulate`: se valida todo contra los discos reales pero no se ejecuta ninguna escritura.
    dry_run: bool,
}

impl State {
    fn item(&self, id: i32) -> Option<(&Disk, &Item)> {
        let (di, ii) = (*self.index.get(usize::try_from(id).ok()?)?)?;
        let disk = self.scan.as_ref()?.disks.get(di)?;
        Some((disk, disk.items.get(ii)?))
    }

    fn row_of(&self, key: (u32, u64)) -> Option<i32> {
        let scan = self.scan.as_ref()?;
        self.index.iter().position(|e| match e {
            Some((di, ii)) => {
                let d = &scan.disks[*di];
                (d.number, d.items[*ii].offset) == key
            }
            None => false,
        }).map(|p| p as i32)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn strings<I: IntoIterator<Item = String>>(it: I) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(it.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

// ---------------------------------------------------------------- vista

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

/// Color de la barra: 0 primaria (azul), 1 lógica (verde), 2 sin asignar (cuadriculado).
fn tone(k: Kind) -> i32 {
    match k {
        Kind::Logical => 1,
        Kind::Unallocated => 2,
        _ => 0,
    }
}

/// Nombre corto de la partición: "D: Backup(NTFS)", "(EFI)", "(Sin asignar)".
fn item_title(it: &Item) -> String {
    match (it.kind, it.letter) {
        (Kind::Unallocated, _) => "(Sin asignar)".into(),
        (_, Some(l)) => format!("{l}: {}({})", it.label, it.fs),
        (Kind::Efi, None) => "(EFI)".into(),
        (Kind::Msr, None) => "(Reservada)".into(),
        (Kind::Recovery, None) => "(Recuperación)".into(),
        (_, None) => format!("*: ({})", it.fs),
    }
}

/// Título del panel de operaciones: "Unidad (C:)".
fn sel_title(disk: &Disk, it: &Item) -> String {
    match (it.kind, it.letter, it.number) {
        (Kind::Unallocated, _, _) => "Espacio sin asignar".into(),
        (_, Some(l), _) => format!("Unidad ({l}:)"),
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
    if f.is_empty() { "Ninguno".into() } else { f.join(", ") }
}

fn item_row(disk: &Disk, di: usize, it: &Item, id: i32) -> Row {
    let dash = || SharedString::from("-");
    let unalloc = it.kind == Kind::Unallocated;
    Row {
        id,
        header: false,
        title: item_title(it).into(),
        fs: if unalloc { dash() } else { it.fs.clone().into() },
        total: fmt_bytes(it.size).into(),
        used: it.used().map_or_else(dash, |u| fmt_bytes(u).into()),
        free: it.free.map_or_else(dash, |f| fmt_bytes(f).into()),
        kind: kind_text(it).into(),
        status: status_text(it).into(),
        weight: (it.size as f64 / disk.size.max(1) as f64) as f32,
        used_frac: match (it.kind, it.used(), it.size) {
            (Kind::Msr, _, _) => 1.0, // la partición reservada está ocupada por definición
            (_, Some(u), s) if s > 0 => (u as f64 / s as f64).clamp(0.0, 1.0) as f32,
            _ => 0.0,
        },
        tone: tone(it.kind),
        disk: di as i32,
        locked: false,
    }
}

type Models = (Vec<Row>, Vec<DiskItem>, Vec<Option<(usize, usize)>>);

fn build_models(scan: &Scan) -> Models {
    let (mut rows, mut maps, mut index) = (Vec::new(), Vec::new(), Vec::new());
    for (di, d) in scan.disks.iter().enumerate() {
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
            let row = item_row(d, di, it, rows.len() as i32);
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

/// Vuelca todo el estado a la ventana.
fn sync(ui: &MainWindow, st: &mut State) {
    let (rows, maps, index) = st.scan.as_ref().map(build_models).unwrap_or_default();
    st.index = index;
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_disks(ModelRc::new(VecModel::from(maps)));
    ui.set_selected(st.selected.and_then(|k| st.row_of(k)).unwrap_or(-1));
    let disk_row = st.selected_disk.and_then(|n| st.scan.as_ref()?.disks.iter().position(|d| d.number == n));
    ui.set_selected_disk(disk_row.map_or(-1, |p| p as i32));
    sync_selection(ui, st);
    ui.set_pending(strings(st.pending.iter().map(QueuedOp::describe)));
    ui.set_can_undo(!st.pending.is_empty());
    ui.set_can_redo(!st.undone.is_empty());
    ui.set_elevated(st.dry_run || st.scan.as_ref().is_some_and(|s| s.elevated));
    sync_pages(ui, st.scan.as_ref());
}

/// Datos de las pantallas de bienvenida, clonar y limpiar (todo sale del último análisis).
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

/// Datos del panel de un disco elegido por su cabecera.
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

/// Actualiza el panel de operaciones según el disco o la partición seleccionados.
fn sync_selection(ui: &MainWindow, st: &State) {
    ui.set_has_disk_selection(false);
    let Some(scan) = st.scan.as_ref() else {
        ui.set_has_selection(false);
        return;
    };
    if let Some(disk) = st.selected_disk.and_then(|n| scan.disks.iter().find(|d| d.number == n)) {
        ui.set_has_selection(false);
        ui.set_has_disk_selection(true);
        ui.set_dsel_title(format!("Disco {}", disk.number).into());
        ui.set_dsel_lines(strings(disk_lines(disk)));
        ui.set_dsel_convert(
            match disk.style.as_str() {
                "GPT" => "Convertir a MBR",
                "MBR" => "Convertir a GPT",
                _ => "Inicializar disco",
            }
            .into(),
        );
        ui.set_reason_split(plan_blocker(scan, &st.pending, disk, None).unwrap_or_default().into());
        return;
    }
    let Some((disk, it)) = st.item(ui.get_selected()) else {
        ui.set_has_selection(false);
        return;
    };
    let queued = st.pending.iter().any(|o| o.disk == disk.number && Some(o.part) == it.number);
    let reason = |r: Result<(), String>| -> SharedString {
        if queued {
            "Ya hay una operación pendiente en esta partición.".into()
        } else {
            r.err().unwrap_or_default().into()
        }
    };
    ui.set_reason_format(reason(ops::check_format(scan, disk, it)));
    ui.set_reason_label(reason(ops::check_label(scan, disk, it)));
    ui.set_reason_letter(reason(ops::check_letter(scan, disk, it)));
    let split_reason = if it.kind == Kind::Unallocated { plan_blocker(scan, &st.pending, disk, Some(it.offset)) } else { None };
    ui.set_reason_split(split_reason.unwrap_or_default().into());
    ui.set_free_space(it.kind == Kind::Unallocated);
    ui.set_sel_title(sel_title(disk, it).into());
    let mut lines = vec![format!("Capacidad: {}", fmt_bytes(it.size))];
    if let (Some(u), Some(f)) = (it.used(), it.free) {
        lines.push(format!("Usado: {}  ·  Libre: {}", fmt_bytes(u), fmt_bytes(f)));
    }
    if it.kind != Kind::Unallocated {
        lines.push(format!("Sistema de archivos: {}", if it.fs.is_empty() { "-" } else { &it.fs }));
    }
    lines.push(format!("Tipo: {}", kind_text(it)));
    if let Some(n) = it.number {
        let sys = if disk.is_system { ", disco del sistema" } else { "" };
        lines.push(format!("Disco {} ({}), partición {n}{sys}", disk.number, disk.bus));
    }
    ui.set_sel_lines(strings(lines));
    ui.set_has_selection(true);
}

// ---------------------------------------------------------------- particiones nuevas

/// Por qué no se pueden crear particiones ahora mismo en este disco (o en el hueco `prefer`).
/// `None` si se puede.
fn plan_blocker(scan: &Scan, pending: &[QueuedOp], disk: &Disk, prefer: Option<u64>) -> Option<String> {
    ops::check_create_disk(scan, disk)
        .err()
        .or_else(|| {
            let queued = pending.iter().any(|o| o.disk == disk.number && matches!(o.kind, OpKind::Create(_)));
            queued.then(|| "Ya hay una creación de particiones pendiente en este disco: aplícala o deshazla antes.".to_string())
        })
        .or_else(|| plan::find_area(disk, prefer).err())
}

/// Diálogo «Dividir disco» (varias particiones) o «Crear partición» (una): es el mismo,
/// solo cambia `multi`. Guarda la zona libre elegida, el plan y la partición que se edita.
struct PlanSession {
    multi: bool,
    area: plan::Area,
    plan: plan::Plan,
    sel: usize,
    /// Motivo por el que falló el último «Aceptar»; se borra al editar cualquier campo.
    error: String,
}

impl PlanSession {
    fn new(scan: &Scan, disk: &Disk, prefer: Option<u64>, multi: bool, pending: &[QueuedOp]) -> Result<Self, String> {
        if let Some(reason) = plan_blocker(scan, pending, disk, prefer) {
            return Err(reason);
        }
        let area = plan::find_area(disk, prefer)?;
        let letters = ops::free_letters(scan, pending);
        let plan = plan::Plan::new(area.size, area.style, if multi { 2 } else { 1 }, letters, area.existing_primaries);
        Ok(PlanSession { multi, area, plan, sel: 0, error: String::new() })
    }

    /// La operación que se pondrá en la cola al aceptar. Falla si el plan no es válido, si
    /// choca con la cola o si ya no cuadra con el estado actual de los discos.
    fn to_op(&self, scan: &Scan, pending: &[QueuedOp]) -> Result<QueuedOp, String> {
        let disk = scan.disks.iter().find(|d| d.number == self.area.disk).ok_or("El disco ya no existe.")?;
        let op = QueuedOp::create(disk.number, self.plan.to_spec(&self.area, disk)?);
        ops::check_queue(pending, &op)?;
        ops::verify(scan, &op)?;
        Ok(op)
    }

    /// Partición que se está editando (siempre hay al menos una).
    fn selected(&self) -> usize {
        self.sel.min(self.plan.count() - 1)
    }

    /// Aplica lo que el usuario escribió o eligió en un campo.
    fn set_field(&mut self, field: &str, value: &str) {
        let i = self.selected();
        let v = value.trim();
        match field {
            "count" if self.multi => {
                if let Ok(n) = v.parse::<usize>() {
                    self.plan.set_count(n);
                }
            }
            "style" if self.multi && self.area.empty_disk => {
                if let Some(style) = Style::parse(v) {
                    self.plan.set_style(style);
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
                // Una sola letra con «:» opcional («H», «h:») o «Ninguna»; lo demás se ignora.
                // (Mirar solo el primer carácter confundía «Ninguna» con la letra N.)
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

    /// Flechas de los campos numéricos: `dir` positivo suma, negativo resta.
    fn step(&mut self, field: &str, dir: i32) {
        let i = self.selected();
        let by = plan::step_for(self.plan.total);
        let nudge = |v: u64| if dir >= 0 { v.saturating_add(by) } else { v.saturating_sub(by) };
        match field {
            "count" if self.multi => {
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

    /// Arrastre sobre la barra: `frac` es la posición del puntero dentro del tramo editable (0 a 1).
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

    fn title(&self) -> &'static str {
        if self.multi { "Dividir disco" } else { "Crear partición" }
    }
}

/// Qué disco y qué hueco se reparten: el disco elegido (el hueco mayor) o el hueco seleccionado.
fn start_plan(st: &State, row: i32, multi: bool) -> Result<PlanSession, String> {
    let scan = st.scan.as_ref().ok_or("Aún no se han leído los discos.")?;
    let (disk, prefer) = match (st.selected_disk, st.item(row)) {
        (Some(n), _) => (scan.disks.iter().find(|d| d.number == n), None),
        (None, Some((d, it))) => (Some(d), (it.kind == Kind::Unallocated).then_some(it.offset)),
        (None, None) => (None, None),
    };
    let disk = disk.ok_or("Elige primero un disco o un espacio sin asignar.")?;
    PlanSession::new(scan, disk, prefer, multi, &st.pending)
}

/// Todo lo que pinta el diálogo, calculado a partir de la sesión.
fn plan_state(scan: &Scan, s: &PlanSession) -> PlanState {
    let Some(disk) = scan.disks.iter().find(|d| d.number == s.area.disk) else {
        return PlanState::default();
    };
    let plan = &s.plan;
    let i = s.selected();
    let p = &plan.parts[i];
    let weight = |bytes: u64| (bytes as f64 / disk.size.max(1) as f64) as f32;

    // Tira del disco: lo que ya hay antes de la zona, el plan y lo que hay después.
    let existing = |it: &Item| {
        let mut row = item_row(disk, 0, it, -1);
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

    // Tramo en el que se puede mover la partición elegida.
    let range = (plan.hi(i) - plan.lo(i)).max(1) as f64;
    // Lo que impide aceptar: el plan (tamaños, formatos…) o algo que aún no se puede aplicar de verdad.
    let spec = plan.to_spec(&s.area, disk);
    let issue = if s.error.is_empty() { spec.as_ref().err().cloned().unwrap_or_default() } else { s.error.clone() };
    let disk_style = Style::of_disk(&disk.style);
    let style_note = if !s.multi {
        ""
    } else if disk.style.eq_ignore_ascii_case("RAW") {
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
        multi: s.multi,
        title: s.title().into(),
        strip_heading: if s.multi { "Así quedará el disco" } else { "" }.into(),
        bar_heading: if s.multi { "" } else { "Tamaño y posición" }.into(),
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
    if let (Some(scan), Some(s)) = (st.scan.as_ref(), st.plan.as_ref()) {
        ui.set_plan(plan_state(scan, s));
    }
}

/// Aplica un cambio al diálogo de particiones y lo vuelve a pintar.
fn edit_plan(ui: &MainWindow, shared: &Shared, change: impl FnOnce(&mut PlanSession)) {
    let mut st = lock(shared);
    if let Some(s) = st.plan.as_mut() {
        s.error.clear();
        change(s);
    }
    push_plan(ui, &st);
}

// ---------------------------------------------------------------- acciones

fn start_refresh(ui: &MainWindow, shared: &Shared) {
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
                    st.scan = Some(s);
                    ui.set_status("Lista de discos actualizada".into());
                }
                Err(e) => ui.set_status(format!("Error al leer los discos: {e}").into()),
            }
            sync(&ui, &mut st);
            ui.set_busy(false);
        });
    });
}

fn build_op(st: &State, id: i32, kind: &str, a: &str, b: &str) -> Result<QueuedOp, String> {
    let scan = st.scan.as_ref().ok_or("Aún no se han leído los discos.")?;
    let (disk, it) = st.item(id).ok_or("No hay ninguna partición seleccionada.")?;
    let part = it.number.ok_or("El espacio no asignado no admite esta operación.")?;
    if st.pending.iter().any(|o| o.disk == disk.number && o.part == part) {
        return Err("Ya hay una operación pendiente en esta partición.".into());
    }
    let letter = it.letter.ok_or("La partición no tiene letra de unidad.")?;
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
            if !ops::free_letters(scan, &st.pending).contains(&new) {
                return Err(format!("La letra {new}: no está disponible."));
            }
            OpKind::Letter { new }
        }
        _ => return Err("Operación desconocida.".into()),
    };
    Ok(QueuedOp { disk: disk.number, part, size: it.size, letter, kind })
}

/// Comprueba toda la cola contra un análisis nuevo y, solo si todo cuadra, la ejecuta.
fn run_batch(list: &[QueuedOp], weak: &slint::Weak<MainWindow>, dry_run: bool) -> Result<usize, String> {
    let fresh = disks::scan()?;
    for op in list {
        ops::verify(&fresh, op).map_err(|e| format!("No se aplicó nada. «{}»: {e}", op.describe()))?;
    }
    for (i, op) in list.iter().enumerate() {
        let text = format!("Aplicando {}/{}: {}", i + 1, list.len(), op.describe());
        let _ = weak.upgrade_in_event_loop(move |ui| ui.set_busy_text(text.into()));
        ops::execute(op, dry_run).map_err(|e| {
            format!("Falló «{}»: {e}\nLas operaciones restantes no se ejecutaron.", op.describe())
        })?;
    }
    Ok(list.len())
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    let dry_run = std::env::args().any(|a| a == "--simulate");
    let shared: Shared = Arc::new(Mutex::new(State { dry_run, ..State::default() }));
    ui.set_simulate(dry_run);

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
                ui.set_apply_needs_word(st.pending.iter().any(QueuedOp::is_destructive));
                ui.set_apply_warning(ops::apply_warning(&st.pending).into());
                ui.set_confirm_text("".into());
                ui.set_dialog("apply".into());
                return;
            }
            let (Some(scan), Some((disk, it))) = (st.scan.as_ref(), st.item(ui.get_selected())) else {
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
                        let free = ops::free_letters(scan, &st.pending);
                        if free.is_empty() {
                            blocked(Err("No quedan letras de unidad libres.".into()));
                        } else {
                            ui.set_dlg_letter(free[0].to_string().into());
                            ui.set_free_letters(strings(free.iter().map(char::to_string)));
                            ui.set_dialog("letter".into());
                        }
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
            match build_op(&st, ui.get_selected(), &kind, &a, &b) {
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
            if st.pending.iter().any(QueuedOp::is_destructive) && word.trim() != ops::CONFIRM_WORD {
                ui.set_dlg_error(format!("Escribe {} para confirmar.", ops::CONFIRM_WORD).into());
                return;
            }
            // La cola se vacía ya: así una operación nunca puede ejecutarse dos veces.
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
                        st.scan = Some(s);
                    }
                    sync(&ui, &mut st);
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
        let weak = ui.as_weak();
        move || {
            let Ok(exe) = std::env::current_exe() else { return };
            let weak = weak.clone();
            std::thread::spawn(move || {
                let res = disks::run_powershell(
                    "Start-Process -FilePath $env:PM_EXE -Verb RunAs",
                    &[("PM_EXE", exe.to_string_lossy().into_owned())],
                );
                let _ = weak.upgrade_in_event_loop(move |ui| match res {
                    Ok(_) => {
                        let _ = slint::quit_event_loop();
                    }
                    Err(e) => {
                        ui.set_dlg_message(format!("No se pudo reiniciar como administrador: {e}").into());
                        ui.set_dialog("message".into());
                    }
                });
            });
        }
    });

    ui.on_select_disk({
        let (weak, shared) = (ui.as_weak(), shared.clone());
        move |row| {
            let ui = weak.unwrap();
            let mut st = lock(&shared);
            let number = usize::try_from(row)
                .ok()
                .and_then(|i| st.scan.as_ref()?.disks.get(i))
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
            match start_plan(&st, ui.get_selected(), mode == "split") {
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
            let (Some(scan), Some(s)) = (st.scan.as_ref(), st.plan.as_ref()) else { return };
            // Nada se escribe aquí: la operación solo entra en la cola, y se ejecuta con «Aplicar».
            match s.to_op(scan, &st.pending) {
                Ok(op) => {
                    ui.set_status(format!("En cola: {}", op.describe()).into());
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

    start_refresh(&ui, &shared);
    ui.run()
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
        }
    }

    fn empty_disk() -> Disk {
        disk(vec![item(Kind::Unallocated, MIB, 100 * GIB - MIB)])
    }

    fn scan(disks: Vec<Disk>) -> Scan {
        Scan { used_letters: vec!['C', 'D', 'F'], disks, ..Default::default() }
    }

    fn session(multi: bool) -> PlanSession {
        PlanSession::new(&scan(vec![]), &empty_disk(), None, multi, &[]).unwrap()
    }

    #[test]
    fn both_dialogs_are_the_same_session_in_two_modes() {
        let split = session(true);
        assert_eq!((split.plan.count(), split.title()), (2, "Dividir disco"));
        let create = session(false);
        assert_eq!((create.plan.count(), create.title()), (1, "Crear partición"));
        // Las letras salen de las libres del sistema (C, D y F están ocupadas).
        assert_eq!(split.plan.parts.iter().map(|p| p.letter).collect::<Vec<_>>(), [Some('E'), Some('G')]);
    }

    #[test]
    fn typed_values_are_interpreted_and_bad_ones_ignored() {
        let mut s = session(true);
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
        let mut s = session(true);
        s.set_field("letter", "g:"); // ya la usa la segunda partición
        assert_eq!(s.plan.parts[0].letter, Some('E'));
        s.set_field("letter", "H:");
        assert_eq!(s.plan.parts[0].letter, Some('H'));
        s.set_field("letter", "Ninguna");
        assert_eq!(s.plan.parts[0].letter, None);
        s.set_field("letter", "Zeta"); // una palabra no es una letra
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
        // Se edita siempre la partición elegida.
        s.sel = 1;
        s.set_field("label", "Otra");
        assert_eq!((s.plan.parts[0].label.as_str(), s.plan.parts[1].label.as_str()), ("Datos", "Otra"));
    }

    #[test]
    fn table_style_changes_only_when_splitting_an_empty_disk() {
        let mut s = session(true);
        s.set_field("style", "MBR");
        assert_eq!(s.plan.style, Style::Mbr);
        s.set_field("style", "otro");
        assert_eq!(s.plan.style, Style::Mbr);

        let mut create = session(false);
        create.set_field("style", "MBR");
        assert_eq!(create.plan.style, Style::Gpt, "al crear una partición no se toca la tabla");

        let used = disk(vec![
            item(Kind::Data, MIB, 10 * GIB),
            item(Kind::Unallocated, 10 * GIB + MIB, 90 * GIB - MIB),
        ]);
        let mut s = PlanSession::new(&scan(vec![]), &used, None, true, &[]).unwrap();
        s.set_field("style", "MBR");
        assert_eq!(s.plan.style, Style::Gpt, "un disco con particiones no cambia de estilo");
    }

    #[test]
    fn arrows_and_dragging_move_the_edges() {
        let mut s = session(true);
        s.step("count", 1);
        assert_eq!(s.plan.count(), 3);
        for _ in 0..5 {
            s.step("count", -1);
        }
        assert_eq!(s.plan.count(), 1, "nunca baja de una");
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
        s.drag("body", 2.0); // fuera de rango: se queda en el borde
        assert_eq!(s.plan.end(0), total);
        s.drag("raro", 0.3);
        assert_eq!(s.plan.end(0), total);
    }

    #[test]
    fn selection_follows_the_partition_count() {
        let mut s = session(true);
        s.set_field("count", "3");
        s.sel = 2;
        s.set_field("count", "1");
        assert_eq!(s.sel, 0);
        s.sel = 9;
        assert_eq!(s.selected(), 0, "un índice fuera de rango no rompe nada");
    }

    #[test]
    fn accepting_builds_a_create_operation_with_absolute_positions() {
        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, true, &[]).unwrap();
        s.set_field("label", "Datos");
        let op = s.to_op(&sc, &[]).unwrap();
        let OpKind::Create(spec) = &op.kind else { panic!("tenía que ser una creación") };
        assert_eq!((op.disk, op.part), (0, 0), "no apunta a ninguna partición existente");
        assert!(op.is_destructive());
        assert_eq!(spec.volumes.len(), 2);
        // Posiciones absolutas: el hueco empieza en 1 MiB y se reparte entero, una partición tras otra.
        assert_eq!(spec.volumes[0].offset, MIB);
        assert_eq!(spec.volumes[1].offset, spec.volumes[0].offset + spec.volumes[0].size);
        assert_eq!((spec.volumes[0].label.as_str(), spec.volumes[0].letter), ("Datos", Some('E')));
        assert_eq!((spec.gap_offset, spec.disk_serial.as_str()), (MIB, "SN-TEST"));
        assert!(op.describe().starts_with("Crear 2 particiones en el disco 0 (GPT): E: NTFS "), "{}", op.describe());
    }

    #[test]
    fn accepting_is_refused_when_it_clashes_with_the_queue() {
        let sc = scan(vec![empty_disk()]);
        let s = PlanSession::new(&sc, &sc.disks[0], None, false, &[]).unwrap();
        let first = s.to_op(&sc, &[]).unwrap();
        let queue = std::slice::from_ref(&first);
        // Una segunda creación en el mismo disco no entra mientras la primera siga en la cola...
        assert!(s.to_op(&sc, queue).unwrap_err().contains("pendiente"));
        // ...y el diálogo ni siquiera se abre.
        assert!(PlanSession::new(&sc, &sc.disks[0], None, false, queue).is_err());
        assert!(plan_blocker(&sc, queue, &sc.disks[0], None).is_some());
        // La letra reservada por la cola ya no se ofrece.
        assert!(!ops::free_letters(&sc, queue).contains(&'E'));
    }

    #[test]
    fn protected_disks_do_not_open_the_dialog() {
        let mut sys = empty_disk();
        sys.is_system = true;
        let sc = scan(vec![sys]);
        let err = PlanSession::new(&sc, &sc.disks[0], None, true, &[]).err().unwrap();
        assert!(err.contains("Windows"), "{err}");
        let ok = scan(vec![empty_disk()]);
        assert!(plan_blocker(&ok, &[], &ok.disks[0], None).is_none());
    }

    #[test]
    fn the_dialog_blocks_accept_for_what_cannot_be_applied_yet() {
        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, true, &[]).unwrap();
        assert!(plan_state(&sc, &s).can_accept);
        // Lógica en MBR: el diseño es válido, pero todavía no se puede escribir de verdad.
        s.set_field("style", "MBR");
        s.set_field("kind", "Lógica");
        let state = plan_state(&sc, &s);
        assert!(!state.can_accept);
        assert!(state.issue.contains("lógicas"), "{}", state.issue);
        assert!(s.to_op(&sc, &[]).unwrap_err().contains("lógicas"));
        // Un error al aceptar se muestra en el diálogo hasta que se edita algo.
        s.set_field("kind", "Primaria");
        s.error = "El disco cambió.".into();
        assert_eq!(plan_state(&sc, &s).issue, "El disco cambió.");
    }

    #[test]
    fn style_note_explains_what_happens_to_an_empty_or_raw_disk() {
        let mut raw = empty_disk();
        raw.style = "RAW".into();
        let sc = scan(vec![raw]);
        let s = PlanSession::new(&sc, &sc.disks[0], None, true, &[]).unwrap();
        assert!(plan_state(&sc, &s).style_note.contains("no está inicializado"));

        let sc = scan(vec![empty_disk()]);
        let mut s = PlanSession::new(&sc, &sc.disks[0], None, true, &[]).unwrap();
        assert_eq!(plan_state(&sc, &s).style_note, "");
        s.set_field("style", "MBR");
        assert!(plan_state(&sc, &s).style_note.contains("reinicializará"));
    }

    #[test]
    fn start_plan_uses_the_chosen_disk_or_free_block() {
        let two_blocks = disk(vec![
            item(Kind::Unallocated, MIB, 2 * GIB),
            item(Kind::Data, 2 * GIB + MIB, 10 * GIB),
            item(Kind::Unallocated, 12 * GIB + MIB, 80 * GIB),
        ]);
        let mut st = State { scan: Some(scan(vec![two_blocks])), ..State::default() };
        st.index = vec![None, Some((0, 0)), Some((0, 1)), Some((0, 2))];

        // Sin elegir nada no se sabe qué dividir.
        assert!(start_plan(&st, -1, true).is_err());
        // Un disco elegido: se reparte su mayor hueco.
        st.selected_disk = Some(0);
        assert_eq!(start_plan(&st, -1, true).unwrap().area.raw_offset, 12 * GIB + MIB);
        // Un hueco elegido: ese, aunque sea el menor.
        st.selected_disk = None;
        assert_eq!(start_plan(&st, 1, false).unwrap().area.raw_offset, MIB);
        // Una partición con datos no se puede dividir: se cae al mayor hueco del disco.
        assert_eq!(start_plan(&st, 2, true).unwrap().area.raw_offset, 12 * GIB + MIB);
    }
}
