use mpsc::{RecvTimeoutError, SyncSender};
use std::collections::HashSet;
use std::fs::FileType;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::{DirEntry, WalkBuilder, WalkState};

use crate::{RegexMatcher, RgApiError};

/// Where to walk and which paths to keep. `FindOptions`, `RgOptions` and `NbOptions` each hold one.
#[derive(Debug, Clone)]
pub struct WalkOptions {
    /// Directories or files to walk. Result paths are relative to the base of the roots. Filters match the same relative paths. A directory root is its own base. A file root, or a link root that is not followed, has its parent as its base. Several roots use the common ancestor of their bases. A path under more than one root appears once.
    pub roots: Vec<PathBuf>, pub includes: Vec<String>, pub excludes: Vec<String>,
    /// Extensions to require, such as `py`. `.py` and `*.py` mean the same.
    pub exts: Vec<String>, pub path_re: Option<String>, pub skip_path_re: Option<String>, pub skip_dirs: Vec<String>, pub skip_dir_re: Option<String>,
    pub hidden: bool, pub ignore: bool, pub max_depth: Option<usize>, pub min_depth: Option<usize>, pub max_filesize: Option<u64>, pub follow_links: bool,
    pub same_file_system: bool,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self { roots: vec![PathBuf::from(".")], includes: Vec::new(), excludes: Vec::new(), exts: Vec::new(), path_re: None, skip_path_re: None,
            skip_dirs: Vec::new(), skip_dir_re: None, hidden: false, ignore: true, max_depth: None, min_depth: None, max_filesize: None, follow_links: false,
            same_file_system: false }
    }
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub walk: WalkOptions, pub pattern: Option<String>, pub files: bool, pub dirs: bool,
    /// Return symlink entries themselves (default true). Distinct from `walk.follow_links`, which traverses symlinked directories.
    pub links: bool,
    /// Return special entries (FIFOs, sockets, devices) so callers can handle or reject them.
    pub special_files: bool,
    /// Walk an explicitly named root symlink to a directory instead of returning the link itself.
    pub walk_root_links: bool,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self { walk: WalkOptions::default(), pattern: None, files: true, dirs: false, links: true, special_files: false, walk_root_links: false }
    }
}

/// One filesystem entry yielded by `find_entries`: absolute `path`, base-relative `rel`, and `file_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindEntry { pub path: PathBuf, pub rel: PathBuf, pub file_type: FileType }

pub fn find(opts: &FindOptions) -> Result<Vec<PathBuf>, RgApiError> { find_iter(opts)?.collect() }

/// Like `find`, returning absolute paths joined to the resolved walk base in one pass.
pub fn find_paths(opts: &FindOptions) -> Result<Vec<PathBuf>, RgApiError> { find_stream(opts, |path, _, _| path.to_path_buf())?.collect() }

pub type FindIter = StreamIter<PathBuf>;

pub fn find_iter(opts: &FindOptions) -> Result<FindIter, RgApiError> { find_stream(opts, |_, rel, _| rel.to_path_buf()) }

/// Stream discovered entries with their full path, base-relative path, and [`FileType`].
pub fn find_entries(opts: &FindOptions) -> Result<StreamIter<FindEntry>, RgApiError> {
    find_stream(opts, |path, rel, file_type| FindEntry { path: path.to_path_buf(), rel: rel.to_path_buf(), file_type })
}

