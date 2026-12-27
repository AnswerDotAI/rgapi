use mpsc::{RecvTimeoutError, SyncSender};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::thread::JoinHandle;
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

pub fn find(opts: &FindOptions) -> Result<Vec<PathBuf>, RgApiError> { find_iter(opts)?.collect() }

/// Like `find`, returning absolute paths joined to the resolved walk base in one pass.
pub fn find_paths(opts: &FindOptions) -> Result<Vec<PathBuf>, RgApiError> {
    let (base, iter) = find_stream(opts)?;
    iter.map(|r| r.map(|p| base.join(p))).collect()
}

pub type FindIter = StreamIter<PathBuf>;

pub fn find_iter(opts: &FindOptions) -> Result<FindIter, RgApiError> { find_stream(opts).map(|(_, it)| it) }

fn find_stream(opts: &FindOptions) -> Result<(PathBuf, FindIter), RgApiError> {
    let walk = &opts.walk;
    let (roots, base) = resolve_roots(walk, false, opts.walk_root_links)?;
    let filters = Arc::new(PathFilters::new(walk)?);
    let pattern = opts.pattern.as_deref().map(|p| RegexMatcher::path(p, true)).transpose()?;
    // The walker follows every root it is given. A link root returned as itself must not reach it.
    let (links, roots): (Vec<_>, Vec<_>) = roots.into_iter().partition(|r| r.is_symlink() && !walk.follow_links && !(opts.walk_root_links && r.is_dir()));
    let mut ready = Vec::new();
    if opts.links && walk.min_depth.unwrap_or(0) == 0 {
        for link in links {
            let rel = relative_path(&base, &link);
            if find_matches(rel, &filters, pattern.as_ref())? { ready.push(rel.to_path_buf()); }
        }
    }
    let opts = opts.clone();
    let iter = spawn_walk(roots, base.clone(), walk, filters, ready, move || {
        let (pattern, opts) = (pattern.clone(), opts.clone());
        move |dent, base, filters, _| find_entry(dent, base, filters, pattern.as_ref(), &opts)
    });
    Ok((base, iter))
}

pub struct StreamIter<T> { rx: mpsc::Receiver<Result<T, RgApiError>>, cancel: Arc<AtomicBool>, worker: Option<JoinHandle<()>>, skip_denied: bool }

impl<T> StreamIter<T> {
    pub fn new(rx: mpsc::Receiver<Result<T, RgApiError>>, cancel: Arc<AtomicBool>, worker: Option<JoinHandle<()>>) -> Self {
        Self { rx, cancel, worker, skip_denied: false }
    }

    /// Ignore `PermissionDenied` walk and read errors yielded by this iterator.
    pub fn skip_denied(mut self) -> Self { self.skip_denied = true; self }

    pub fn cancel(&self) { self.cancel.store(true, Ordering::Relaxed); }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> { self.cancel.clone() }

    /// Cancel and wait for the walk's workers to finish. Drain queued sends before joining so a full result channel cannot deadlock shutdown. Unlike Drop, this guarantees no background walk remains when it returns. Filesystem calls already in progress must return first; run this off an async executor.
    pub fn cancel_and_join(mut self) -> Result<(), RgApiError> {
        self.cancel();
        while self.rx.recv().is_ok() {}
        if let Some(worker) = self.worker.take() { worker.join().map_err(|_| RgApiError::new("search worker panicked"))?; }
        Ok(())
    }

