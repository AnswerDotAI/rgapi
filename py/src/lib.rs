use grep_matcher::Matcher;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use pyo3::exceptions::{PyRuntimeWarning, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};

use rgapi::{
    FindIter, FindOptions, NbCell, NbIter, NbOptions, RgApiError, RgIter, RgOptions, SearchBlock, SearchLine, StreamIter, WalkOptions as WalkOptionsCore,
    block_iter as block_iter_core, compile_regex, find, find_iter as find_iter_core, find_iter_with, nb_iter as nb_iter_core, nb_search_file, resolve_roots,
    rg_iter as rg_iter_core, search_path as search_path_core, search_text as search_text_core, spans_for,
};
use std::path::Path;

struct WalkOptions(WalkOptionsCore);

impl<'a, 'py> FromPyObject<'a, 'py> for WalkOptions {
    type Error = PyErr;
    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        Ok(Self(WalkOptionsCore { roots: obj.get_item("roots")?.extract()?, includes: obj.get_item("includes")?.extract()?,
            excludes: obj.get_item("excludes")?.extract()?, exts: obj.get_item("exts")?.extract()?, path_re: obj.get_item("path_re")?.extract()?,
            skip_path_re: obj.get_item("skip_path_re")?.extract()?, skip_dirs: obj.get_item("skip_dirs")?.extract()?,
            skip_dir_re: obj.get_item("skip_dir_re")?.extract()?, hidden: obj.get_item("hidden")?.extract()?, ignore: obj.get_item("ignore")?.extract()?,
            max_depth: obj.get_item("max_depth")?.extract()?, min_depth: obj.get_item("min_depth")?.extract()?,
            max_filesize: obj.get_item("max_filesize")?.extract()?, follow_links: obj.get_item("follow_links")?.extract()?,
            same_file_system: obj.get_item("same_file_system")?.extract()? }))
    }
}

/// One matched or context source line returned by `rg`, `rg_iter`, `rgstr`, `search_text`, or `search_path`.
#[pyclass(name = "SearchLine", eq)]
#[derive(Clone)]
struct SearchLinePy {
    /// Row role: `'match'`, `'before'`, `'after'`, or `'context'`.
    #[pyo3(get)] kind: String,
    /// Relative path label for the file (empty for `rgstr`).
    #[pyo3(get)] path: String,
    /// 1-based line number in the file.
    #[pyo3(get)] line_number: u64,
    /// Hash-verified `lineno|hash|` address compatible with `exhash`.
    #[pyo3(get)] lnhash: String,
    /// Line text without a trailing newline.
    #[pyo3(get)] line: String,
    /// UTF-8 byte `(start, end)` match spans on `'match'` rows (empty on context rows).
    #[pyo3(get)] matches: Vec<(usize, usize)>,
    display_lnhash: bool,
}
impl PartialEq for SearchLinePy {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.path == other.path && self.line_number == other.line_number && self.lnhash == other.lnhash && self.line == other.line
            && self.matches == other.matches
    }
}

const MAXLEN: usize = 180; // Most characters shown per displayed line

fn preview(text: &str, width: usize) -> String {
    if text.chars().count() <= width { return text.to_string(); }
    format!("{}…", text.chars().take(width).collect::<String>())
}