fn find_stream<T: Send + 'static>(opts: &FindOptions, map: fn(&Path, &Path, FileType) -> T) -> Result<StreamIter<T>, RgApiError> {
    let walk = &opts.walk;
    let (resolved, base) = resolve_roots(walk, false, opts.walk_root_links)?;
    let filters = Arc::new(PathFilters::new(walk)?);
    let pattern = opts.pattern.as_deref().map(|p| RegexMatcher::path(p, true)).transpose()?;
    // The walker follows every root it is given. A link root returned as itself must not reach it.
    let (mut links, mut roots) = (Vec::new(), Vec::new());
    for r in resolved {
        if !walk.follow_links && let Ok(meta) = r.symlink_metadata() && meta.file_type().is_symlink() && !(opts.walk_root_links && r.is_dir()) {
            links.push((r, meta.file_type()));
        } else { roots.push(r); }
    }
    let (mut ready, mut seed) = (Vec::new(), Vec::new());
    if opts.links && walk.min_depth.unwrap_or(0) == 0 {
        for (link, ft) in links {
            let rel = relative_path(&base, &link);
            if find_matches(rel, &filters, pattern.as_ref())? {
                ready.push(map(&link, rel, ft));
                if roots.iter().any(|r| link.starts_with(r)) { seed.push(link); }
            }
        }
    }
    let opts = opts.clone();
    let mut iter = spawn_walk(roots, seed, base, walk, filters, move || {
        let (pattern, opts) = (pattern.clone(), opts.clone());
        move |dent, base, filters, _, seen| find_entry(dent, base, filters, pattern.as_ref(), &opts, seen, map)
    });
    iter.ready = ready.into_iter();
    Ok(iter)
}

pub struct StreamIter<T> {
    ready: std::vec::IntoIter<T>, rx: Option<mpsc::Receiver<Result<T, RgApiError>>>, cancel: Arc<AtomicBool>, skip_denied: bool, skip_skipped: bool
}

impl<T> StreamIter<T> {
    fn new(rx: Option<mpsc::Receiver<Result<T, RgApiError>>>, cancel: Arc<AtomicBool>) -> Self {
        Self { ready: Vec::new().into_iter(), rx, cancel, skip_denied: false, skip_skipped: false }
    }

    /// Ignore `PermissionDenied` walk and read errors yielded by this iterator.
    pub fn skip_denied(mut self) -> Self { self.skip_denied = true; self }

    /// Ignore all skipped walk, read, and parse errors (`RgApiError::is_skipped`) yielded by this iterator.
    pub fn skip_skipped(mut self) -> Self { self.skip_skipped = true; self }

    pub fn cancel(&self) { self.cancel.store(true, Ordering::Relaxed); }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> { self.cancel.clone() }

    /// Wait up to `wait` for an item, and give `None` if none came. `Timeout` means that `deadline` has passed, and `Disconnected` that the stream has ended.
    pub fn poll(&mut self, wait: Duration, deadline: Option<Instant>) -> Result<Option<Result<T, RgApiError>>, RecvTimeoutError> {
        let left = deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
        if left.is_zero() { return Err(RecvTimeoutError::Timeout); }
        if let Some(item) = self.ready.next() { return Ok(Some(Ok(item))); }
        let Some(rx) = &self.rx else { return Err(RecvTimeoutError::Disconnected); };
        match rx.recv_timeout(wait.min(left)) {
            Ok(Err(err)) if (self.skip_skipped && err.is_skipped()) || (self.skip_denied && err.is_permission_denied()) => Ok(None), Ok(item) => Ok(Some(item)),
            Err(RecvTimeoutError::Timeout) => Ok(None), Err(end) => Err(end)
        }
    }

    /// Collect all items, stopping at `timeout_ms`; the bool is true when the deadline stopped it.
    pub fn collect_timeout(mut self, timeout_ms: Option<u64>) -> Result<(Vec<T>, bool), RgApiError> {
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut items = Vec::new();
        loop {
            match self.poll(Duration::MAX, deadline) {
                Ok(item) => items.extend(item.transpose()?), Err(end) => return Ok((items, end == RecvTimeoutError::Timeout))
            }
        }
    }
}

impl<T> Iterator for StreamIter<T> {
    type Item = Result<T, RgApiError>;
    fn next(&mut self) -> Option<Self::Item> { loop { if let Some(item) = self.poll(Duration::MAX, None).ok()? { return Some(item); } } }
}

impl<T> Drop for StreamIter<T> { fn drop(&mut self) { self.cancel(); } }

