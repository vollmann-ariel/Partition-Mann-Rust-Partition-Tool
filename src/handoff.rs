//! Hands the queue of pending operations from the window that is about to close to the one that opens as
//! administrator ("Reiniciar como administrador").
//!
//! Windows does not pass environment variables to an elevated process and the two windows never run at the
//! same time, so the queue travels in a file: the old window writes it, starts the new one with
//! `--cola <file>` and closes; the new one reads the file, deletes it and puts the operations back in its task
//! list. Nothing is applied by itself: the operations go through the same checks as any other (against the
//! disks as they are by then) and the user still has to press "Aplicar" and type the confirmation word.
//!
//! The file lives in the user's temp folder, under a name nobody can guess, and anything that is not one of
//! ours is refused: the new window is elevated, so it must not read or delete whatever path it is handed, nor
//! trust a file that has been lying around.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ops::QueuedOp;

/// Command-line argument that carries the path of the file.
pub const ARG: &str = "--cola";
const PREFIX: &str = "partition-mann-cola-";
const SUFFIX: &str = ".json";
const VERSION: u32 = 1;
/// A UAC prompt can wait a while, but a file older than this is not the one that was just written.
const MAX_AGE_SECS: u64 = 600;
const MAX_BYTES: u64 = 1 << 20;
const MAX_OPS: usize = 500;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// 128 bits for the file name, mixed from the process's random hash keys, the clock and the process id.
fn token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    (0..2u8)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(nanos);
            h.write_u32(std::process::id());
            h.write_u8(i);
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// The path that follows `--cola` in the arguments of the process, if any.
pub fn path_from_args(args: &[String]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a == ARG)?;
    args.get(at + 1).filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// Writes the queue to a new file in the temp folder and returns its path.
pub fn save(ops: &[QueuedOp]) -> Result<PathBuf, String> {
    save_in(&std::env::temp_dir(), ops, now_secs())
}

fn save_in(dir: &Path, ops: &[QueuedOp], created: u64) -> Result<PathBuf, String> {
    let json = serde_json::to_string(&serde_json::json!({ "version": VERSION, "created": created, "ops": ops }))
        .map_err(|e| format!("No se pudo guardar la cola de operaciones: {e}"))?;
    let path = dir.join(format!("{PREFIX}{}{SUFFIX}", token()));
    // `create_new`: never writes over (or through a link to) something that is already there.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("No se pudo guardar la cola de operaciones: {e}"))?;
    if let Err(e) = file.write_all(json.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(format!("No se pudo guardar la cola de operaciones: {e}"));
    }
    Ok(path)
}

/// Deletes the file, e.g. when the new window could not be started.
pub fn discard(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Reads the queue from the file the previous window left, and deletes the file whatever the outcome.
pub fn load(path: &Path) -> Result<Vec<QueuedOp>, String> {
    load_from(path, &std::env::temp_dir(), now_secs())
}

fn load_from(path: &Path, dir: &Path, now: u64) -> Result<Vec<QueuedOp>, String> {
    // Before touching it at all: only a file of ours, directly inside the temp folder.
    check_location(path, dir)?;
    let result = read(path, now);
    let _ = fs::remove_file(path);
    result.map_err(|why| format!("No se pudo recuperar la cola de operaciones de la ventana anterior: {why}"))
}

fn check_location(path: &Path, dir: &Path) -> Result<(), String> {
    let refuse = || "No se pudo recuperar la cola de operaciones: el archivo no es el que guarda esta aplicación.".to_string();
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(refuse)?;
    if !(name.starts_with(PREFIX) && name.ends_with(SUFFIX)) {
        return Err(refuse());
    }
    let parent = path.parent().and_then(|p| fs::canonicalize(p).ok()).ok_or_else(refuse)?;
    if Some(parent) != fs::canonicalize(dir).ok() {
        return Err(refuse());
    }
    // `symlink_metadata`: a link is not a file of ours even if it points at one.
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(refuse());
    }
    Ok(())
}

