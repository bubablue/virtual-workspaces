use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Instant;

use crate::recovery::remove_tree;

static QUEUE: OnceLock<Sender<PathBuf>> = OnceLock::new();

fn low_priority_rm(path: &Path) -> Command {
    let mut command = if Path::new("/usr/sbin/taskpolicy").exists() {
        let mut command = Command::new("/usr/sbin/taskpolicy");
        command.arg("-b").arg("/bin/rm");
        command
    } else if Path::new("/usr/bin/ionice").exists() {
        let mut command = Command::new("/usr/bin/ionice");
        command.args(["-c", "3", "/bin/rm"]);
        command
    } else {
        Command::new("/bin/rm")
    };
    command.arg("-rf").arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    command
}

pub(crate) fn delete(path: PathBuf) {
    if let Some(queue) = QUEUE.get()
        && queue.send(path.clone()).is_ok()
    {
        return;
    }
    match low_priority_rm(&path).spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(_) => {
            let _ = remove_tree(&path);
        }
    }
}

pub(crate) fn supervise(trash: &Path) {
    let (sender, receiver) = mpsc::channel::<PathBuf>();
    if QUEUE.set(sender.clone()).is_err() {
        return;
    }
    thread::spawn(move || {
        for path in receiver {
            if fs::symlink_metadata(&path).is_err() {
                continue;
            }
            let started = Instant::now();
            let _ = low_priority_rm(&path).status();
            let outcome = remove_tree(&path);
            match outcome {
                Ok(()) => eprintln!("vws daemon: deleted {} ({} ms)", path.display(), started.elapsed().as_millis()),
                Err(error) => eprintln!("vws daemon: deleting {} failed: {error}", path.display()),
            }
        }
    });
    let mut leftovers: Vec<PathBuf> = fs::read_dir(trash).map(|entries| entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect()).unwrap_or_default();
    leftovers.sort();
    for path in leftovers {
        let _ = sender.send(path);
    }
}

pub(crate) fn move_then_delete(path: &Path, trash: &Path) -> crate::Result<()> {
    if fs::symlink_metadata(trash).is_ok() {
        delete(trash.to_path_buf());
        return remove_tree(path);
    }
    if fs::rename(path, trash).is_ok() {
        delete(trash.to_path_buf());
        return Ok(());
    }
    remove_tree(path)
}
