//! Prueba contra un disco REAL. Solo se lanza a mano: nunca se ejecuta sola.
//!
//! Crea y formatea particiones de prueba en un disco vacío, usa sobre ellas las operaciones de
//! formatear, cambiar etiqueta y cambiar letra, comprueba cada resultado con un análisis nuevo y,
//! al terminar, borra lo que creó y deja el disco como estaba (también si algo falla a medias).
//!
//! Fases: (1) crear tres particiones, (2) etiqueta, letra y formato sobre ellas, (3) crear sobre el
//! disco vacío cambiándolo a MBR y (4) crear sobre el disco vacío cambiándolo otra vez a GPT, con lo
//! que Windows añade una partición reservada de 16 MiB al principio que luego se quita.
//!
//! Protecciones:
//! * Está marcada `#[ignore]`: `cargo test` normal no la ejecuta.
//! * Exige permisos de administrador.
//! * El disco se indica por número, nombre y número de serie, y los tres tienen que coincidir.
//! * El disco tiene que estar en línea, no ser el de Windows y no tener ninguna partición.
//! * Solo se borran las particiones que la propia prueba creó (por su posición exacta) y, al
//!   devolver el disco a GPT, la partición reservada que Windows añade sola; todo ello solo si
//!   el número de serie del disco sigue siendo el esperado.
//!
//! Uso, en una consola de administrador:
//!
//! ```text
//! set PM_REAL_DISK=0
//! set PM_REAL_DISK_NAME=<nombre del disco tal como lo muestra la aplicación>
//! set PM_REAL_DISK_SERIAL=<número de serie>
//! cargo test real_disk -- --ignored --nocapture --test-threads=1
//! ```

use crate::disks::{self, Disk, Item, Kind, Scan};
use crate::ops::{self, OpKind, QueuedOp};
use crate::plan::{self, Plan, Style, GIB, MIB};

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("falta la variable de entorno {name}"))
}

/// Particiones de todos los discos menos `skip`: (disco, número, inicio, tamaño).
fn snapshot(scan: &Scan, skip: u32) -> Vec<(u32, Option<u32>, u64, u64)> {
    scan.disks
        .iter()
        .filter(|d| d.number != skip)
        .flat_map(|d| d.items.iter().map(move |i| (d.number, i.number, i.offset, i.size)))
        .collect()
}

fn fresh(number: u32) -> (Scan, Disk) {
    let scan = disks::scan().expect("no se pudieron leer los discos");
    let disk = scan.disks.iter().find(|d| d.number == number).expect("el disco ya no existe").clone();
    (scan, disk)
}

fn item_at(disk: &Disk, offset: u64) -> &Item {
    disk.items
        .iter()
        .find(|i| i.number.is_some() && i.offset == offset)
        .unwrap_or_else(|| panic!("no hay ninguna partición en la posición {offset}"))
}

fn show(disk: &Disk) {
    println!("   estilo {}", disk.style);
    for i in &disk.items {
        println!(
            "   {:?} n={:?} inicio={} tamaño={} letra={:?} formato={} etiqueta={:?}",
            i.kind, i.number, i.offset, i.size, i.letter, i.fs, i.label
        );
    }
}

/// Borra las particiones de prueba (por su posición exacta) al salir, aunque la prueba falle.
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
             if (([string]$d.SerialNumber).Trim() -ne $env:PM_SERIAL) { throw 'No es el disco de la prueba.' }\n\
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
            eprintln!("¡LA LIMPIEZA FALLÓ! Borra a mano las particiones de prueba del disco {}: {e}", self.disk);
        }
    }
}

/// Devuelve el disco (vacío) a su estilo de tabla original al salir, aunque la prueba falle.
struct RestoreStyle {
    disk: u32,
    serial: String,
    style: String,
}

impl RestoreStyle {
    fn run(&self) -> Result<(), String> {
        disks::run_powershell(
            "$d = Get-Disk -Number ([int]$env:PM_DISK)\n\
             if (([string]$d.SerialNumber).Trim() -ne $env:PM_SERIAL) { throw 'No es el disco de la prueba.' }\n\
             if ($d.PartitionStyle.ToString() -ne $env:PM_STYLE) {\n\
                 if (@(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue).Count -ne 0) { throw 'El disco tiene particiones.' }\n\
                 Set-Disk -Number $d.Number -PartitionStyle $env:PM_STYLE\n\
             }\n\
             # Al pasar un disco vacío a GPT, Windows añade una partición reservada; el disco empezó sin ninguna.\n\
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
            eprintln!("¡NO SE PUDO RESTAURAR EL ESTILO {} del disco {}!: {e}", self.style, self.disk);
        }
    }
}

type Layout = [(u64, u64, &'static str, &'static str, u32, Option<char>)];

/// Un plan con las particiones colocadas a mano: (inicio, tamaño, formato, etiqueta, clúster, letra).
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
    assert!(plan.issues().is_empty(), "plan de prueba no válido: {:?}", plan.issues());
    plan
}