fn read(path: &Path, now: u64) -> Result<Vec<QueuedOp>, String> {
    let len = fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_BYTES {
        return Err("el archivo es demasiado grande".into());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if value["version"].as_u64() != Some(u64::from(VERSION)) {
        return Err("el archivo es de otra versión".into());
    }
    let created = value["created"].as_u64().ok_or("el archivo no tiene fecha")?;
    if created > now + 60 || now.saturating_sub(created) > MAX_AGE_SECS {
        return Err("el archivo es demasiado antiguo".into());
    }
    let ops: Vec<QueuedOp> = serde_json::from_value(value["ops"].clone()).map_err(|e| e.to_string())?;
    if ops.len() > MAX_OPS {
        return Err("hay demasiadas operaciones".into());
    }
    Ok(ops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::Kind;
    use crate::ops::{CreateSpec, DiskId, NewVolume, OpKind, Target};
    use crate::plan::{Style, GIB, MIB};

    fn id() -> DiskId {
        DiskId { name: "Disco \"de\" prueba".into(), serial: "SN 1".into(), size: 100 * GIB }
    }

    fn target(offset: u64, size: u64, letter: Option<char>, kind: Kind) -> Target {
        Target { offset, size, letter, kind, title: "F: Año(NTFS)".into() }
    }

    /// One operation of every kind, with the awkward values that have to survive the trip.
    fn queue() -> Vec<QueuedOp> {
        let spec = CreateSpec {
            disk_style: "RAW".into(),
            style: Style::Gpt,
            gap_offset: MIB,
            gap_size: 50 * GIB,
            volumes: vec![
                NewVolume { offset: 16 * MIB, size: 5 * GIB, letter: Some('H'), label: "Año \"2024\"".into(), fs: "NTFS".into(), cluster: 4096 },
                NewVolume { offset: 16 * MIB + 5 * GIB, size: GIB, letter: None, label: String::new(), fs: "exFAT".into(), cluster: 0 },
            ],
        };
        let on = |t: Target, kind: OpKind| QueuedOp { disk: 1, id: id(), target: t, kind };
        vec![
            on(target(MIB, 10 * GIB, Some('F'), Kind::Data), OpKind::Format { fs: "NTFS".into(), label: "Fotos ñ".into() }),
            on(target(MIB, 10 * GIB, Some('F'), Kind::Data), OpKind::Label { label: "Otra".into() }),
            on(target(MIB, 10 * GIB, Some('F'), Kind::Data), OpKind::Letter { new: 'K' }),
            on(target(20 * GIB, GIB, None, Kind::Logical), OpKind::Delete),
            on(target(MIB, 50 * GIB, None, Kind::Unallocated), OpKind::Create(spec)),
            on(target(0, 100 * GIB, None, Kind::Unallocated), OpKind::SetStyle { from: Style::Mbr, to: Style::Gpt }),
        ]
    }

    /// A scratch folder of its own, so that the tests neither depend on nor disturb the real temp folder.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pm-handoff-test-{name}-{}", token()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_queue_comes_back_exactly_as_it_left() {
        let dir = scratch("roundtrip");
        let ops = queue();
        let path = save_in(&dir, &ops, 1_000).unwrap();
        assert_eq!(load_from(&path, &dir, 1_005).unwrap(), ops);
        assert!(!path.exists(), "the file is deleted once it has been read");
        // An empty queue is fine too.
        let path = save_in(&dir, &[], 1_000).unwrap();
        assert_eq!(load_from(&path, &dir, 1_000).unwrap(), Vec::new());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_file_gets_its_own_name_inside_the_folder_and_is_never_overwritten() {
        let dir = scratch("names");
        let a = save_in(&dir, &queue(), 1).unwrap();
        let b = save_in(&dir, &queue(), 1).unwrap();
        assert_ne!(a, b);
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with(PREFIX) && name.ends_with(SUFFIX), "{name}");
            assert_eq!(name.len(), PREFIX.len() + 32 + SUFFIX.len(), "128 bits of token: {name}");
            assert_eq!(p.parent().unwrap(), dir);
        }
        // `create_new` refuses a name that already exists.
        assert!(OpenOptions::new().write(true).create_new(true).open(&a).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_future_or_foreign_file_is_refused_and_still_deleted() {
        let dir = scratch("refused");
        let write = |json: &str| {
            let path = dir.join(format!("{PREFIX}{}{SUFFIX}", token()));
            fs::write(&path, json).unwrap();
            path
        };
        let valid_ops = serde_json::to_string(&queue()).unwrap();
        let cases = [
            ("too old", format!(r#"{{"version":1,"created":1000,"ops":{valid_ops}}}"#), 1_000 + MAX_AGE_SECS + 1),
            ("from the future", format!(r#"{{"version":1,"created":5000,"ops":{valid_ops}}}"#), 1_000),
            ("another version", format!(r#"{{"version":2,"created":1000,"ops":{valid_ops}}}"#), 1_000),
            ("no date", format!(r#"{{"version":1,"ops":{valid_ops}}}"#), 1_000),
            ("not json", "esto no es json".to_string(), 1_000),
            ("unknown operation", r#"{"version":1,"created":1000,"ops":[{"disk":1}]}"#.to_string(), 1_000),
            ("too many", format!(r#"{{"version":1,"created":1000,"ops":[{}]}}"#, vec![serde_json::to_string(&queue()[3]).unwrap(); MAX_OPS + 1].join(",")), 1_000),
        ];
        for (what, json, now) in cases {
            let path = write(&json);
            let err = load_from(&path, &dir, now).unwrap_err();
            assert!(err.contains("No se pudo recuperar"), "{what}: {err}");
            assert!(!path.exists(), "{what}: the file must be deleted anyway");
        }
        // Just inside the limits it is accepted.
        let path = write(&format!(r#"{{"version":1,"created":1000,"ops":{valid_ops}}}"#));
        assert!(load_from(&path, &dir, 1_000 + MAX_AGE_SECS).is_ok());
        let path = write(&format!(r#"{{"version":1,"created":1060,"ops":{valid_ops}}}"#));
        assert!(load_from(&path, &dir, 1_000).is_ok(), "a clock that is a little behind is tolerated");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_is_not_ours_is_neither_read_nor_deleted() {
        let dir = scratch("foreign");
        let other = scratch("elsewhere");
        let json = format!(r#"{{"version":1,"created":1000,"ops":{}}}"#, serde_json::to_string(&queue()).unwrap());
        // Right name, wrong folder.
        let outside = other.join(format!("{PREFIX}{}{SUFFIX}", token()));
        fs::write(&outside, &json).unwrap();
        assert!(load_from(&outside, &dir, 1_000).unwrap_err().contains("no es el que guarda"));
        assert!(outside.exists());
        // Right folder, wrong name (this is what stops "--cola C:\Windows\something.json").
        for name in ["queue.json", "partition-mann-cola-1.txt", "otro-partition-mann-cola-1.json"] {
            let path = dir.join(name);
            fs::write(&path, &json).unwrap();
            assert!(load_from(&path, &dir, 1_000).is_err(), "{name}");
            assert!(path.exists(), "{name} must be left alone");
        }
        // A folder with the right name is not a file either, and neither is something that does not exist.
        let folder = dir.join(format!("{PREFIX}carpeta{SUFFIX}"));
        fs::create_dir(&folder).unwrap();
        assert!(load_from(&folder, &dir, 1_000).is_err());
        assert!(folder.exists());
        assert!(load_from(&dir.join(format!("{PREFIX}nada{SUFFIX}")), &dir, 1_000).is_err());
        // A path that climbs out of the folder with ".." is the same as one outside it.
        let sneaky = dir.join("..").join(other.file_name().unwrap()).join(outside.file_name().unwrap());
        assert!(load_from(&sneaky, &dir, 1_000).is_err());
        assert!(outside.exists());
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn a_file_bigger_than_any_real_queue_is_refused() {
        let dir = scratch("big");
        let path = dir.join(format!("{PREFIX}{}{SUFFIX}", token()));
        fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(load_from(&path, &dir, 1_000).unwrap_err().contains("demasiado grande"));
        assert!(!path.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_path_is_taken_from_the_argument_that_follows_the_flag() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(path_from_args(&args(&["app.exe", "--cola", r"C:\a b\c.json"])), Some(PathBuf::from(r"C:\a b\c.json")));
        assert_eq!(path_from_args(&args(&["app.exe", "--simulate", "--cola", "x.json"])), Some(PathBuf::from("x.json")));
        assert_eq!(path_from_args(&args(&["app.exe", "--simulate"])), None);
        assert_eq!(path_from_args(&args(&["app.exe", "--cola"])), None);
        assert_eq!(path_from_args(&args(&["app.exe", "--cola", ""])), None);
    }

    #[test]
    fn the_public_pair_works_through_the_real_temp_folder() {
        let ops = queue();
        let path = save(&ops).unwrap();
        assert_eq!(path.parent().map(|p| fs::canonicalize(p).unwrap()), Some(fs::canonicalize(std::env::temp_dir()).unwrap()));
        assert_eq!(load(&path).unwrap(), ops);
        assert!(!path.exists());
        // Discarding is what the old window does when the new one did not start.
        let path = save(&ops).unwrap();
        discard(&path);
        assert!(!path.exists());
        discard(&path); // and it does not complain about a file that is already gone
    }
}
