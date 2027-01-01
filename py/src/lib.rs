use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyRuntimeWarning, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict};

use rgapi::{
    FindOptions, NbCell, NbOptions, RgApiError, RgOptions, SearchBlock, SearchKind, SearchLine, StreamIter, WalkOptions as WalkOptionsCore,
    block_iter as block_iter_core, compile_regex, find_iter as find_iter_core, is_ignored as is_ignored_core, nb_iter as nb_iter_core, nb_search_file,
    resolve_roots, rg_iter as rg_iter_core, search_path as search_path_core, search_text as search_text_core, spans_for,
};
use std::path::Path;

struct WalkOptions(WalkOptionsCore);

impl<'a, 'py> FromPyObject<'a, 'py> for WalkOptions {
    type Error = PyErr;
    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        Ok(Self(WalkOptionsCore { roots: obj.get_item("roots")?.extract()?, includes: obj.get_item("include")?.extract()?,
            excludes: obj.get_item("exclude")?.extract()?, exts: obj.get_item("ext")?.extract()?, path_re: obj.get_item("path_re")?.extract()?,
            skip_path_re: obj.get_item("skip_path_re")?.extract()?, skip_dirs: obj.get_item("skip_dir")?.extract()?,
            skip_dir_re: obj.get_item("skip_dir_re")?.extract()?, hidden: obj.get_item("hidden")?.extract()?, ignore: obj.get_item("ignore")?.extract()?,
            max_depth: obj.get_item("max_depth")?.extract()?, min_depth: obj.get_item("min_depth")?.extract()?,
            max_filesize: obj.get_item("max_filesize")?.extract()?, follow_links: obj.get_item("follow_links")?.extract()?,
            same_file_system: obj.get_item("same_file_system")?.extract()? }))
    }
}

/// One matched or context source line returned by `rg`, `rg_iter`, `rgstr`, `search_text`, or `search_path`.
#[pyclass(name = "SearchLine", eq)]
#[derive(Clone)]
struct SearchLinePy { inner: SearchLine, display_lnhash: bool }
impl PartialEq for SearchLinePy { fn eq(&self, other: &Self) -> bool { self.inner == other.inner } }

const MAXLEN: usize = 180; // Most characters shown per displayed line

fn preview(text: &str, width: usize) -> String {
    if text.chars().count() <= width { return text.to_string(); }
    format!("{}…", text.chars().take(width).collect::<String>())
}

#[pymethods]
impl SearchLinePy {
    /// Row role: `'match'`, `'before'`, `'after'`, or `'context'`.
    #[getter]
    fn kind(&self) -> &'static str { self.inner.kind.as_str() }
    /// Relative path label for the file (empty for `rgstr`).
    #[getter]
    fn path(&self) -> &str { &self.inner.path }
    /// 1-based line number in the file.
    #[getter]
    fn line_number(&self) -> u64 { self.inner.line_number }
    /// Hash-verified `lineno|hash|` address compatible with `exhash`.
    #[getter]
    fn lnhash(&self) -> String { self.inner.lnhash() }
    /// Line text without a trailing newline.
    #[getter]
    fn line(&self) -> &str { &self.inner.line }
    /// UTF-8 byte `(start, end)` match spans on `'match'` rows (empty on context rows).
    #[getter]
    fn matches(&self) -> Vec<(usize, usize)> { self.inner.matches.iter().map(|m| (m.start, m.end)).collect() }

    /// Return this row's fields (`kind`, `path`, `line_number`, `lnhash`, `line`, `matches`) as a plain `dict`.
    fn asdict(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let dict = PyDict::new(py);
        dict.set_item("kind", self.kind())?;
        dict.set_item("path", self.path())?;
        dict.set_item("line_number", self.line_number())?;
        dict.set_item("lnhash", self.lnhash())?;
        dict.set_item("line", self.line())?;
        dict.set_item("matches", self.matches())?;
        Ok(dict.unbind())
    }

