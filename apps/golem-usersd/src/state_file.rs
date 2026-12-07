use std::fs;
use std::io::Write;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::Serialize;

pub(crate) fn read_json_or_default<T: DeserializeOwned + Default>(
    path: &Path,
) -> Result<T, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub(crate) fn write_json_atomically<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    write_json_durably(path, value, &sync_directory)
}

fn sync_directory(directory: &Path) -> std::io::Result<()> {
    fs::File::open(directory)?.sync_all()
}

fn write_json_durably<T: Serialize>(
    path: &Path,
    value: &T,
    sync_directory: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let failure = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| failure(&e))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| failure(&e))?;
    let temporary = path.with_extension("json.tmp");
    let mut file = fs::File::create(&temporary).map_err(|e| failure(&e))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| failure(&e))?;
    fs::rename(&temporary, path).map_err(|e| failure(&e))?;
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    sync_directory(directory).map_err(|e| failure(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn the_directory_is_synced_after_the_rename() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ids.json");
        let synced = RefCell::new(Vec::new());
        let record = |directory: &Path| {
            let renamed = fs::read_to_string(&path).unwrap();
            synced.borrow_mut().push((directory.to_path_buf(), renamed));
            Ok(())
        };

        write_json_durably(&path, &vec![2000_u32], &record).unwrap();

        let synced = synced.into_inner();
        assert_eq!(synced.len(), 1);
        assert_eq!(synced[0].0, root.path());
        assert_eq!(
            serde_json::from_str::<Vec<u32>>(&synced[0].1).unwrap(),
            vec![2000]
        );
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn a_failed_directory_sync_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("managed.json");
        let refuse = |_: &Path| Err(std::io::Error::other("refused"));

        let error = write_json_durably(&path, &0_u32, &refuse).unwrap_err();

        assert!(error.contains("refused"), "{error}");
    }

    #[test]
    fn a_real_write_syncs_and_reads_back() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state").join("ids.json");

        write_json_atomically(&path, &vec![2001_u32]).unwrap();

        assert_eq!(read_json_or_default::<Vec<u32>>(&path).unwrap(), vec![2001]);
    }
}