#[pymethods]
impl SearchLinePy {
    /// Return this row's fields (`kind`, `path`, `line_number`, `lnhash`, `line`, `matches`) as a plain `dict`.
    fn asdict(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("kind", &self.kind)?;
        dict.set_item("path", &self.path)?;
        dict.set_item("line_number", self.line_number)?;
        dict.set_item("lnhash", &self.lnhash)?;
        dict.set_item("line", &self.line)?;
        dict.set_item("matches", self.matches.clone())?;
        Ok(dict.unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "SearchLine(kind={:?}, path={:?}, line_number={}, lnhash={:?}, line={:?}, matches={:?})",
            self.kind, self.path, self.line_number, self.lnhash, self.line, self.matches
        )
    }
    fn __str__(&self) -> String {
        let sep = if self.kind == "match" { ":" } else { "-" };
        let prefix = if self.path.is_empty() { String::new() } else { format!("{}{}", self.path, sep) };
        if self.display_lnhash { format!("{}{}{}", prefix, self.lnhash, preview(&self.line, MAXLEN)) }
        else { format!("{}{}{}{}", prefix, self.line_number, sep, preview(&self.line, MAXLEN)) }
    }
    fn _repr_pretty_(&self, p: &Bound<'_, PyAny>, cycle: bool) -> PyResult<()> {
        let text = if cycle { "...".to_string() } else { self.__str__() };
        p.call_method1("text", (text,))?;
        Ok(())
    }
}
/// Lazy iterator of `SearchLine` rows returned by `rg_iter`.
#[pyclass(name = "RgIter", unsendable)]
struct RgIterPy { inner: RgIter, display_lnhash: bool }
#[pymethods]
impl RgIterPy {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> { slf }
    fn __next__(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<Option<SearchLinePy>> {
        let display_lnhash = slf.display_lnhash;
        Ok(next_stream_py(py, &mut slf.inner)?.map(|l| search_line_py(l, display_lnhash)))
    }
    /// Stop the background Rust search worker early without exhausting the iterator.
    fn cancel(&self) { self.inner.cancel(); }
    fn __repr__(&self) -> String { "RgIter(SearchLine stream)".to_string() }
    fn __str__(&self) -> String { self.__repr__() }
    fn _repr_pretty_(&self, p: &Bound<'_, PyAny>, cycle: bool) -> PyResult<()> {
        let text = if cycle { "...".to_string() } else { self.__str__() };
        p.call_method1("text", (text,))?;
        Ok(())
    }
}
fn check_signals_or_cancel<T>(py: Python<'_>, iter: &StreamIter<T>) -> PyResult<()> {
    if let Err(err) = py.check_signals() { iter.cancel(); return Err(err); }
    Ok(())
}

/// Warn about a path that a walk skipped because it couldn't read it, as ripgrep reports such a path. Any other error raises `ValueError`.
fn skip_or_raise(py: Python<'_>, err: RgApiError) -> PyResult<()> {
    if !err.is_skipped() { return Err(PyValueError::new_err(err.to_string())); }
    PyErr::warn(py, py.get_type::<PyRuntimeWarning>().as_any(), &std::ffi::CString::new(err.to_string())?, 1)
}

/// `skip_or_raise` on a worker thread. Gives the message of an error that ends the stream, or `None` when the walk only skipped a path.
fn worker_error(err: RgApiError) -> Option<String> {
    if !err.is_skipped() { return Some(err.to_string()); }
    Python::attach(|py| skip_or_raise(py, err).err().map(|e| e.to_string()))
}

fn next_stream_py<T: Send>(py: Python<'_>, iter: &mut StreamIter<T>) -> PyResult<Option<T>> {
    loop {
        check_signals_or_cancel(py, iter)?;
        let res = py.detach(|| iter.next_timeout(Duration::from_millis(50)));
        check_signals_or_cancel(py, iter)?;
        match res {
            Ok(Ok(line)) => return Ok(Some(line)), Ok(Err(err)) => skip_or_raise(py, err)?, Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => continue
        }
    }
}

fn collect_stream_py<T: Send, P>(py: Python<'_>, mut iter: StreamIter<T>, conv: impl Fn(T) -> P, timeout_ms: Option<u64>) -> PyResult<(Vec<P>, bool)> {
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let mut res = Vec::new();
    loop {
        check_signals_or_cancel(py, &iter)?;
        let mut wait = Duration::from_millis(50);
        if let Some(d) = deadline {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() { iter.cancel(); return Ok((res, true)); }
            wait = wait.min(left);
        }
        let next = py.detach(|| iter.next_timeout(wait));
        check_signals_or_cancel(py, &iter)?;
        match next {
            Ok(Ok(line)) => res.push(conv(line)), Ok(Err(err)) => skip_or_raise(py, err)?, Err(RecvTimeoutError::Disconnected) => return Ok((res, false)),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
/// Compiled line-oriented fancy-regex matcher supporting backreferences and lookaround.
#[pyclass(name = "Regex")]
#[derive(Clone)]
struct RegexPy {
    /// Original pattern string.
    #[pyo3(get)] pattern: String,
    /// Explicit case sensitivity override (`None` delegates to `smart_case`).
    #[pyo3(get)] case_sensitive: Option<bool>,
    /// `True` when smart-case matching is enabled.
    #[pyo3(get)] smart_case: bool,
    matcher: rgapi::RegexMatcher,
}
#[pymethods]
impl RegexPy {
    /// Compile `pattern` into a reusable `Regex` matcher.
    #[new]
    #[pyo3(signature = (pattern, case_sensitive=None, smart_case=false))]
    fn new(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<Self> { compile_regex_py(pattern, case_sensitive, smart_case) }
    /// Return `True` if any line in `text` matches this pattern.
    fn is_match(&self, text: &str) -> PyResult<bool> { self.matcher.is_match(text.as_bytes()).map_err(|e| PyValueError::new_err(e.to_string())) }
    /// Return UTF-8 byte `(start, end)` match spans across `text`.
    fn finditer(&self, text: &str) -> PyResult<Vec<(usize, usize)>> {
        spans_for(&self.matcher, text.as_bytes()).map(|spans| spans.into_iter().map(|m| (m.start, m.end)).collect())
            .map_err(|e| PyValueError::new_err(e.to_string()))
    }
    fn __repr__(&self) -> String {
        let mut args = vec![format!("{:?}", self.pattern)];
        if let Some(case_sensitive) = self.case_sensitive {
            let value = if case_sensitive { "True" } else { "False" };
            args.push(format!("case_sensitive={value}"));
        }
        if self.smart_case { args.push("smart_case=True".to_string()); }
        format!("Regex({})", args.join(", "))
    }
    fn __str__(&self) -> String { self.__repr__() }
    fn _repr_pretty_(&self, p: &Bound<'_, PyAny>, cycle: bool) -> PyResult<()> {
        let text = if cycle { "...".to_string() } else { self.__str__() };
        p.call_method1("text", (text,))?;
        Ok(())
    }
}
fn compile_regex_py(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<RegexPy> {
    let matcher = compile_regex(&pattern, case_sensitive, smart_case, false).map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(RegexPy { pattern, case_sensitive, smart_case, matcher })
}
#[pyfunction(name = "compile")]
fn compile_py(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<RegexPy> { compile_regex_py(pattern, case_sensitive, smart_case) }
#[pyfunction(name = "walk_base")]
fn walk_base_py(walk: WalkOptions, canonical: bool, walk_root_links: bool) -> PyResult<PathBuf> {
    resolve_roots(&walk.0, canonical, walk_root_links).map(|(_, base)| base).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction(name = "find")]
fn find_py(
    py: Python<'_>, walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool, timeout_ms: Option<u64>, walk_root_links: bool
) -> PyResult<(Vec<PathBuf>, bool)> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, ..FindOptions::default() };
    let iter = find_iter_with(&opts, walk_root_links).map_err(|e| PyValueError::new_err(e.to_string()))?;
    collect_stream_py(py, iter, |p| p, timeout_ms)
}
#[pyfunction(name = "search_text")]
fn search_text_py(matcher: PyRef<'_, RegexPy>, text: &str, path: &str, before_context: usize, after_context: usize) -> PyResult<Vec<SearchLinePy>> {
    search_text_core(path.to_string(), text, matcher.matcher.clone(), before_context, after_context, false)
        .map(|lines| lines.into_iter().map(SearchLinePy::from).collect()).map_err(|e| PyValueError::new_err(e.to_string()))
}
#[pyfunction(name = "search_path")]
fn search_path_py(
    matcher: PyRef<'_, RegexPy>, path: &str, display_path: Option<String>, before_context: usize, after_context: usize) -> PyResult<Vec<SearchLinePy>> {
    let path_buf = PathBuf::from(path);
    let display = display_path.unwrap_or_else(|| path_buf.to_string_lossy().replace('\\', "/"));
    search_path_core(&path_buf, display, matcher.matcher.clone(), before_context, after_context)
        .map(|lines| lines.into_iter().map(SearchLinePy::from).collect()).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction(name = "rg")]
fn rg_py(
    py: Python<'_>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    lnhash: bool, timeout_ms: Option<u64>) -> PyResult<(Vec<SearchLinePy>, bool)> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    let iter = rg_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    collect_stream_py(py, iter, move |l| search_line_py(l, lnhash), timeout_ms)
}

#[pyfunction(name = "block_search")]
fn block_search_py(
    py: Python<'_>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    timeout_ms: Option<u64>) -> PyResult<(Vec<BlockRow>, bool)> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    let iter = block_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    collect_stream_py(py, iter, block_row, timeout_ms)
}
#[pyfunction(name = "rg_iter")]
fn rg_iter_py(
    walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize, lnhash: bool
) -> PyResult<RgIterPy> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    rg_iter_core(&opts).map(|inner| RgIterPy { inner, display_lnhash: lnhash }).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyclass(name = "FindIter", unsendable)]
struct FindIterPy { inner: FindIter }
#[pymethods]
impl FindIterPy {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> { slf }
    fn __next__(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<Option<PathBuf>> { next_stream_py(py, &mut slf.inner) }
    fn cancel(&self) { self.inner.cancel(); }
    fn __repr__(&self) -> String { "FindIter(path stream)".to_string() }
}

#[pyfunction(name = "find_iter")]
fn find_iter_py(walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool) -> PyResult<FindIterPy> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, ..FindOptions::default() };
    find_iter_core(&opts).map(|inner| FindIterPy { inner }).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyclass(name = "AsyncHandle")]
struct AsyncHandlePy { cancel: Arc<AtomicBool> }

#[pymethods]
impl AsyncHandlePy { fn cancel(&self) { self.cancel.store(true, Ordering::Relaxed); } }

#[pyfunction(name = "find_async")]
fn find_async_py(cb: Py<PyAny>, walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool, timeout_ms: Option<u64>) -> PyResult<AsyncHandlePy> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, ..FindOptions::default() };
    let iter = find_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    Ok(stream_async(cb, iter, deadline, |py, paths, timed_out| Ok((paths, timed_out).into_pyobject(py)?.into_any().unbind())))
}

#[pyfunction(name = "find_iter_async")]
fn find_iter_async_py(cb: Py<PyAny>, batch_max: usize, walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool) -> PyResult<AsyncHandlePy> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, ..FindOptions::default() };
    let iter = find_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(stream_iter_async(cb, iter, batch_max, |py, paths| Ok(paths.into_pyobject(py)?.into_any().unbind())))
}