pub(crate) fn content_iter<T, S>(walk: &WalkOptions, mut make_scan: impl FnMut() -> S + Send + 'static) -> Result<StreamIter<T>, RgApiError> where
    T: Send + 'static, S: FnMut(&Path, String, &AtomicBool) -> Result<Vec<T>, RgApiError> + Send {
    let (roots, base) = resolve_roots(walk, true, false)?;
    let filters = Arc::new(PathFilters::new(walk)?);
    let max_depth = walk.max_depth;
    Ok(spawn_walk(roots, Vec::new(), base, walk, filters, move || {
        let mut scan = make_scan();
        move |entry, base, filters, cancel, _| {
            let dent = match entry { Ok(dent) => dent, Err(err) => return entry_err(err, max_depth).map_or(Ok(Vec::new()), Err) };
            if !dent.file_type().is_some_and(|ft| ft.is_file()) { return Ok(Vec::new()); }
            let path = dent.path();
            let rel = rel_path(base, path);
            if !filters.path_allowed(Path::new(&rel))? { return Ok(Vec::new()); }
            scan(path, rel, cancel)
        }
    }))
}

fn spawn_walk<T, I, F, M>(
    roots: Vec<PathBuf>, seed: Vec<PathBuf>, base: PathBuf, walk: &WalkOptions, filters: Arc<PathFilters>, mut make_entry: M) -> StreamIter<T> where
    T: Send + 'static, I: IntoIterator<Item = T>,
    F: FnMut(Result<DirEntry, ignore::Error>, &Path, &PathFilters, &AtomicBool, Option<&Mutex<HashSet<PathBuf>>>) -> Result<I, RgApiError> + Send,
    M: FnMut() -> F + Send + 'static {
    let cancel = Arc::new(AtomicBool::new(false));
    if roots.is_empty() { return StreamIter::new(None, cancel); }
    let (tx, rx) = mpsc::sync_channel(8192);
    let worker_cancel = cancel.clone();
    let quit = Arc::new(AtomicBool::new(false));
    let mut walker = WalkBuilder::from_iter(&roots);
    walker.standard_filters(walk.ignore).hidden(!walk.hidden).require_git(false).max_depth(walk.max_depth).min_depth(walk.min_depth)
        .max_filesize(walk.max_filesize).follow_links(walk.follow_links).same_file_system(walk.same_file_system);
    if walk.ignore { walker.add_custom_ignore_filename(".rgignore"); }
    let (dir_tx, dir_base, dir_filters, dir_cancel, dir_quit) = (tx.clone(), base.clone(), filters.clone(), cancel.clone(), quit.clone());
    let min_depth = walk.min_depth.unwrap_or(0).min(walk.max_depth.unwrap_or(usize::MAX));
    walker.filter_entry(move |entry| {
        if dir_cancel.load(Ordering::Relaxed) || dir_quit.load(Ordering::Relaxed) { return entry.depth() >= min_depth; }
        dir_filters.entry_allowed(&dir_base, entry).unwrap_or_else(|err| {
            let fatal = !err.is_skipped();
            let _ = dir_tx.send(Err(err));
            if fatal { dir_quit.store(true, Ordering::Relaxed); }
            false
        })
    });
    thread::spawn(move || {
        // Nested roots (including pre-emitted symlink roots under a walked root) reach some paths twice.
        let need_seen = !seed.is_empty() || roots.iter().any(|a| roots.iter().any(|b| a != b && a.starts_with(b)));
        let seen = need_seen.then(|| Mutex::new(seed.into_iter().collect::<HashSet<_>>()));
        let (tx, base, filters, cancel, quit, seen) = (&tx, &base, &filters, &*worker_cancel, &*quit, &seen);
        walker.build_parallel().run(|| {
            let mut entry = make_entry(); // Each worker builds its own searcher and regex caches.
            Box::new(move |dent| {
                if cancel.load(Ordering::Relaxed) || quit.load(Ordering::Relaxed) { return WalkState::Quit; }
                if let Ok(d) = &dent {
                    if d.depth() == 0 && d.file_type().is_some_and(|ft| ft.is_dir()) { return WalkState::Continue; }
                    if let Some(seen) = seen && !seen.lock().unwrap().insert(d.path().to_path_buf()) { return WalkState::Continue; }
                }
                match catch_unwind(AssertUnwindSafe(|| entry(dent, base, filters, cancel, seen.as_ref()))) {
                    Ok(Ok(rows)) => { for row in rows { if tx.send(Ok(row)).is_err() { return WalkState::Quit; } } WalkState::Continue }
                    Ok(Err(e)) => send_error(tx, e), Err(_) => send_error(tx, RgApiError::new("internal error during search (this is a bug, please report it)"))
                }
            })
        });
    });
    StreamIter::new(Some(rx), cancel)
}

