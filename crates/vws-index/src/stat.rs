use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatData {
    pub ctime_s: u32,
    pub ctime_ns: u32,
    pub mtime_s: u32,
    pub mtime_ns: u32,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl StatData {
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            ctime_s: metadata.ctime() as u32,
            ctime_ns: metadata.ctime_nsec() as u32,
            mtime_s: metadata.mtime() as u32,
            mtime_ns: metadata.mtime_nsec() as u32,
            dev: metadata.dev() as u32,
            ino: metadata.ino() as u32,
            uid: metadata.uid(),
            gid: metadata.gid(),
            size: metadata.size() as u32,
        }
    }

    pub fn matches(&self, current: &StatData) -> bool {
        self.mtime_s == current.mtime_s
            && self.ctime_s == current.ctime_s
            && (self.mtime_ns == 0 || self.mtime_ns == current.mtime_ns)
            && (self.ctime_ns == 0 || self.ctime_ns == current.ctime_ns)
            && self.ino == current.ino
            && self.uid == current.uid
            && self.gid == current.gid
            && self.size == current.size
    }

    pub fn is_racy(&self, index_mtime: (u32, u32)) -> bool {
        let (seconds, nanos) = index_mtime;
        seconds != 0 && (seconds < self.mtime_s || (seconds == self.mtime_s && nanos <= self.mtime_ns))
    }
}
