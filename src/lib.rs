//! rgapi - Python-friendly wrappers around ripgrep's walking and searching crates.

use std::fmt::Display;
use std::path::{Path, PathBuf};
mod block;
mod matcher;
mod nb;
mod search;
mod walk;

pub use block::{BlockIter, SearchBlock, block_iter};
pub use matcher::{RegexMatcher, compile_regex};
pub use nb::{NbCell, NbIter, NbOptions, nb_iter, nb_search, nb_search_file};
pub use search::{MatchSpan, RgIter, RgOptions, SearchKind, SearchLine, rg, rg_iter, search_path, search_text, spans_for};
pub use walk::{FindEntry, FindIter, FindOptions, PathFilters, StreamIter, WalkOptions, find, find_entries, find_iter, find_paths, is_ignored, resolve_roots};

/// An rgapi failure. `is_skipped` marks an error naming one path that a walk couldn't read, such as a directory without read permission, and `is_permission_denied` marks permission-denied failures. `path` returns the affected path when known. The walk sends that error and continues, as ripgrep does. Rust's collecting functions, such as `find`, return the first error of either kind.
#[derive(Debug, Clone)]
pub struct RgApiError { msg: String, path: Option<PathBuf>, skipped: bool, permission_denied: bool }

impl RgApiError {
    pub(crate) fn new(msg: impl Into<String>) -> Self { Self { msg: msg.into(), path: None, skipped: false, permission_denied: false } }
    pub(crate) fn io(path: &Path, err: &std::io::Error) -> Self {
        Self { msg: format!("{}: {err}", path.display()), path: Some(path.to_path_buf()), skipped: false,
            permission_denied: err.kind() == std::io::ErrorKind::PermissionDenied }
    }
    pub(crate) fn skipped(path: Option<PathBuf>, msg: impl Display, permission_denied: bool) -> Self {
        Self { msg: msg.to_string(), path, skipped: true, permission_denied }
    }
    pub(crate) fn unreadable(path: &Path, err: &std::io::Error) -> Self { Self { skipped: true, ..Self::io(path, err) } }
    pub fn path(&self) -> Option<&Path> { self.path.as_deref() }
    pub fn is_skipped(&self) -> bool { self.skipped }
    pub fn is_permission_denied(&self) -> bool { self.permission_denied }
}

impl Display for RgApiError { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}", self.msg) } }

impl std::error::Error for RgApiError {}

impl From<std::io::Error> for RgApiError {
    fn from(err: std::io::Error) -> Self {
        Self { permission_denied: err.kind() == std::io::ErrorKind::PermissionDenied, msg: err.to_string(), path: None, skipped: false }
    }
}