fn find_entry<T>(
    entry: Result<DirEntry, ignore::Error>, base: &Path, filters: &PathFilters, pattern: Option<&RegexMatcher>, opts: &FindOptions,
    seen: Option<&Mutex<HashSet<PathBuf>>>, map: fn(&Path, &Path, FileType) -> T) -> Result<Option<T>, RgApiError> {
    let dent = match entry {
        Ok(dent) => dent,
        Err(err) => {
            if let Some((path, ft)) = dangling_link(&err) {
                if !opts.links || err.depth().unwrap_or(0) < opts.walk.min_depth.unwrap_or(0) { return Ok(None); }
                if let Some(seen) = seen && !seen.lock().unwrap().insert(path.to_path_buf()) { return Ok(None); }
                let rel = relative_path(base, path);
                return Ok(find_matches(rel, filters, pattern)?.then(|| map(path, rel, ft)));
            }
            return entry_err(err, opts.walk.max_depth).map_or(Ok(None), Err);
        }
    };
    let path = dent.path();
    let Some(ft) = dent.file_type() else { return Ok(None); };
    let wanted = if ft.is_file() { opts.files } else if ft.is_dir() { opts.dirs } else if ft.is_symlink() { opts.links } else { opts.special_files };
    if !wanted { return Ok(None); }
    let rel = relative_path(base, path);
    Ok(find_matches(rel, filters, pattern)?.then(|| map(path, rel, ft)))
}

// With `follow_links` the walker reports a dangling link as a NotFound/NotADirectory I/O error.
fn dangling_link(err: &ignore::Error) -> Option<(&Path, FileType)> {
    if !matches!(err.io_error()?.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) { return None; }
    let path = error_path(err)?;
    let ft = path.symlink_metadata().ok()?.file_type();
    ft.is_symlink().then_some((path, ft))
}

fn error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path.as_path()),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => error_path(err),
        ignore::Error::Loop { child, .. } => Some(child.as_path()), ignore::Error::Partial(errs) => errs.iter().find_map(error_path), _ => None
    }
}

fn find_matches(path: &Path, filters: &PathFilters, pattern: Option<&RegexMatcher>) -> Result<bool, RgApiError> {
    if let Some(pattern) = pattern && !pattern.is_match_str(&path.file_name().unwrap_or_default().to_string_lossy())? { return Ok(false); }
    filters.path_allowed(path)
}

fn is_perm_denied(err: &ignore::Error) -> bool {
    match err {
        ignore::Error::Partial(errs) => !errs.is_empty() && errs.iter().all(is_perm_denied),
        ignore::Error::WithPath { err, .. } | ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => is_perm_denied(err),
        ignore::Error::Io(e) => e.kind() == std::io::ErrorKind::PermissionDenied, _ => false
    }
}

// At the max_depth cap the walker opens directories it will never descend into
// (readdir precedes the depth check in `ignore`), so permission failures there are
// harmless: skip them silently (None). Report every other walk error as a skipped path (Some).
fn entry_err(err: ignore::Error, max_depth: Option<usize>) -> Option<RgApiError> {
    let at_cap = max_depth.is_some_and(|m| err.depth().is_some_and(|d| d >= m));
    let denied = is_perm_denied(&err);
    if at_cap && denied { None } else { Some(RgApiError::skipped(error_path(&err).map(Path::to_path_buf), err, denied)) }
}

