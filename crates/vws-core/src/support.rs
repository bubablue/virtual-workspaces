use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vws_index::HashKind;

use crate::{Error, Result};

pub struct Lock {
    _file: File,
}

impl Lock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(Error::io(format!("creating {}", parent.display())))?;
        }
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(Error::io(format!("opening lock {}", path.display())))?;
        file.lock().map_err(Error::io(format!("locking {}", path.display())))?;
        Ok(Self { _file: file })
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

pub fn new_id() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    let seed = format!("{nanos}:{}:{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    short_hash(seed.as_bytes())
}

pub fn short_hash(data: &[u8]) -> String {
    vws_index::hex(&HashKind::Sha256.digest(data))[..12].to_string()
}

pub fn wait_until_after(seconds: u32) {
    loop {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        if now.as_secs() > seconds as u64 {
            return;
        }
        let remaining = Duration::from_secs(seconds as u64 + 1).saturating_sub(now);
        thread::sleep(remaining.max(Duration::from_millis(5)));
    }
}

pub fn parallel_map<T, R, F>(items: &[T], work: F) -> Result<Vec<R>>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Result<R> + Sync,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let threads = vws_storage::default_threads();
    let chunk = items.len().div_ceil(threads).max(512);
    thread::scope(|scope| {
        let handles: Vec<_> = items.chunks(chunk).map(|slice| scope.spawn(|| slice.iter().map(&work).collect::<Result<Vec<R>>>())).collect();
        let mut results = Vec::with_capacity(items.len());
        for handle in handles {
            results.extend(handle.join().map_err(|_| Error::State("a worker thread panicked".into()))??);
        }
        Ok(results)
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Phase {
    pub name: String,
    pub ms: u64,
}

pub struct Timer {
    started: Instant,
    last: Instant,
    pub phases: Vec<Phase>,
}

impl Timer {
    pub fn start() -> Self {
        let now = Instant::now();
        Self { started: now, last: now, phases: Vec::new() }
    }

    pub fn mark(&mut self, name: &str) {
        let now = Instant::now();
        let phase = Phase { name: name.to_string(), ms: now.duration_since(self.last).as_millis() as u64 };
        PROGRESS.with(|sink| {
            if let Some(sink) = sink.borrow().as_ref() {
                sink(&phase);
            }
        });
        self.phases.push(phase);
        self.last = now;
    }

    pub fn total_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

pub fn absolute_destination(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map_err(Error::io("reading the current directory"))?.join(path) };
    let name = absolute.file_name().ok_or_else(|| Error::Invalid(format!("{} has no folder name", absolute.display())))?.to_owned();
    let parent = absolute.parent().ok_or_else(|| Error::Invalid(format!("{} has no parent folder", absolute.display())))?;
    fs::create_dir_all(parent).map_err(Error::io(format!("creating {}", parent.display())))?;
    let parent = parent.canonicalize().map_err(Error::io(format!("resolving {}", parent.display())))?;
    Ok(parent.join(name))
}

pub fn slug(text: &str) -> String {
    let slug: String = text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' { c } else { '-' }).collect();
    slug.trim_matches('-').to_string()
}

type ProgressSink = Box<dyn Fn(&Phase)>;

thread_local! {
    static PROGRESS: RefCell<Option<ProgressSink>> = const { RefCell::new(None) };
    static REQUEST_ENV: RefCell<Option<BTreeMap<String, String>>> = const { RefCell::new(None) };
}

struct Restore<T: 'static> {
    slot: &'static std::thread::LocalKey<RefCell<Option<T>>>,
    previous: Option<T>,
}

impl<T: 'static> Drop for Restore<T> {
    fn drop(&mut self) {
        let previous = self.previous.take();
        self.slot.with(|slot| *slot.borrow_mut() = previous);
    }
}

pub fn with_progress<T>(sink: impl Fn(&Phase) + 'static, work: impl FnOnce() -> T) -> T {
    let previous = PROGRESS.with(|slot| slot.borrow_mut().replace(Box::new(sink)));
    let _restore = Restore { slot: &PROGRESS, previous };
    work()
}

pub fn with_environment<T>(environment: BTreeMap<String, String>, work: impl FnOnce() -> T) -> T {
    let previous = REQUEST_ENV.with(|slot| slot.borrow_mut().replace(environment));
    let _restore = Restore { slot: &REQUEST_ENV, previous };
    work()
}

pub(crate) fn request_environment() -> Option<BTreeMap<String, String>> {
    REQUEST_ENV.with(|slot| slot.borrow().clone())
}