    fn __repr__(&self) -> String {
        format!(
            "SearchLine(kind={:?}, path={:?}, line_number={}, lnhash={:?}, line={:?}, matches={:?})", self.kind(), self.path(), self.line_number(),
            self.lnhash(), self.line(), self.matches()
        )
    }
    fn __str__(&self) -> String {
        let sep = if self.inner.kind == SearchKind::Match { ":" } else { "-" };
        let prefix = if self.inner.path.is_empty() { String::new() } else { format!("{}{}", self.inner.path, sep) };
        if self.display_lnhash { format!("{}{}{}", prefix, self.lnhash(), preview(&self.inner.line, MAXLEN)) }
        else { format!("{}{}{}{}", prefix, self.inner.line_number, sep, preview(&self.inner.line, MAXLEN)) }
    }
    fn _repr_pretty_(&self, p: &Bound<'_, PyAny>, cycle: bool) -> PyResult<()> {
        let text = if cycle { "...".to_string() } else { self.__str__() };
        p.call_method1("text", (text,))?;
        Ok(())
    }
}
/// Lazy iterator of the rows that a search finds, such as the `SearchLine` rows of `rg_iter`.
#[pyclass(name = "RgIter", unsendable)]
struct RowIter { next: Box<dyn FnMut(Python<'_>) -> PyResult<Option<Py<PyAny>>>>, cancel: Arc<AtomicBool> }

impl RowIter {
    fn new<T: Send + 'static, R: for<'py> IntoPyObject<'py>>(mut iter: StreamIter<T>, row: impl Fn(T) -> R + 'static) -> Self {
        let cancel = iter.cancel_flag();
        Self { next: Box::new(move |py| next_item(py, &mut iter, None)?.ok().map(|item| row(item).into_py_any(py)).transpose()), cancel }
    }
}

#[pymethods]
impl RowIter {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> { slf }
    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> { (self.next)(py) }
    /// Stop the background Rust search worker early without exhausting the iterator.
    fn cancel(&self) { self.cancel.store(true, Ordering::Relaxed); }
    fn __repr__(&self) -> &str { "RgIter(row stream)" }
}

fn value_error(error: impl ToString) -> PyErr { PyValueError::new_err(error.to_string()) }

/// Warn about a path that a walk skipped because it couldn't read it, as ripgrep reports such a path. Any other error raises `ValueError`.
fn skip_or_raise(py: Python<'_>, err: RgApiError) -> PyResult<()> {
    if !err.is_skipped() { return Err(value_error(err)); }
    PyErr::warn(py, py.get_type::<PyRuntimeWarning>().as_any(), &std::ffi::CString::new(err.to_string())?, 1)
}

/// `skip_or_raise` on a worker thread. Gives the message of an error that ends the stream, or `None` when the walk only skipped a path.
fn worker_error(err: RgApiError) -> Option<String> {
    if !err.is_skipped() { return Some(err.to_string()); }
    Python::attach(|py| skip_or_raise(py, err).err().map(|e| e.to_string()))
}

/// How long to wait for a row before checking for Ctrl-C or a cancelled search.
const TICK: Duration = Duration::from_millis(50);

/// The next item, or how the wait for it ended: `Disconnected` at the end of the stream, or `Timeout` at the deadline.
fn next_item<T: Send>(py: Python<'_>, iter: &mut StreamIter<T>, deadline: Option<Instant>) -> PyResult<Result<T, RecvTimeoutError>> {
    loop {
        if let Err(err) = py.check_signals() { iter.cancel(); return Err(err); }
        match py.detach(|| iter.poll(TICK, deadline)) {
            Ok(Some(Ok(item))) => return Ok(Ok(item)), Ok(Some(Err(err))) => skip_or_raise(py, err)?, Ok(None) => (), Err(end) => return Ok(Err(end))
        }
    }
}

/// Where an async search sends its rows: a Python function, and the most rows for each call. Without a maximum, one call gets every row.
type Callback = (Py<PyAny>, Option<usize>);

/// Run a search. Returns its rows and whether the deadline cut it short, or with `callback`, a handle to the thread that sends them there.
fn deliver<'py, T: Send + 'static, R: for<'a> IntoPyObject<'a>>(
    py: Python<'py>, iter: Result<StreamIter<T>, RgApiError>, row: impl Fn(T) -> R + Send + 'static, timeout_ms: Option<u64>, callback: Option<Callback>
) -> PyResult<Bound<'py, PyAny>> {
    let mut iter = iter.map_err(value_error)?;
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    if let Some((cb, batch_max)) = callback {
        let handle = AsyncHandlePy { cancel: iter.cancel_flag() };
        thread::spawn(move || send_rows(&cb, iter, batch_max, deadline, row));
        return handle.into_bound_py_any(py);
    }
    let mut rows = Vec::new();
    loop {
        match next_item(py, &mut iter, deadline)? {
            Ok(item) => rows.push(row(item)), Err(end) => return (rows, end == RecvTimeoutError::Timeout).into_bound_py_any(py)
        }
    }
}