/// Send `err`, then end the walk unless `err` only skipped a path.
fn send_error<T>(tx: &SyncSender<Result<T, RgApiError>>, err: RgApiError) -> WalkState {
    let skipped = err.is_skipped();
    if tx.send(Err(err)).is_ok() && skipped { WalkState::Continue } else { WalkState::Quit }
}

/// Return the distinct roots and their base. Each root is made absolute. With `canonical`, each root is also canonicalized.
pub fn resolve_roots(walk: &WalkOptions, canonical: bool, walk_root_links: bool) -> Result<(Vec<PathBuf>, PathBuf), RgApiError> {
    let mut roots = Vec::new();
    for root in &walk.roots {
        let root = if canonical { root.canonicalize().map_err(|e| RgApiError::io(root, &e))? } else {
            let r = std::path::absolute(root)?;
            r.symlink_metadata().map_err(|e| RgApiError::io(root, &e))?;
            r
        };
        if !roots.contains(&root) { roots.push(root); }
    }
    let follow = walk.follow_links || walk_root_links;
    let mut bases =
        roots.iter().map(|r| if (follow || !r.is_symlink()) && r.is_dir() { r.clone() } else { r.parent().map_or_else(|| r.clone(), Path::to_path_buf) });
    let mut base = bases.next().unwrap_or_default();
    for b in bases { while !b.starts_with(&base) && base.pop() {} }
    Ok((roots, base))
}

fn normalize_absolute(path: &Path) -> Result<PathBuf, RgApiError> {
    let mut out = PathBuf::new();
    for c in std::path::absolute(path)?.components() {
        match c { std::path::Component::CurDir => {} std::path::Component::ParentDir => { out.pop(); } _ => out.push(c.as_os_str()) }
    }
    Ok(out)
}

fn ignore_root(abs: &Path) -> Option<(PathBuf, bool)> {
    let anc = || abs.ancestors().skip(1).filter(|a| !a.is_symlink());
    if let Some(git) = anc().find(|a| a.join(".git").exists()) { return Some((git.to_path_buf(), true)); }
    let has_rule = |d: &Path| [".gitignore", ".ignore", ".rgignore"].iter().any(|f| d.join(f).is_file());
    if let Some(rule) = anc().filter(|a| has_rule(a)).last() { return Some((rule.to_path_buf(), false)); }
    if let Ok(cwd) = std::env::current_dir() {
        if abs.starts_with(&cwd) && abs != cwd { return Some((cwd, false)); }
        if let Ok(canon) = cwd.canonicalize() && let Some(a) = anc().find(|a| a.canonicalize().ok().as_deref() == Some(canon.as_path())) {
            return Some((a.to_path_buf(), false));
        }
    }
    anc().find(|a| a.is_dir()).map(|a| (a.to_path_buf(), false))
}

/// Whether `path` (existing or prospective) is ignored by `.gitignore`, `.ignore`, or `.rgignore` rules.
pub fn is_ignored(path: &Path) -> Result<bool, RgApiError> {
    let abs = normalize_absolute(path)?;
    let Some((root, in_git)) = ignore_root(&abs) else { return Ok(false); };
    let rel = abs.strip_prefix(&root).unwrap();
    let is_dir = abs.symlink_metadata().is_ok_and(|m| m.is_dir());
    let mut builder = WalkBuilder::new(&root);
    builder.standard_filters(true).hidden(false).require_git(in_git).add_custom_ignore_filename(".rgignore");
    Ok(builder.build_matchers().remove(0).matched(rel, is_dir).is_ignore())
}

