//! Per-folder photo sizes, kept beside Arke's other roaming folder state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};

use serde::{Deserialize, Serialize};

const FILE_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SizesError {
    #[error("couldn't read photo sizes from {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("couldn't parse photo sizes from {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("photo sizes file {path} has unsupported version {version}")]
    Version { path: PathBuf, version: u32 },
    #[error("couldn't encode photo sizes: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("couldn't write photo sizes to {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[derive(Default, Deserialize, Serialize)]
struct SizesFile {
    version: u32,
    #[serde(default)]
    folders: HashMap<String, HashMap<String, f32>>,
}

struct SaveRequest {
    revision: u64,
    path: PathBuf,
    folder: PathBuf,
    sizes: HashMap<String, f32>,
}

type FolderSizeKey = (PathBuf, String);
type FolderSizeMap = HashMap<String, f32>;

struct PendingSizes {
    revision: u64,
    sizes: FolderSizeMap,
}

static FILE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static CACHE: LazyLock<parking_lot::RwLock<HashMap<FolderSizeKey, PendingSizes>>> =
    LazyLock::new(|| parking_lot::RwLock::new(HashMap::new()));
static SAVE_QUEUE: OnceLock<flume::Sender<SaveRequest>> = OnceLock::new();
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn default_path() -> Option<PathBuf> {
    crate::platform::paths::roaming_file("photo_sizes.json")
}

pub(crate) fn load(path: &Path, folder: &Path) -> Result<HashMap<String, f32>, SizesError> {
    let key = (path.to_path_buf(), crate::folder_views::folder_key(folder));
    if let Some(pending) = CACHE.read().get(&key) {
        return Ok(pending.sizes.clone());
    }
    let _guard = FILE_LOCK.lock();
    if let Some(pending) = CACHE.read().get(&key) {
        return Ok(pending.sizes.clone());
    }
    let file = read(path)?;
    Ok(file
        .folders
        .get(&key.1)
        .map_or_else(HashMap::new, valid_sizes))
}

/// Queue one folder's updated sizes for the background writer.
pub(crate) fn save_async(path: PathBuf, folder: PathBuf, sizes: HashMap<String, f32>) {
    let sizes = valid_sizes(&sizes);
    let revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
    let key = (path.clone(), crate::folder_views::folder_key(&folder));
    CACHE.write().insert(
        key.clone(),
        PendingSizes {
            revision,
            sizes: sizes.clone(),
        },
    );
    let queue = SAVE_QUEUE.get_or_init(|| {
        let (sender, receiver) = flume::unbounded::<SaveRequest>();
        crate::explorer::spawn_thread("photo-sizes-save", move || {
            while let Ok(request) = receiver.recv() {
                let result = save(&request.path, &request.folder, &request.sizes);
                clear_pending(
                    &(
                        request.path.clone(),
                        crate::folder_views::folder_key(&request.folder),
                    ),
                    request.revision,
                );
                if let Err(error) = result {
                    log::warn!("{error}");
                }
            }
        });
        sender
    });
    if queue
        .send(SaveRequest {
            revision,
            path,
            folder,
            sizes,
        })
        .is_err()
    {
        clear_pending(&key, revision);
        log::warn!("couldn't queue photo sizes for saving");
    }
}

fn clear_pending(key: &FolderSizeKey, revision: u64) {
    let mut cache = CACHE.write();
    if cache
        .get(key)
        .is_some_and(|pending| pending.revision == revision)
    {
        cache.remove(key);
    }
}

fn save(path: &Path, folder: &Path, sizes: &HashMap<String, f32>) -> Result<(), SizesError> {
    let _guard = FILE_LOCK.lock();
    let mut file = read(path)?;
    let key = crate::folder_views::folder_key(folder);
    let sizes = valid_sizes(sizes);
    if sizes.is_empty() {
        file.folders.remove(&key);
    } else {
        file.folders.insert(key, sizes);
    }
    file.version = FILE_VERSION;

    let write_err = |source| SizesError::Write {
        path: path.to_path_buf(),
        source,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(write_err)?;
    }
    let bytes = serde_json::to_vec_pretty(&file)?;
    let tmp = path.with_extension("json.tmp");
    arke_core::fs::replace_file(path, &tmp, bytes).map_err(write_err)?;
    Ok(())
}

fn read(path: &Path) -> Result<SizesFile, SizesError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SizesFile {
                version: FILE_VERSION,
                folders: HashMap::new(),
            });
        }
        Err(source) => {
            return Err(SizesError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let file: SizesFile = serde_json::from_slice(&bytes).map_err(|source| SizesError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    if file.version != FILE_VERSION {
        return Err(SizesError::Version {
            path: path.to_path_buf(),
            version: file.version,
        });
    }
    Ok(file)
}

fn valid_sizes(sizes: &HashMap<String, f32>) -> HashMap<String, f32> {
    sizes
        .iter()
        .filter(|(_, size)| {
            let size = **size;
            size.is_finite() && (0.5..=3.).contains(&size) && (size - 1.).abs() > 0.001
        })
        .map(|(name, size)| (name.clone(), *size))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_saved_per_folder_and_reset_without_losing_other_folders() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("photo_sizes.json");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let sizes = HashMap::from([("one.jpg".to_owned(), 1.75)]);

        save(&path, &first, &sizes).unwrap();
        save(
            &path,
            &second,
            &HashMap::from([("two.jpg".to_owned(), 0.75)]),
        )
        .unwrap();
        assert_eq!(load(&path, &first).unwrap(), sizes);
        assert_eq!(
            load(&path, &second).unwrap(),
            HashMap::from([("two.jpg".to_owned(), 0.75)])
        );

        save(&path, &first, &HashMap::new()).unwrap();
        assert!(load(&path, &first).unwrap().is_empty());
        assert_eq!(
            load(&path, &second).unwrap(),
            HashMap::from([("two.jpg".to_owned(), 0.75)])
        );
    }
}