/// Call `cb(rows, timed_out, error)` for each batch of rows. The last call sets `timed_out` or `error`, unless the search was cancelled.
fn send_rows<T, R: for<'py> IntoPyObject<'py>>(
    cb: &Py<PyAny>, mut iter: StreamIter<T>, batch_max: Option<usize>, deadline: Option<Instant>, row: impl Fn(T) -> R) {
    let cancel = iter.cancel_flag();
    let mut rows = Vec::new();
    let send = |rows: Vec<R>, timed_out: Option<bool>, err: Option<String>| Python::attach(|py| cb.call1(py, (rows, timed_out, err)).is_ok());
    let (timed_out, err) = loop {
        if cancel.load(Ordering::Relaxed) { return; }
        // A batch waits for its first row, then takes the rows that are ready.
        let started = batch_max.is_some() && !rows.is_empty();
        let full = match iter.poll(if started { Duration::ZERO } else { TICK }, deadline) {
            Ok(Some(Ok(item))) => { rows.push(row(item)); batch_max.is_some_and(|n| rows.len() >= n) }
            Ok(Some(Err(err))) => { if let Some(err) = worker_error(err) { break (None, Some(err)); } false } Ok(None) => started,
            Err(end) => break (Some(end == RecvTimeoutError::Timeout), None)
        };
        if full && !send(std::mem::take(&mut rows), None, None) { return; }
    };
    drop(iter);
    send(rows, timed_out, err);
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
    #[pyo3(get)] smart_case: bool, matcher: rgapi::RegexMatcher,
}
#[pymethods]
impl RegexPy {
    /// Compile `pattern` into a reusable `Regex` matcher.
    #[new]
    #[pyo3(signature = (pattern, case_sensitive=None, smart_case=false))]
    fn new(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<Self> { compile_regex_py(pattern, case_sensitive, smart_case) }
    /// Return `True` if any line in `text` matches this pattern.
    fn is_match(&self, text: &str) -> PyResult<bool> { self.matcher.is_match_str(text).map_err(value_error) }
    /// Return UTF-8 byte `(start, end)` match spans across `text`.
    fn finditer(&self, text: &str) -> PyResult<Vec<(usize, usize)>> {
        spans_for(&self.matcher, text).map(|spans| spans.into_iter().map(|m| (m.start, m.end)).collect()).map_err(value_error)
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
}
fn compile_regex_py(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<RegexPy> {
    let matcher = compile_regex(&pattern, case_sensitive, smart_case, false).map_err(value_error)?;
    Ok(RegexPy { pattern, case_sensitive, smart_case, matcher })
}
#[pyfunction(name = "compile")]
fn compile_py(pattern: String, case_sensitive: Option<bool>, smart_case: bool) -> PyResult<RegexPy> { compile_regex_py(pattern, case_sensitive, smart_case) }
#[pyfunction(name = "walk_base")]
fn walk_base_py(walk: WalkOptions, canonical: bool, walk_root_links: bool) -> PyResult<PathBuf> {
    resolve_roots(&walk.0, canonical, walk_root_links).map(|(_, base)| base).map_err(value_error)
}

#[pyfunction(name = "is_ignored")]
fn is_ignored_py(path: PathBuf) -> PyResult<bool> { is_ignored_core(&path).map_err(value_error) }

#[pyfunction(name = "find", signature = (walk, pattern, files, dirs, links=true, timeout_ms=None, walk_root_links=false, callback=None))]
fn find_py<'py>(
    py: Python<'py>, walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool, links: bool, timeout_ms: Option<u64>, walk_root_links: bool,
    callback: Option<Callback>) -> PyResult<Bound<'py, PyAny>> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, links, walk_root_links, ..FindOptions::default() };
    deliver(py, find_iter_core(&opts), |path| path, timeout_ms, callback)
}
#[pyfunction(name = "search_text")]
fn search_text_py(matcher: PyRef<'_, RegexPy>, text: &str, path: &str, before_context: usize, after_context: usize) -> PyResult<Vec<SearchLinePy>> {
    search_text_core(path.to_string(), text, &matcher.matcher, before_context, after_context).map(|lines| lines.into_iter().map(SearchLinePy::from).collect())
        .map_err(value_error)
}
#[pyfunction(name = "search_path")]
fn search_path_py(
    matcher: PyRef<'_, RegexPy>, path: &str, display_path: Option<String>, before_context: usize, after_context: usize) -> PyResult<Vec<SearchLinePy>> {
    let path_buf = PathBuf::from(path);
    let display = display_path.unwrap_or_else(|| path_buf.to_string_lossy().replace('\\', "/"));
    search_path_core(&path_buf, display, &matcher.matcher, before_context, after_context).map(|lines| lines.into_iter().map(SearchLinePy::from).collect())
        .map_err(value_error)
}

#[pyfunction(name = "rg", signature = (walk, pattern, case_sensitive, smart_case, before_context, after_context, lnhash, timeout_ms=None, max_count=None, callback=None))]
fn rg_py<'py>(
    py: Python<'py>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    lnhash: bool, timeout_ms: Option<u64>, max_count: Option<usize>, callback: Option<Callback>) -> PyResult<Bound<'py, PyAny>> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, max_count };
    deliver(py, rg_iter_core(&opts), move |line| search_line_py(line, lnhash), timeout_ms, callback)
}