fn relative_path<'a>(base: &Path, path: &'a Path) -> &'a Path {
    let rel = path.strip_prefix(base).unwrap_or(path);
    if rel.as_os_str().is_empty() { Path::new(path.file_name().unwrap_or_default()) } else { rel }
}

fn path_label(path: &Path) -> String { path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/") }

fn rel_path(base: &Path, path: &Path) -> String { path_label(relative_path(base, path)) }

pub struct PathFilters {
    includes: Option<GlobSet>, excludes: Option<GlobSet>, exts: Option<GlobSet>, path_re: Option<RegexMatcher>, skip_path_re: Option<RegexMatcher>,
    skip_dirs: Option<GlobSet>, skip_dir_re: Option<RegexMatcher>
}

impl PathFilters {
    pub fn new(walk: &WalkOptions) -> Result<Self, RgApiError> {
        let exts: Vec<_> = walk.exts.iter().map(|ext| format!("*.{}", ext.trim_start_matches("*.").trim_start_matches('.'))).collect();
        Ok(Self { includes: build_globs(&walk.includes)?, excludes: build_globs(&walk.excludes)?, exts: build_globs(&exts)?,
            path_re: build_path_re(walk.path_re.as_deref())?, skip_path_re: build_path_re(walk.skip_path_re.as_deref())?,
            skip_dirs: build_globs(&walk.skip_dirs)?, skip_dir_re: build_path_re(walk.skip_dir_re.as_deref())? })
    }

    pub fn path_allowed(&self, path: &Path) -> Result<bool, RgApiError> {
        if let Some(excludes) = &self.excludes && excludes.is_match(path) { return Ok(false); }
        if let Some(skip_path_re) = &self.skip_path_re && skip_path_re.is_match_str(&path_label(path))? { return Ok(false); }
        if let Some(path_re) = &self.path_re && !path_re.is_match_str(&path_label(path))? { return Ok(false); }
        if let Some(exts) = &self.exts && !exts.is_match(path) { return Ok(false); }
        if let Some(includes) = &self.includes { return Ok(includes.is_match(path)); }
        Ok(true)
    }

    /// Filter a relative file path without walking the filesystem. Check the directories the walker would have visited.
    pub fn match_path(&self, rel: &Path) -> Result<bool, RgApiError> {
        for dir in rel.ancestors().skip(1) { if !dir.as_os_str().is_empty() && !self.dir_allowed(dir)? { return Ok(false); } }
        self.path_allowed(rel)
    }

    fn entry_allowed(&self, base: &Path, dent: &DirEntry) -> Result<bool, RgApiError> {
        if dent.depth() == 0 || !dent.file_type().is_some_and(|ft| ft.is_dir()) { return Ok(true); }
        self.dir_allowed(relative_path(base, dent.path()))
    }

    fn dir_allowed(&self, rel: &Path) -> Result<bool, RgApiError> {
        if self.excludes.as_ref().is_some_and(|globs| globs.is_match(rel)) { return Ok(false); }
        if let Some(skip_dirs) = &self.skip_dirs && skip_dirs.is_match(rel) { return Ok(false); }
        if let Some(skip_dir_re) = &self.skip_dir_re && skip_dir_re.is_match_str(&path_label(rel))? { return Ok(false); }
        Ok(true)
    }
}

fn build_globs(globs: &[String]) -> Result<Option<GlobSet>, RgApiError> {
    if globs.is_empty() { return Ok(None); }
    let mut builder = GlobSetBuilder::new();
    for glob in globs {
        let pattern = if glob.contains('/') { glob.to_owned() } else { format!("**/{glob}") };
        builder.add(GlobBuilder::new(&pattern).literal_separator(true).build().map_err(|e| RgApiError::new(e.to_string()))?);
    }
    Ok(Some(builder.build().map_err(|e| RgApiError::new(e.to_string()))?))
}

fn build_path_re(pattern: Option<&str>) -> Result<Option<RegexMatcher>, RgApiError> { pattern.map(|pattern| RegexMatcher::path(pattern, false)).transpose() }
