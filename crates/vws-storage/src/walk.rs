use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::thread;

use crate::StorageError;

struct Queue {
    pending: Vec<PathBuf>,
    active: usize,
    failure: Option<StorageError>,
}

pub fn default_threads() -> usize {
    thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16)
}

pub fn walk<F>(root: &Path, threads: usize, visit: F) -> Result<(), StorageError>
where
    F: Fn(&Path, &Metadata) -> Result<bool, StorageError> + Sync,
{
    let queue = Mutex::new(Queue { pending: vec![PathBuf::new()], active: 0, failure: None });
    let signal = Condvar::new();
    thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| worker(root, &queue, &signal, &visit));
        }
    });
    let state = queue.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
    match state.failure {
        Some(failure) => Err(failure),
        None => Ok(()),
    }
}

fn worker<F>(root: &Path, queue: &Mutex<Queue>, signal: &Condvar, visit: &F)
where
    F: Fn(&Path, &Metadata) -> Result<bool, StorageError> + Sync,
{
    loop {
        let relative = {
            let mut state = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while state.pending.is_empty() && state.active > 0 && state.failure.is_none() {
                state = signal.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if state.failure.is_some() || (state.pending.is_empty() && state.active == 0) {
                signal.notify_all();
                return;
            }
            state.active += 1;
            state.pending.pop().unwrap_or_default()
        };
        let outcome = read_directory(root, &relative, visit);
        let mut state = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active -= 1;
        match outcome {
            Ok(children) => state.pending.extend(children),
            Err(failure) => {
                if state.failure.is_none() {
                    state.failure = Some(failure);
                }
            }
        }
        signal.notify_all();
    }
}

fn read_directory<F>(root: &Path, relative: &Path, visit: &F) -> Result<Vec<PathBuf>, StorageError>
where
    F: Fn(&Path, &Metadata) -> Result<bool, StorageError> + Sync,
{
    let directory = root.join(relative);
    let entries = fs::read_dir(&directory).map_err(|cause| StorageError::io(&directory, cause))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|cause| StorageError::io(&directory, cause))?;
        let child = relative.join(entry.file_name());
        let metadata = entry.metadata().map_err(|cause| StorageError::io(root.join(&child), cause))?;
        if visit(&child, &metadata)? && metadata.is_dir() {
            children.push(child);
        }
    }
    Ok(children)
}

pub(crate) fn not_found_is_none(result: io::Result<Metadata>) -> io::Result<Option<Metadata>> {
    match result {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
