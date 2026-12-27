//! rgapi - Python-friendly wrappers around ripgrep's walking and searching crates.

use std::fmt::Display;
mod block;
mod matcher;
mod nb;
mod search;
mod walk;

pub use block::{BlockIter, SearchBlock, block_iter};
pub use matcher::{RegexMatcher, compile_regex};
pub use nb::{
    CellRefs, NbCell, NbIter, NbOptions, ParsedCell, ParsedNb, ancestor_indices, cell_refs, heading_level, heading_line, nb_iter, nb_search, nb_search_file,
    parse_notebook, read_notebook, section_range,
};
pub use search::{MatchSpan, RgIter, RgOptions, SearchKind, SearchLine, rg, rg_iter, search_path, search_text, spans_for};
pub use walk::{FindIter, FindOptions, PathFilters, StreamIter, WalkOptions, find, find_iter, find_paths, is_ignored, resolve_roots};

/// An rgapi failure. `is_skipped` marks an error naming one path that a walk couldn't read, such as a directory without read permission, and `is_permission_denied` marks permission-denied failures. The walk sends that error and continues, as ripgrep does. Rust's collecting functions, such as `find`, return the first error of either kind.
#[derive(Debug, Clone)]
pub struct RgApiError { msg: String, skipped: bool, permission_denied: bool }

impl RgApiError {
    pub(crate) fn new(msg: impl Into<String>) -> Self { Self { msg: msg.into(), skipped: false, permission_denied: false } }
    pub(crate) fn io(path: &std::path::Path, err: &std::io::Error) -> Self {
        Self { msg: format!("{}: {err}", path.display()), skipped: false, permission_denied: err.kind() == std::io::ErrorKind::PermissionDenied }
    }
    pub(crate) fn skipped(msg: impl Display, permission_denied: bool) -> Self { Self { msg: msg.to_string(), skipped: true, permission_denied } }
    pub(crate) fn unreadable(path: &std::path::Path, err: &std::io::Error) -> Self {
        Self::skipped(format!("{}: {err}", path.display()), err.kind() == std::io::ErrorKind::PermissionDenied)
    }
    pub fn is_skipped(&self) -> bool { self.skipped }
    pub fn is_permission_denied(&self) -> bool { self.permission_denied }
}

impl Display for RgApiError { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}", self.msg) } }

impl std::error::Error for RgApiError {}

impl From<std::io::Error> for RgApiError {
    fn from(err: std::io::Error) -> Self {
        Self { permission_denied: err.kind() == std::io::ErrorKind::PermissionDenied, msg: err.to_string(), skipped: false }
    }
}