#[test]
#[ignore = "escribe en un disco real: ver la documentación de este módulo"]
fn real_disk_create_format_and_cleanup() {
    let number: u32 = var("PM_REAL_DISK").parse().expect("PM_REAL_DISK debe ser un número");
    let (name, serial) = (var("PM_REAL_DISK_NAME"), var("PM_REAL_DISK_SERIAL"));

    // ---- Condiciones de partida: se aborta antes de tocar nada si algo no cuadra.
    let (scan0, disk0) = fresh(number);
    assert!(scan0.elevated, "hacen falta permisos de administrador");
    assert_eq!((disk0.name.as_str(), disk0.serial.as_str()), (name.as_str(), serial.as_str()), "no es el disco esperado");
    assert!(!disk0.is_system && !disk0.offline && !disk0.read_only, "el disco no es apto");
    assert!(disk0.items.iter().all(|i| i.kind == Kind::Unallocated), "el disco tiene que estar vacío");
    let original_style = disk0.style.clone();
    let others = snapshot(&scan0, number);
    println!("Disco {number}: {} ({}), {} bytes, estilo {original_style}, vacío", disk0.name, disk0.bus, disk0.size);

    // Se declara antes que nada para que se ejecute el último al salir.
    let _restore = RestoreStyle { disk: number, serial: serial.clone(), style: original_style.clone() };

    // ---- Fase 1: tres particiones con huecos, con tres formatos distintos y una sin letra.
    println!("\n== Fase 1: crear tres particiones ==");
    let area = plan::find_area(&disk0, None).expect("no hay hueco");
    let letters = ops::free_letters(&scan0, &[]);
    let layout: &Layout = &[
        (0, 2 * GIB, "NTFS", "PMT-NTFS", 4096, Some(letters[0])),
        (3 * GIB, GIB, "FAT32", "PMT-FAT32", 0, Some(letters[1])),
        (4 * GIB + 512 * MIB, 512 * MIB, "exFAT", "PMT-EXFAT", 0, None),
    ];
    let spec = plan_with(&area, &scan0, Style::of_disk(&original_style), layout)
        .to_spec(&area, &disk0)
        .expect("el plan no se convierte en operación");
    let op = QueuedOp::create(number, spec.clone());
    ops::check_queue(&[], &op).expect("cola");
    ops::verify(&scan0, &op).expect("la comprobación previa rechazó el plan");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("falló la creación");
    let (scan1, disk1) = fresh(number);
    show(&disk1);
    assert_eq!(disk1.style, original_style, "el estilo de la tabla no debía cambiar");
    ops::check_created(&scan1, number, &spec).expect("lo creado no coincide con lo pedido");
    assert_eq!(snapshot(&scan1, number), others, "otros discos cambiaron");
    println!(
        "Letra que quedó en la partición pedida sin letra: {:?}",
        item_at(&disk1, spec.volumes[2].offset).letter
    );

    // ---- Fase 2: las operaciones de siempre, sobre las particiones nuevas.
    println!("\n== Fase 2: etiqueta, letra y formato sobre lo creado ==");
    let queued = |it: &Item, kind: OpKind| QueuedOp {
        disk: number,
        part: it.number.expect("partición sin número"),
        size: it.size,
        letter: it.letter.expect("partición sin letra"),
        kind,
    };
    let (first, second) = (spec.volumes[0].offset, spec.volumes[1].offset);

    let op = queued(item_at(&disk1, first), OpKind::Label { label: "PMT-RENAMED".into() });
    println!("{}", op.describe());
    ops::verify(&scan1, &op).expect("etiqueta: comprobación previa");
    ops::execute(&op, false).expect("etiqueta");
    let (scan2, disk2) = fresh(number);
    assert_eq!(item_at(&disk2, first).label, "PMT-RENAMED");

    let new = ops::free_letters(&scan2, &[]).into_iter().find(|c| !spec.volumes.iter().any(|v| v.letter == Some(*c))).unwrap();
    let op = queued(item_at(&disk2, second), OpKind::Letter { new });
    println!("{}", op.describe());
    ops::verify(&scan2, &op).expect("letra: comprobación previa");
    ops::execute(&op, false).expect("letra");
    let (scan3, disk3) = fresh(number);
    assert_eq!(item_at(&disk3, second).letter, Some(new));

    // exFAT guarda 11 caracteres como máximo: con 12 Windows formatea y deja la etiqueta vacía sin
    // avisar (así falló la primera ejecución), de modo que la comprobación previa debe rechazarlo.
    let too_long = OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMAT".into() };
    assert!(
        ops::verify(&scan3, &queued(item_at(&disk3, first), too_long)).is_err(),
        "una etiqueta de 12 caracteres en exFAT debe rechazarse antes de tocar el disco"
    );
    let op = queued(item_at(&disk3, first), OpKind::Format { fs: "exFAT".into(), label: "PMT-REFORMA".into() });
    println!("{}", op.describe());
    ops::verify(&scan3, &op).expect("formato: comprobación previa");
    ops::execute(&op, false).expect("formato (incluye la comprobación posterior)");
    let (_, disk4) = fresh(number);
    show(&disk4);
    let formatted = item_at(&disk4, first);
    assert_eq!((formatted.fs.as_str(), formatted.label.as_str()), ("exFAT", "PMT-REFORMA"));

    // ---- Limpieza de la fase 1.
    println!("\n== Limpieza ==");
    cleanup.run().expect("no se pudieron borrar las particiones de prueba");
    let (scan5, disk5) = fresh(number);
    assert!(disk5.items.iter().all(|i| i.kind == Kind::Unallocated), "quedaron particiones de prueba");
    assert_eq!(disk5.style, original_style);
    assert_eq!(snapshot(&scan5, number), others);

    // ---- Fase 3: el disco vacío cambia a MBR al crear (y luego se devuelve a su estilo).
    println!("\n== Fase 3: crear sobre un disco vacío cambiando su tabla a MBR ==");
    let area = plan::find_area(&disk5, None).expect("no hay hueco");
    let layout: &Layout = &[
        (0, GIB, "NTFS", "PMT-MBR1", 0, Some(ops::free_letters(&scan5, &[])[0])),
        (2 * GIB, 512 * MIB, "FAT32", "PMT-MBR2", 0, Some(ops::free_letters(&scan5, &[])[1])),
    ];
    let spec = plan_with(&area, &scan5, Style::Mbr, layout).to_spec(&area, &disk5).expect("plan MBR");
    let op = QueuedOp::create(number, spec.clone());
    ops::verify(&scan5, &op).expect("la comprobación previa rechazó el plan MBR");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("falló la creación en MBR");
    let (scan6, disk6) = fresh(number);
    show(&disk6);
    assert_eq!(disk6.style, "MBR");
    ops::check_created(&scan6, number, &spec).expect("lo creado en MBR no coincide con lo pedido");
    for v in &spec.volumes {
        assert_eq!(item_at(&disk6, v.offset).kind, Kind::Primary);
    }
    assert_eq!(snapshot(&scan6, number), others);

    println!("\n== Limpieza de la fase 3 ==");
    cleanup.run().expect("no se pudieron borrar las particiones de prueba (MBR)");
    let (scan7, disk7) = fresh(number);
    assert!(disk7.items.iter().all(|i| i.kind == Kind::Unallocated), "quedaron particiones de prueba");
    assert_eq!(disk7.style, "MBR", "el disco debía seguir en MBR");

    // ---- Fase 4: el disco vacío, ahora en MBR, vuelve a GPT al crear. Windows añade entonces una
    // partición reservada de 16 MiB, así que el plan tiene que empezar después de ella.
    println!("\n== Fase 4: crear sobre un disco vacío MBR cambiando su tabla a GPT ==");
    let area = plan::find_area(&disk7, None).expect("no hay hueco");
    assert_eq!(area.offset, plan::GPT_RESERVED, "un disco vacío que no es GPT deja libres los primeros 16 MiB");
    let layout: &Layout = &[(0, GIB, "NTFS", "PMT-GPT1", 0, Some(ops::free_letters(&scan7, &[])[0]))];
    let spec = plan_with(&area, &scan7, Style::Gpt, layout).to_spec(&area, &disk7).expect("plan GPT");
    let op = QueuedOp::create(number, spec.clone());
    ops::verify(&scan7, &op).expect("la comprobación previa rechazó el plan GPT");
    let mut cleanup = Cleanup { disk: number, serial: serial.clone(), offsets: spec.volumes.iter().map(|v| v.offset).collect() };

    println!("{}", op.describe());
    ops::execute(&op, false).expect("falló la creación en GPT");
    let (scan8, disk8) = fresh(number);
    show(&disk8);
    assert_eq!(disk8.style, "GPT");
    ops::check_created(&scan8, number, &spec).expect("lo creado en GPT no coincide con lo pedido");
    assert_eq!(snapshot(&scan8, number), others);

    println!("\n== Limpieza final ==");
    cleanup.run().expect("no se pudieron borrar las particiones de prueba (GPT)");
    _restore.run().expect("no se pudo devolver el disco a su estado original");
    let (scan9, disk9) = fresh(number);
    show(&disk9);
    assert!(disk9.items.iter().all(|i| i.kind == Kind::Unallocated), "quedaron particiones (de prueba o reservadas)");
    assert_eq!(disk9.style, original_style, "el disco no volvió a su estilo original");
    assert_eq!(snapshot(&scan9, number), others, "otros discos cambiaron");
    println!("\nTodo correcto: el disco {number} queda vacío y con estilo {original_style}, como estaba.");
}