    /// Wait up to `wait` for an item, and give `None` if none came. `Timeout` means that `deadline` has passed, and `Disconnected` that the stream has ended.
    pub fn poll(&mut self, wait: Duration, deadline: Option<Instant>) -> Result<Option<Result<T, RgApiError>>, RecvTimeoutError> {
        let left = deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
        if left.is_zero() { return Err(RecvTimeoutError::Timeout); }
        match self.rx.recv_timeout(wait.min(left)) {
            Ok(Err(err)) if self.skip_denied && err.is_permission_denied() => Ok(None), Ok(item) => Ok(Some(item)), Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(end) => Err(end)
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
    Ok(spawn_walk(roots, base, walk, filters, Vec::new(), move || {
        let mut scan = make_scan();
        move |entry, base, filters, cancel| {
            let dent = match entry { Ok(dent) => dent, Err(err) => return entry_err(err, max_depth).map_or(Ok(Vec::new()), Err) };
            if !dent.file_type().is_some_and(|ft| ft.is_file()) { return Ok(Vec::new()); }
            let path = dent.path();
            let rel = rel_path(base, path);
            if !filters.path_allowed(Path::new(&rel))? { return Ok(Vec::new()); }
            scan(path, rel, cancel)
        }
    }))
}

fn spawn_walk<T, I, F, M>(roots: Vec<PathBuf>, base: PathBuf, walk: &WalkOptions, filters: Arc<PathFilters>, ready: Vec<T>, mut make_entry: M) -> StreamIter<T>
where T: Send + 'static, I: IntoIterator<Item = T>, F: FnMut(Result<DirEntry, ignore::Error>, &Path, &PathFilters, &AtomicBool) -> Result<I, RgApiError> + Send,
    M: FnMut() -> F + Send + 'static {
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel(8192);
    if roots.is_empty() {
        let worker = thread::spawn(move || { for item in ready { if tx.send(Ok(item)).is_err() { return; } } });
        return StreamIter::new(rx, cancel, Some(worker));
    }
    let worker_cancel = cancel.clone();
    let quit = Arc::new(AtomicBool::new(false));
    let mut walker = WalkBuilder::from_iter(&roots);
    walker.standard_filters(walk.ignore).hidden(!walk.hidden).require_git(false).max_depth(walk.max_depth).min_depth(walk.min_depth)
        .max_filesize(walk.max_filesize).follow_links(walk.follow_links).same_file_system(walk.same_file_system);
    if walk.ignore { walker.add_custom_ignore_filename(".rgignore"); }
    let (dir_tx, dir_base, dir_filters, dir_quit) = (tx.clone(), base.clone(), filters.clone(), quit.clone());
    walker.filter_entry(move |entry| {
        if dir_quit.load(Ordering::Relaxed) { return false; }
        dir_filters.entry_allowed(&dir_base, entry).unwrap_or_else(|err| {
            let fatal = !err.is_skipped();
            let _ = dir_tx.send(Err(err));
            if fatal { dir_quit.store(true, Ordering::Relaxed); }
            false
        })
    });
    let worker = thread::spawn(move || {
        for item in ready { if tx.send(Ok(item)).is_err() { return; } }
        // Nested roots reach some paths twice.
        let seen = roots.iter().any(|a| roots.iter().any(|b| a != b && a.starts_with(b))).then(|| Mutex::new(HashSet::new()));
        let (tx, base, filters, cancel, quit, seen) = (&tx, &base, &filters, &*worker_cancel, &*quit, &seen);
        walker.build_parallel().run(|| {
            let mut entry = make_entry(); // Each worker builds its own searcher and regex caches.
            Box::new(move |dent| {
                if cancel.load(Ordering::Relaxed) || quit.load(Ordering::Relaxed) { return WalkState::Quit; }
                if let Ok(d) = &dent {
                    if d.depth() == 0 && d.file_type().is_some_and(|ft| ft.is_dir()) { return WalkState::Continue; }
                    if let Some(seen) = seen && !seen.lock().unwrap().insert(d.path().to_path_buf()) { return WalkState::Continue; }
                }
                match catch_unwind(AssertUnwindSafe(|| entry(dent, base, filters, cancel))) {
                    Ok(Ok(rows)) => { for row in rows { if tx.send(Ok(row)).is_err() { return WalkState::Quit; } } WalkState::Continue }
                    Ok(Err(e)) => send_error(tx, e), Err(_) => send_error(tx, RgApiError::new("internal error during search (this is a bug, please report it)"))
                }
            })
        });
    });
    StreamIter::new(rx, cancel, Some(worker))
}

fn find_entry(
    entry: Result<DirEntry, ignore::Error>, base: &Path, filters: &PathFilters, pattern: Option<&RegexMatcher>, opts: &FindOptions
) -> Result<Option<PathBuf>, RgApiError> {
    let dent = match entry {
        Ok(dent) => dent,
        Err(err) => {
            if let Some(path) = dangling_link(&err) {
                if !opts.links { return Ok(None); }
                let rel = relative_path(base, path);
                return Ok(find_matches(rel, filters, pattern)?.then(|| rel.to_path_buf()));
            }
            return entry_err(err, opts.walk.max_depth).map_or(Ok(None), Err);
        }
    };
    let path = dent.path();
    let Some(ft) = dent.file_type() else { return Ok(None); };
    let wanted = if ft.is_file() { opts.files } else if ft.is_dir() { opts.dirs } else if ft.is_symlink() { opts.links } else { opts.special_files };
    if !wanted { return Ok(None); }
    let rel = relative_path(base, path);
    Ok(find_matches(rel, filters, pattern)?.then(|| rel.to_path_buf()))
}

// With `follow_links` the walker reports a dangling link as an error; it is a dangling link when the path is a symlink whose target is missing.
fn dangling_link(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => (path.is_symlink() && !path.exists()).then_some(path.as_path()),
        ignore::Error::WithDepth { err, .. } => dangling_link(err), _ => None
    }
}

