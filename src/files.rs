//! Plain data shared by the native file panel and the SSH worker.
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    Directory,
    File,
    Link,
    Other,
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub size: Option<u64>,
}
pub enum Operation {
    List(String),
    Upload { local: PathBuf, remote: String },
    Download { local: PathBuf, remote: String },
}
pub struct Job {
    pub op: Operation,
    pub cancelled: Arc<AtomicBool>,
}
#[derive(Debug)]
pub enum Update {
    Directory { path: String, entries: Vec<Entry> },
    Progress(u64, Option<u64>),
    Finished(u64),
    Failed(String),
    Cancelled,
}

pub fn join(parent: &str, name: &str) -> String {
    format!("{}/{}", parent.trim_end_matches('/'), name)
}
pub fn bytes(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KB", "MB", "GB", "TB", "PB"] {
        if size < 1024. || unit == "PB" {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.;
    }
    unreachable!()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    Toggle,
    Up,
    Home,
    Refresh,
    Enter(usize),
    Upload,
    Cancel,
    Page(bool),
    EditPath,
    Hidden,
}

#[derive(Default)]
pub struct Browser {
    pub open: bool,
    pub path: String,
    pub entries: Vec<Entry>,
    pub offset: usize,
    pub hidden: bool,
    pub busy: Option<Arc<AtomicBool>>,
    pub choosing: bool,
    pub progress: Option<(u64, Option<u64>)>,
    pub message: String,
    pub error: bool,
    pub uploading: bool,
    pub scrolling: f32,
}
impl Browser {
    pub fn locked(&self) -> bool {
        self.busy.is_some() || self.choosing
    }
    pub fn cancel(&self) {
        if let Some(cancel) = &self.busy {
            cancel.store(true, Ordering::Relaxed)
        }
    }
    // Dotfiles form one contiguous suffix, with no second copy of the list.
    pub fn visible(&self) -> &[Entry] {
        if self.hidden {
            &self.entries
        } else {
            &self.entries[..self.entries.partition_point(|e| !e.name.starts_with('.'))]
        }
    }
    pub fn start(&mut self, op: Operation) -> Job {
        self.error = false;
        self.uploading = matches!(op, Operation::Upload { .. });
        self.message = match &op {
            Operation::List(_) => "正在读取目录…".into(),
            Operation::Upload { remote, .. } | Operation::Download { remote, .. } => {
                let direction = if self.uploading { "上传" } else { "下载" };
                format!(
                    "{} · {}",
                    direction,
                    remote.rsplit('/').next().unwrap_or_default()
                )
            }
        };
        self.progress = if matches!(op, Operation::List(_)) {
            None
        } else {
            Some((0, None))
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        self.busy = Some(cancelled.clone());
        Job { op, cancelled }
    }
    pub fn update(&mut self, event: Update) {
        if let Update::Progress(done, total) = event {
            self.progress = Some((done, total));
            return;
        }
        self.busy = None;
        self.progress = None;
        self.error = false;
        match event {
            Update::Directory { path, entries } => {
                if self.path != path {
                    self.offset = 0
                }
                self.path = path;
                self.entries = entries;
                self.offset = self.offset.min(self.visible().len().saturating_sub(1));
                self.scrolling = 0.;
                self.message.clear();
            }
            Update::Failed(message) => {
                self.message = message;
                self.error = true;
            }
            Update::Cancelled => self.message = "操作已取消".into(),
            Update::Finished(n) => {
                self.message = format!(
                    "{}完成 · {}",
                    if self.uploading { "上传" } else { "下载" },
                    bytes(n)
                )
            }
            Update::Progress(..) => unreachable!(),
        }
    }
}
