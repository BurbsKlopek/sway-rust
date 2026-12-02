use crate::bridge;
use crate::models::PersistedState;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

const MAX_STATE_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn state_path() -> PathBuf {
    let dir = PathBuf::from(bridge::get_files_dir());
    let _ = fs::create_dir_all(&dir);
    dir.join("sway_rust_state.json")
}

pub fn load_state_from(path: &Path) -> PersistedState {
    let Ok(f) = File::open(path) else {
        return PersistedState::default();
    };
    let mut raw = Vec::new();
    if f.take(MAX_STATE_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .is_err()
        || raw.len() as u64 > MAX_STATE_FILE_BYTES
    {
        return PersistedState::default();
    }
    serde_json::from_slice(&raw).unwrap_or_default()
}

pub fn save_state_to(path: &Path, state: &PersistedState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = File::create(&tmp)?;
        f.write_all(&json)?;
        let _ = f.sync_data();
    }
    fs::rename(&tmp, path)
}

pub fn load_state() -> PersistedState {
    load_state_from(&state_path())
}

/// Coalescing background state persister so disk I/O never stalls the 60/120fps render loop.
pub struct StatePersister {
    shared: Arc<(Mutex<Option<PersistedState>>, Condvar)>,
}

impl StatePersister {
    pub fn new() -> Self {
        let shared: Arc<(Mutex<Option<PersistedState>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let bg = Arc::clone(&shared);
        let path = state_path();

        std::thread::Builder::new()
            .name("sway-persist".into())
            .spawn(move || {
                let (lock, cvar) = &*bg;
                loop {
                    let next = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.is_none() {
                            match cvar.wait(guard) {
                                Ok(g) => guard = g,
                                Err(_) => return,
                            }
                        }
                        guard.take()
                    };
                    if let Some(snapshot) = next {
                        if let Err(e) = save_state_to(&path, &snapshot) {
                            log::warn!("Failed to persist state: {e}");
                        }
                    }
                }
            })
            .ok();

        Self { shared }
    }

    pub fn save_async(&self, state: &PersistedState) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(state.clone());
            cvar.notify_one();
        }
    }
}

impl Default for StatePersister {
    fn default() -> Self {
        Self::new()
    }
}