fn drain_stream<T>(iter: &mut StreamIter<T>, flag: &Arc<AtomicBool>, deadline: Option<Instant>) -> (Vec<T>, bool, Option<String>) {
    let mut rows = Vec::new();
    let (mut timed_out, mut err) = (false, None);
    loop {
        if flag.load(Ordering::Relaxed) { break; }
        let mut wait = Duration::from_millis(50);
        if let Some(d) = deadline {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                timed_out = true;
                iter.cancel();
                break;
            }
            wait = wait.min(left);
        }
        match iter.next_timeout(wait) {
            Ok(Ok(line)) => rows.push(line),
            Ok(Err(e)) => {
                if let Some(e) = worker_error(e) {
                    err = Some(e);
                    iter.cancel();
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    (rows, timed_out, err)
}

fn stream_async<T, C>(cb: Py<PyAny>, mut iter: StreamIter<T>, deadline: Option<Instant>, conv: C) -> AsyncHandlePy where T: Send + 'static,
    C: Fn(Python<'_>, Vec<T>, bool) -> PyResult<Py<PyAny>> + Send + 'static {
    let cancel = iter.cancel_flag();
    let flag = cancel.clone();
    thread::spawn(move || {
        let (rows, timed_out, err) = drain_stream(&mut iter, &flag, deadline);
        drop(iter);
        Python::attach(|py| {
            let _ = match err {
                Some(e) => cb.call1(py, (py.None(), e)),
                None => match conv(py, rows, timed_out) {
                    Ok(res) => cb.call1(py, (res, None::<String>)), Err(_) => cb.call1(py, (py.None(), "internal conversion error".to_string()))
                },
            };
        });
    });
    AsyncHandlePy { cancel }
}

fn stream_iter_async<T, C>(cb: Py<PyAny>, mut iter: StreamIter<T>, batch_max: usize, conv: C) -> AsyncHandlePy where T: Send + 'static,
    C: Fn(Python<'_>, Vec<T>) -> PyResult<Py<PyAny>> + Send + 'static {
    let cancel = iter.cancel_flag();
    let flag = cancel.clone();
    thread::spawn(move || {
        let mut err: Option<String> = None;
        loop {
            if flag.load(Ordering::Relaxed) { break; }
            let first = match iter.next_timeout(Duration::from_millis(50)) {
                Ok(Ok(line)) => line, Ok(Err(e)) => match worker_error(e) { Some(e) => { err = Some(e); break; } None => continue },
                Err(RecvTimeoutError::Disconnected) => break, Err(RecvTimeoutError::Timeout) => continue
            };
            let mut batch = vec![first];
            while batch.len() < batch_max {
                match iter.next_timeout(Duration::ZERO) {
                    Ok(Ok(line)) => batch.push(line), Ok(Err(e)) => { if let Some(e) = worker_error(e) { err = Some(e); break; } } Err(_) => break
                }
            }
            let failed = Python::attach(|py| match conv(py, batch) { Ok(res) => cb.call1(py, (res, None::<String>)).is_err(), Err(_) => true });
            if failed || err.is_some() { break; }
        }
        iter.cancel();
        drop(iter);
        Python::attach(|py| { let _ = cb.call1(py, (py.None(), err)); });
    });
    AsyncHandlePy { cancel }
}

#[pyfunction(name = "rg_async")]
fn rg_async_py(
    cb: Py<PyAny>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    lnhash: bool, timeout_ms: Option<u64>) -> PyResult<AsyncHandlePy> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    let iter = rg_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    Ok(stream_async(cb, iter, deadline, move |py, rows, timed_out| {
        let rows: Vec<SearchLinePy> = rows.into_iter().map(|l| search_line_py(l, lnhash)).collect();
        Ok((rows, timed_out).into_pyobject(py)?.into_any().unbind())
    }))
}

#[pyfunction(name = "block_search_async")]
fn block_search_async_py(
    cb: Py<PyAny>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    timeout_ms: Option<u64>) -> PyResult<AsyncHandlePy> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    let iter = block_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    Ok(stream_async(cb, iter, deadline, |py, rows, timed_out| {
        let rows: Vec<BlockRow> = rows.into_iter().map(block_row).collect();
        Ok((rows, timed_out).into_pyobject(py)?.into_any().unbind())
    }))
}

#[pyfunction(name = "rg_iter_async")]
fn rg_iter_async_py(
    cb: Py<PyAny>, batch_max: usize, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize,
    after_context: usize, lnhash: bool) -> PyResult<AsyncHandlePy> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    let iter = rg_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(stream_iter_async(cb, iter, batch_max, move |py, rows| {
        let rows: Vec<SearchLinePy> = rows.into_iter().map(|l| search_line_py(l, lnhash)).collect();
        Ok(rows.into_pyobject(py)?.into_any().unbind())
    }))
}

#[pyfunction(name = "panic_probe")]
fn panic_probe_py(py: Python<'_>, root: PathBuf, walk: bool) -> PyResult<()> {
    let walk_opts = WalkOptionsCore { roots: vec![root], ..WalkOptionsCore::default() };
    if walk {
        let opts = FindOptions { walk: walk_opts, panic_probe: true, ..FindOptions::default() };
        find(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    } else {
        let opts = RgOptions { walk: walk_opts, pattern: "panic_probe".to_string(), panic_probe: true, ..RgOptions::default() };
        let iter = rg_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
        collect_stream_py(py, iter, |l| search_line_py(l, false), None)?;
    }
    Ok(())
}

type BlockRow = (String, usize, u64, u64, String, String, String, String, Vec<SearchLinePy>);

fn block_row(block: SearchBlock) -> BlockRow {
    (block.path, block.block_index, block.start_line, block.end_line, block.start_lnhash, block.end_lnhash, block.kind.to_string(), block.source,
        block.matches.into_iter().map(SearchLinePy::from).collect())
}

type NbRow = (String, usize, String, String, String, String, Vec<SearchLinePy>, BTreeMap<String, String>);

fn nb_row(cell: NbCell) -> NbRow {
    (cell.path, cell.cell_index, cell.cell_id, cell.cell_type, cell.kind.to_string(), cell.source, cell.matches.into_iter().map(SearchLinePy::from).collect(),
        cell.nbdev)
}

#[pyclass(name = "NbIter", unsendable)]
struct NbIterPy { inner: NbIter }
#[pymethods]
impl NbIterPy {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> { slf }
    fn __next__(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<Option<NbRow>> { Ok(next_stream_py(py, &mut slf.inner)?.map(nb_row)) }
    fn cancel(&self) { self.inner.cancel(); }
    fn __repr__(&self) -> String { "NbIter(NbCell stream)".to_string() }
}

#[pyfunction(name = "nb_search")]
fn nb_search_py(
    py: Python<'_>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool,
    timeout_ms: Option<u64>) -> PyResult<(Vec<NbRow>, bool)> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline };
    let iter = nb_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    collect_stream_py(py, iter, nb_row, timeout_ms)
}

#[pyfunction(name = "nb_iter")]
fn nb_iter_py(walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool) -> PyResult<NbIterPy> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline };
    nb_iter_core(&opts).map(|inner| NbIterPy { inner }).map_err(|e| PyValueError::new_err(e.to_string()))
}