#[pyfunction(name = "block_search", signature = (walk, pattern, case_sensitive, smart_case, before_context, after_context, timeout_ms=None, callback=None))]
fn block_search_py<'py>(
    py: Python<'py>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize,
    timeout_ms: Option<u64>, callback: Option<Callback>) -> PyResult<Bound<'py, PyAny>> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, ..RgOptions::default() };
    deliver(py, block_iter_core(&opts), block_row, timeout_ms, callback)
}
#[pyfunction(name = "rg_iter", signature = (walk, pattern, case_sensitive, smart_case, before_context, after_context, lnhash, max_count=None))]
fn rg_iter_py(
    walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, before_context: usize, after_context: usize, lnhash: bool,
    max_count: Option<usize>) -> PyResult<RowIter> {
    let opts = RgOptions { walk: walk.0, pattern, case_sensitive, smart_case, before_context, after_context, max_count };
    Ok(RowIter::new(rg_iter_core(&opts).map_err(value_error)?, move |line| search_line_py(line, lnhash)))
}

#[pyfunction(name = "find_iter", signature = (walk, pattern, files, dirs, links=true))]
fn find_iter_py(walk: WalkOptions, pattern: Option<String>, files: bool, dirs: bool, links: bool) -> PyResult<RowIter> {
    let opts = FindOptions { walk: walk.0, pattern, files, dirs, links, ..FindOptions::default() };
    Ok(RowIter::new(find_iter_core(&opts).map_err(value_error)?, |path| path))
}

#[pyclass(name = "AsyncHandle")]
struct AsyncHandlePy { cancel: Arc<AtomicBool> }

#[pymethods]
impl AsyncHandlePy { fn cancel(&self) { self.cancel.store(true, Ordering::Relaxed); } }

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

#[pyfunction(name = "nb_search", signature = (walk, pattern, case_sensitive, smart_case, cell_context, multiline, timeout_ms=None, callback=None))]
fn nb_search_py<'py>(
    py: Python<'py>, walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool,
    timeout_ms: Option<u64>, callback: Option<Callback>) -> PyResult<Bound<'py, PyAny>> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline, ..NbOptions::default() };
    deliver(py, nb_iter_core(&opts), nb_row, timeout_ms, callback)
}

#[pyfunction(name = "nb_iter")]
fn nb_iter_py(walk: WalkOptions, pattern: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool) -> PyResult<RowIter> {
    let opts = NbOptions { walk: walk.0, pattern, case_sensitive, smart_case, cell_context, multiline, ..NbOptions::default() };
    Ok(RowIter::new(nb_iter_core(&opts).map_err(value_error)?, nb_row))
}

#[pyfunction(name = "nb_search_file")]
fn nb_search_file_py(
    pattern: &str, path: &str, display_path: String, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> PyResult<Vec<NbRow>> {
    let cells = nb_search_file(Path::new(path), display_path, pattern, case_sensitive, smart_case, cell_context, multiline).map_err(value_error)?;
    Ok(cells.into_iter().map(nb_row).collect())
}

impl From<SearchLine> for SearchLinePy { fn from(inner: SearchLine) -> Self { Self { inner, display_lnhash: false } } }

fn search_line_py(inner: SearchLine, display_lnhash: bool) -> SearchLinePy { SearchLinePy { inner, display_lnhash } }

#[pymodule]
mod _core {
    #[pymodule_export]
    use super::{
        AsyncHandlePy, RegexPy, RowIter, SearchLinePy, block_search_py, compile_py, find_iter_py, find_py, is_ignored_py, nb_iter_py, nb_search_file_py,
        nb_search_py, rg_iter_py, rg_py, search_path_py, search_text_py, walk_base_py,
    };
    #[pymodule_export] const MAXLEN: usize = super::MAXLEN;
}