fn find_matches(path: &Path, filters: &PathFilters, pattern: Option<&RegexMatcher>) -> Result<bool, RgApiError> {
    if let Some(pattern) = pattern { if !pattern.is_match_str(&path.file_name().unwrap_or_default().to_string_lossy())? { return Ok(false); } }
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
    if at_cap && denied { None } else { Some(RgApiError::skipped(err, denied)) }
}

/// Send `err`, then end the walk unless `err` only skipped a path.
fn send_error<T>(tx: &SyncSender<Result<T, RgApiError>>, err: RgApiError) -> WalkState {
    let skipped = err.is_skipped();
    if tx.send(Err(err)).is_ok() && skipped { WalkState::Continue } else { WalkState::Quit }
}

fn normalize_root(path: &Path) -> Result<PathBuf, RgApiError> {
    if path.exists() { Ok(path.canonicalize()?) } else { Err(RgApiError::new(format!("root does not exist: {}", path.display()))) }
}

/// Return the distinct roots and their base. Each root is made absolute. With `canonical`, each root is also canonicalized.
pub fn resolve_roots(walk: &WalkOptions, canonical: bool, walk_root_links: bool) -> Result<(Vec<PathBuf>, PathBuf), RgApiError> {
    let mut roots = Vec::new();
    for root in &walk.roots {
        let root = if canonical { normalize_root(root)? } else {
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

pub(crate) fn build_globs(globs: &[String]) -> Result<Option<GlobSet>, RgApiError> {
    if globs.is_empty() { return Ok(None); }
    let mut builder = GlobSetBuilder::new();
    for glob in globs { add_glob(&mut builder, glob)?; }
    Ok(Some(builder.build().map_err(|e| RgApiError::new(e.to_string()))?))
}

fn add_glob(builder: &mut GlobSetBuilder, glob: &str) -> Result<(), RgApiError> {
    let pattern = if glob.contains('/') { glob.to_owned() } else { format!("**/{glob}") };
    builder.add(GlobBuilder::new(&pattern).literal_separator(true).build().map_err(|e| RgApiError::new(e.to_string()))?);
    Ok(())
}

fn build_path_re(pattern: Option<&str>) -> Result<Option<RegexMatcher>, RgApiError> { pattern.map(|pattern| RegexMatcher::path(pattern, false)).transpose() }