#[pyfunction(name = "nb_search_async")]
fn nb_search_async_py(
    cb: Py<PyAny>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool,
    timeout_ms: Option<u64>) -> PyResult<AsyncHandlePy> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline };
    let iter = nb_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    Ok(stream_async(cb, iter, deadline, |py, rows, timed_out| {
        let rows: Vec<NbRow> = rows.into_iter().map(nb_row).collect();
        Ok((rows, timed_out).into_pyobject(py)?.into_any().unbind())
    }))
}

#[pyfunction(name = "nb_iter_async")]
fn nb_iter_async_py(
    cb: Py<PyAny>, batch_max: usize, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> PyResult<AsyncHandlePy> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline };
    let iter = nb_iter_core(&opts).map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(stream_iter_async(cb, iter, batch_max, |py, rows| {
        let rows: Vec<NbRow> = rows.into_iter().map(nb_row).collect();
        Ok(rows.into_pyobject(py)?.into_any().unbind())
    }))
}

#[pyfunction(name = "nb_search_file")]
fn nb_search_file_py(
    pattern: &str, path: &str, display_path: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> PyResult<Vec<NbRow>> {
    let cells = nb_search_file(Path::new(path), display_path, pattern, case_sensitive, smart_case, cell_context, multiline)
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(cells.into_iter().map(nb_row).collect())
}

impl From<SearchLine> for SearchLinePy {
    fn from(line: SearchLine) -> Self {
        Self { kind: line.kind.as_str().to_string(), path: line.path, line_number: line.line_number, lnhash: line.lnhash, line: line.line,
            matches: line.matches.into_iter().map(|m| (m.start, m.end)).collect(), display_lnhash: false }
    }
}

fn search_line_py(line: SearchLine, display_lnhash: bool) -> SearchLinePy { SearchLinePy { display_lnhash, ..SearchLinePy::from(line) } }

#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("MAXLEN", MAXLEN)?;
    m.add_class::<SearchLinePy>()?;
    m.add_class::<RgIterPy>()?;
    m.add_class::<RegexPy>()?;
    m.add_function(wrap_pyfunction!(compile_py, m)?)?;
    m.add_function(wrap_pyfunction!(walk_base_py, m)?)?;
    m.add_function(wrap_pyfunction!(find_py, m)?)?;
    m.add_class::<FindIterPy>()?;
    m.add_function(wrap_pyfunction!(find_iter_py, m)?)?;
    m.add_function(wrap_pyfunction!(rg_py, m)?)?;
    m.add_function(wrap_pyfunction!(block_search_py, m)?)?;
    m.add_function(wrap_pyfunction!(rg_iter_py, m)?)?;
    m.add_function(wrap_pyfunction!(search_text_py, m)?)?;
    m.add_function(wrap_pyfunction!(search_path_py, m)?)?;
    m.add_function(wrap_pyfunction!(panic_probe_py, m)?)?;
    m.add_function(wrap_pyfunction!(nb_search_py, m)?)?;
    m.add_function(wrap_pyfunction!(nb_search_file_py, m)?)?;
    m.add_class::<NbIterPy>()?;
    m.add_function(wrap_pyfunction!(nb_iter_py, m)?)?;
    m.add_function(wrap_pyfunction!(nb_search_async_py, m)?)?;
    m.add_function(wrap_pyfunction!(nb_iter_async_py, m)?)?;
    m.add_class::<AsyncHandlePy>()?;
    m.add_function(wrap_pyfunction!(find_async_py, m)?)?;
    m.add_function(wrap_pyfunction!(find_iter_async_py, m)?)?;
    m.add_function(wrap_pyfunction!(rg_async_py, m)?)?;
    m.add_function(wrap_pyfunction!(block_search_async_py, m)?)?;
    m.add_function(wrap_pyfunction!(rg_iter_async_py, m)?)?;
    Ok(())
}
