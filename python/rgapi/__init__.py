r"""Synchronous and asynchronous ripgrep-style file walking and regex text search.

`rgapi` runs ripgrep's directory walker and fancy-regex engine in process on Rust threads. All walk and search functions accept the shared filter parameters (`glob`, `include`, `exclude`, `ext`, `hidden`, `ignore`, `max_depth`, `min_depth`, `max_filesize`, `follow_links`, `same_file_system`, `path_re`, `skip_path_re`, `skip_dir`, `skip_dir_re`). Invalid patterns or backtracking-limit failures raise `ValueError`, and unreadable paths emit a `RuntimeWarning` and are skipped.

```{python}
hits = rgstr(r"error:\s+(\w+)", "ok\nerror: timeout\ndone\n", context=1)
assert len(hits) == 3 and hits[1].kind == "match"
```
"""
# - order: 1
# - title: File discovery and search

from __future__ import annotations

import asyncio, re
from contextlib import aclosing
from datetime import datetime
from stat import S_ISLNK, filemode

from os import PathLike, fspath
from pathlib import Path
from fastcore.meta import delegates

from . import _core


class _Results(list):
    "List with `stop_reason`/`complete` truncation tracking and text display."
    stop_reason = None # `None` when complete; `"max_results"` or `"timeout"` when truncated
    @property
    def complete(self): return self.stop_reason is None
    def _repr_pretty_(self, p, cycle): p.text("..." if cycle else str(self))


MAX_REPR = 200 # Most rows shown by a `PathResults` repr
MAXLEN = _core.MAXLEN # Most source characters shown per displayed block, cell, or line (defined in `src/python.rs`)

def _hsize(n):
    "Human-readable size, `ls -lh` style"
    for u in "BKMGTP":
        if n < 1024 or u == "P": break
        n /= 1024
    return f"{n:.0f}" if u == "B" else f"{n:.1f}{u}"


def _preview(text, maxlen=MAXLEN):
    text = re.sub(r"\n(?:\s*\n)*", "¶", text.rstrip("\n"))
    return text if len(text) <= maxlen else text[:maxlen] + "…"


def _listify(value):
    if value is None: return []
    if isinstance(value, str): return [value]
    return list(value)
def _fs_path(path): return str(Path(path).expanduser())
def _display_path(path): return None if path is None else fspath(path)
def _filters(glob=None, include=None, exclude=None, ext=None):
    exts = [f"*.{str(s).lstrip('.')}" for s in _listify(ext)]
    return _listify(include) + _listify(glob), _listify(exclude), exts


def _context(context, before_context, after_context):
    if context: return context, context
    return before_context, after_context


def _walk_args(
    glob:str|list|None=None, # Include glob or globs; alias for `include`
    include:str|list|None=None, # Include glob or globs, e.g. `*.py`
    exclude:str|list|None=None, # Exclude glob or globs, e.g. `test_*.py`
    ext:str|list|None=None, # Extension or extensions to require, without needing `*.`; ANDs with `include`/`glob`
    hidden:bool=False, # Include hidden files and directories
    ignore:bool=True, # Respect `.gitignore` and other ignore files
    max_depth:int|None=None, # Maximum directory depth to descend
    min_depth:int|None=None, # Minimum depth for returned/searched paths
    max_filesize:int|None=None, # Skip files larger than this many bytes
    follow_links:bool=False, # Follow symbolic links while walking
    same_file_system:bool=False, # Do not cross filesystem boundaries
    path_re:str|None=None, # Regex that relative paths must match
    skip_path_re:str|None=None, # Regex for relative paths to skip
    skip_dir:str|list|None=None, # Directory glob or globs to prune
    skip_dir_re:str|None=None, # Directory regex used to prune traversal
):
    "`_core` walk options from the shared walk parameters. Delegators pass their `**kwargs` here whole."
    include, exclude, exts = _filters(glob, include, exclude, ext)
    return dict(includes=include, excludes=exclude, exts=exts, hidden=hidden, ignore=ignore, max_depth=max_depth, min_depth=min_depth,
        max_filesize=max_filesize, follow_links=follow_links, same_file_system=same_file_system, path_re=path_re, skip_path_re=skip_path_re,
        skip_dirs=_listify(skip_dir), skip_dir_re=skip_dir_re)

def _walk(root, **kwargs):
    "`_core` walk options for `root`, which is one path or an iterable of paths, and the shared walk parameters"
    roots = [root] if isinstance(root, (str, PathLike)) else root
    return dict(roots=[Path(r).expanduser() for r in roots], **_walk_args(**kwargs))

def _find(root, pattern=None, files=True, dirs=False, timeout_ms=None, show_target=False, root_links=False, **kwargs):
    "Collected `_core.find` results as `PathResults`. `root_links` walks a root link to a directory, as `ls` does."
    w = _walk(root, **kwargs)
    paths, timed_out = _core.find(w, pattern, files, dirs, timeout_ms, root_links)
    return _mk_results(PathResults, paths, False, timed_out, root=_core.walk_base(w, False, root_links), show_target=show_target)

"""## Discovering files

`fd` walks recursively respecting `.gitignore` and returns absolute `Path` objects in a `PathResults` list. `ls` lists one level with ignore rules disabled and directories included. Use `fd_iter` to stream paths lazily and stop early.
"""


@delegates(_walk_args)
def fd(
    pattern:str|None=None, # Smart-case regex matched against each basename
    root:str|Path|list=".", # Directory or file to walk, or a list of them (expands `~`)
    files:bool=True, # Include files in results
    dirs:bool=False, # Include directories in results
    show_target:bool=False, # Append `-> target` to symlink rows in the display
    timeout_ms:int|None=None, # Cancel the walk after this long and return partial results
    **kwargs
) -> PathResults:
    """Find absolute Paths with fd-style filters and gitignore support.

    Filename/path regexes support backreferences and lookaround, matching the full name/path. Regex errors raise `ValueError`."""
    return _find(root, pattern, files, dirs, timeout_ms, show_target, **kwargs)
@delegates(fd)
def ls(
    root:str|Path|list=".", # Directory or file to list, or a list of them (expands `~`)
    pattern:str|None=None, # Smart-case regex matched against each basename
    hidden:bool=False, # Include hidden files and directories, like `ls -a`
    dirs:bool=True, # Include directories in results
    max_depth:int|None=1, # Directory depth to list; 1 lists just `root`
    ignore:bool=False, # Respect `.gitignore` and other ignore files
    **kwargs
) -> PathResults:
    "List a directory like `ls`: one level, directories included, ignore rules off, sorted by name. A root link to a directory lists that directory, with paths under the link."
    res = _find(root, pattern, dirs=dirs, root_links=True, hidden=hidden, max_depth=max_depth, ignore=ignore, **kwargs)
    res.sort()
    return res


@delegates(_walk_args)
def fd_iter(
    pattern:str|None=None, # Smart-case regex matched against each basename
    root:str|Path|list=".", # Directory or file to walk, or a list of them (expands `~`)
    files:bool=True, # Include files in results
    dirs:bool=False, # Include directories in results
    **kwargs
):
    "Walk lazily, yielding absolute Paths; early exit stops the walk."
    w = _walk(root, **kwargs)
    base = _core.walk_base(w, False, False)
    return (base/p for p in _core.find_iter(w, pattern, files, dirs))



async def _acall(fn, *args):
    "Run a `_core` async op: settle a Future from its callback; cancel the op if abandoned"
    loop = asyncio.get_running_loop()
    fut = loop.create_future()
    def cb(res, err):
        def settle():
            if fut.done(): return
            if err is None: fut.set_result(res)
            else: fut.set_exception(ValueError(err))
        try: loop.call_soon_threadsafe(settle)
        except RuntimeError: pass
    h = fn(cb, *args)
    try: return await fut
    finally:
        if not fut.done() or fut.cancelled(): h.cancel()





def _cap_rows(rows, n):
    "First `n` match rows from `rows` (with their context rows), and whether more matches existed"
    if n is None: return rows, False
    res,seen,pending = [],0,[]
    for row in rows:
        if row.kind == "match":
            seen += 1
            if seen > n: return res, True
            res += pending
            pending = []
            res.append(row)
        elif row.kind == "before": pending.append(row)
        else: res.append(row)
    return res, False


def _mk_results(cls, items, capped, timed_out, **kwargs):
    res = cls(items, **kwargs)
    if capped: res.stop_reason = "max_results"
    elif timed_out: res.stop_reason = "timeout"
    return res


def _paths_reduce(rows, w, max_results, timed_out=False):
    "Unique matched paths as `PathResults` from rows with `kind`/`path`, capped at `max_results`"
    seen,res,capped = set(),[],False
    for row in rows:
        if row.kind != "match" or row.path in seen: continue
        if max_results is not None and len(res) == max_results:
            capped = True
            break
        seen.add(row.path)
        res.append(row.path)
    return _mk_results(PathResults, res, capped, timed_out, root=_core.walk_base(w, True, False))

def _rg_checks(paths, count, max_results, timeout_ms, summary):
    "Reject `rg`/`rga` result options that can't combine"
    assert count in (False, True, "file"), "count is True, False or 'file'"
    assert not (paths and count), "paths and count are mutually exclusive"
    assert not (count and max_results), "count and max_results are mutually exclusive"
    assert not (count and timeout_ms is not None), "count and timeout_ms are mutually exclusive"
    assert not (summary and count), "summary and count are mutually exclusive"
    assert not (summary and paths), "summary and paths are mutually exclusive"

def _counted(rows, count):
    "The total of `rows`' match spans, or for `count='file'` a dict from each file's label to its total, sorted by label"
    if count != "file": return sum(len(r.matches) for r in rows if r.kind == "match")
    res = {}
    for r in rows:
        if r.kind == "match": res[r.path] = res.get(r.path, 0) + len(r.matches)
    return dict(sorted(res.items()))

def _rg_post(rows, paths, count, max_results, timed_out, w):
    "Reduce collected rows to the requested `rg`/`rga` result form"
    if count: return _counted(rows, count)
    if not paths: return _mk_results(SearchResults, *_cap_rows(rows, max_results), timed_out)
    return _paths_reduce(rows, w, max_results, timed_out)



"""## Searching text

`rg` searches files in parallel using fancy-regex patterns (supporting lookaround and backreferences) and returns `SearchResults` of `SearchLine` rows, or `BlockResults` when `summary=True`. Pass `lnhashs=True` for `exhash`-compatible line addresses, or use `rgstr` to search an in-memory string.
"""


@delegates(_walk_args)
def rg(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    before_context:int=0, # Lines of context before each match, like `rg -B`
    after_context:int=0, # Lines of context after each match, like `rg -A`
    context:int=0, # Sets both before and after context, like `rg -C`
    paths:bool=False, # Return unique matched paths instead of rows
    count:bool|str=False, # Return the total match span count, or with `"file"` a dict of each file's count, instead of rows
    max_results:int|None=None, # Stop after this many matching rows; context rows of kept matches are included
    lnhashs:bool=False, # Show `lineno|hash|` addresses instead of line numbers in row display
    timeout_ms:int|None=None, # Cancel the search after this long and return partial results
    summary:bool=False, # Return one pilcrow-joined line per blank-line-delimited block?
    maxlen:int=MAXLEN, # Maximum source characters per displayed block
    **kwargs
):
    """Search files and return `SearchResults`, matched paths, or match counts; `lnhashs=True` shows exhash-style addresses.

    Patterns support backreferences and lookaround, confined to individual lines. Compilation or backtracking-limit failures raise `ValueError`. Timeouts request cancellation but do not interrupt a regex evaluation already in progress.

    `summary=True` returns one `SearchBlock` per block of lines separated by blank or whitespace-only lines, however many matches it holds, and `context` then counts blocks. Summary mode can't combine with `paths` or `count`, and with `lnhashs=True` shows each block's boundary addresses. `^` and `$` anchor each line, and a line ends at LF or CRLF. Patterns containing a newline or carriage return are rejected. Row `path` fields are labels relative to the root, or to the common ancestor of several roots. Each row has `asdict()`. A symlink named as `root` is followed."""
    _rg_checks(paths, count, max_results, timeout_ms, summary)
    before_context, after_context = _context(context, before_context, after_context)
    w = _walk(root, **kwargs)
    args = (w, pattern, case_sensitive, smart_case, before_context, after_context)
    if summary:
        rows,timed_out = _core.block_search(*args, timeout_ms)
        return _block_post(rows, max_results, before_context, after_context, timed_out, maxlen, lnhashs)
    if count: return _counted(_core.rg_iter(*args, False), count)
    if paths and timeout_ms is None: return _paths_reduce(_core.rg_iter(*args, False), w, max_results)
    rows, timed_out = _core.rg(*args, lnhashs, timeout_ms)
    return _rg_post(rows, paths, False, max_results, timed_out, w)


@delegates(_walk_args)
def rg_iter(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    before_context:int=0, # Lines of context before each match, like `rg -B`
    after_context:int=0, # Lines of context after each match, like `rg -A`
    context:int=0, # Sets both before and after context, like `rg -C`
    lnhashs:bool=False, # Show `lineno|hash|` addresses instead of line numbers in row display
    **kwargs
) -> RgIter:
    "Search files lazily, yielding `SearchLine` rows; `lnhashs=True` shows exhash-style addresses."
    before_context, after_context = _context(context, before_context, after_context)
    return _core.rg_iter(_walk(root, **kwargs), pattern, case_sensitive, smart_case, before_context, after_context, lnhashs)
def compile(
    pattern:str, # Regex pattern to compile
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False # Match `rg --smart-case` behavior
) -> Regex:
    """Compile a line-oriented fancy-regex matcher, supporting backreferences and lookaround.

    `is_match` and `finditer` search each line independently; match offsets are UTF-8 bytes. Compilation or backtracking-limit failures raise `ValueError`."""
    return _core.compile(pattern, case_sensitive=case_sensitive, smart_case=smart_case)
def search_text(
    matcher:Regex, # Compiled `Regex` from `compile()`
    text:str, # Text to search
    path:str|Path="<text>", # Path label stored in results
    before_context:int=0, # Lines of context before each match
    after_context:int=0, # Lines of context after each match
    context:int=0 # Sets both before and after context, like `rg -C`
) -> SearchResults:
    "Search an in-memory string with a compiled matcher."
    before_context, after_context = _context(context, before_context, after_context)
    return SearchResults(_core.search_text(matcher, text, _display_path(path), before_context, after_context))


@delegates(search_text, but=['path'])
def rgstr(
    pattern:str, # Regex pattern to search for
    text:str, # Text to search
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    **kwargs
) -> SearchResults:
    "Search text already in hand, like `rg` on a string: no path label, no separate `compile`."
    return search_text(compile(pattern, case_sensitive=case_sensitive, smart_case=smart_case), text, path="", **kwargs)


def search_path(
    matcher:Regex, # Compiled `Regex` from `compile()`
    path:str|Path, # File path to search (expands `~`)
    display_path:str|Path|None=None, # Path stored in results; defaults to `path`
    before_context:int=0, # Lines of context before each match
    after_context:int=0, # Lines of context after each match
    context:int=0 # Sets both before and after context, like `rg -C`
) -> SearchResults:
    "Search one file with a compiled matcher."
    before_context, after_context = _context(context, before_context, after_context)
    return SearchResults(_core.search_path(matcher, _fs_path(path), _display_path(display_path), before_context, after_context))
"""## Async discovery and search

`fda`, `fda_iter`, `rga`, and `rga_iter` offload directory walking and searching to Rust worker threads so an asyncio event loop stays responsive. Breaking out of an async iterator cancels the Rust worker.
"""


@delegates(fd)
async def fda(
    pattern:str|None=None, # Smart-case regex matched against each basename
    root:str|Path|list=".", # Directory or file to walk, or a list of them (expands `~`)
    files:bool=True, # Include files in results
    dirs:bool=False, # Include directories in results
    show_target:bool=False, # Append `-> target` to symlink rows in the display
    timeout_ms:int|None=None, # Cancel the walk after this long and return partial results
    **kwargs
) -> PathResults:
    "Async `fd`: find paths on Rust threads without blocking the event loop."
    w = _walk(root, **kwargs)
    paths, timed_out = await _acall(_core.find_async, w, pattern, files, dirs, timeout_ms)
    return _mk_results(PathResults, paths, False, timed_out, root=_core.walk_base(w, False, False), show_target=show_target)


@delegates(_walk_args)
async def fda_iter(
    pattern:str|None=None, # Smart-case regex matched against each basename
    root:str|Path|list=".", # Directory or file to walk, or a list of them (expands `~`)
    files:bool=True, # Include files in results
    dirs:bool=False, # Include directories in results
    batch_max:int=512, # Largest batch of paths delivered to the event loop at once
    **kwargs
):
    "Async `fd_iter`: yield absolute Paths; early exit stops the walk."
    w = _walk(root, **kwargs)
    base = _core.walk_base(w, False, False)
    async with aclosing(_abatches(_core.find_iter_async, batch_max, w, pattern, files, dirs)) as batches:
        async for paths in batches:
            for p in paths: yield base/p


@delegates(_walk_args)
async def rga(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    before_context:int=0, # Lines of context before each match, like `rg -B`
    after_context:int=0, # Lines of context after each match, like `rg -A`
    context:int=0, # Sets both before and after context, like `rg -C`
    paths:bool=False, # Return unique matched paths instead of rows
    count:bool|str=False, # Return the total match span count, or with `"file"` a dict of each file's count, instead of rows
    max_results:int|None=None, # Stop after this many matching rows; context rows of kept matches are included
    lnhashs:bool=False, # Show `lineno|hash|` addresses instead of line numbers in row display
    timeout_ms:int|None=None, # Cancel the search after this long and return partial results
    summary:bool=False, # Return one pilcrow-joined line per blank-line-delimited block?
    maxlen:int=MAXLEN, # Maximum source characters per displayed block
    **kwargs
):
    "Async `rg`: search on Rust threads without blocking the event loop."
    _rg_checks(paths, count, max_results, timeout_ms, summary)
    before_context, after_context = _context(context, before_context, after_context)
    w = _walk(root, **kwargs)
    args = (w, pattern, case_sensitive, smart_case, before_context, after_context)
    if summary:
        rows,timed_out = await _acall(_core.block_search_async, *args, timeout_ms)
        return _block_post(rows, max_results, before_context, after_context, timed_out, maxlen, lnhashs)
    rows, timed_out = await _acall(_core.rg_async, *args, lnhashs, timeout_ms)
    return _rg_post(rows, paths, count, max_results, timed_out, w)



async def _abatches(fn, *args):
    "Drive a `_core` *_iter_async op, yielding delivered row batches; cancel the op on early exit"
    loop = asyncio.get_running_loop()
    q = asyncio.Queue()
    def cb(rows, err):
        try: loop.call_soon_threadsafe(q.put_nowait, (rows, err))
        except RuntimeError: pass
    h = fn(cb, *args)
    try:
        while True:
            rows, err = await q.get()
            if err is not None: raise ValueError(err)
            if rows is None: return
            yield rows
    finally: h.cancel()


@delegates(_walk_args)
async def rga_iter(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    before_context:int=0, # Lines of context before each match, like `rg -B`
    after_context:int=0, # Lines of context after each match, like `rg -A`
    context:int=0, # Sets both before and after context, like `rg -C`
    lnhashs:bool=False, # Show `lineno|hash|` addresses instead of line numbers in row display
    batch_max:int=512, # Largest batch of rows delivered to the event loop at once
    **kwargs
):
    "Async `rg_iter`: yield `SearchLine` rows as they are found; early exit cancels the search."
    before_context, after_context = _context(context, before_context, after_context)
    async with aclosing(_abatches(_core.rg_iter_async, batch_max, _walk(root, **kwargs), pattern,
        case_sensitive, smart_case, before_context, after_context, lnhashs)) as batches:
        async for rows in batches:
            for row in rows: yield row

"""## Result types and iterators"""


class PathResults(_Results):
    """Absolute `Path` objects with root-relative plain and `ls -l`-style displays.

    The display is an ls-style table capped at `MAX_REPR` names. `str(res)` gives one root-relative name per line, and `list(res)` the absolute Paths. Slices keep the display root and completion status."""
    def __init__(self, paths=(), root=".", show_target=False):
        self.root,self.show_target = Path(root).absolute(),show_target
        super().__init__(self.root/p for p in paths)
    def __getitem__(self, key):
        res = super().__getitem__(key)
        if not isinstance(key, slice): return res
        res = PathResults(res, self.root, self.show_target)
        res.stop_reason = self.stop_reason
        return res
    def __str__(self): return "\n".join(p.relative_to(self.root).as_posix() for p in self)
    def _line(self, path):
        name = path.relative_to(self.root).as_posix()
        try:
            st = path.lstat()
            tgt = f" -> {path.readlink()}" if self.show_target and S_ISLNK(st.st_mode) else ""
        except OSError: return f"{'?':10} {'?':>7} {'?':16} {name}"
        mtime = datetime.fromtimestamp(st.st_mtime)
        return f"{filemode(st.st_mode)} {_hsize(st.st_size):>7} {mtime:%Y-%m-%d %H:%M} {name}{tgt}"
    def __repr__(self):
        res = [self._line(p) for p in self[:MAX_REPR]]
        if len(self) > MAX_REPR: res.append(f"… {len(self)-MAX_REPR:,} more")
        if self.stop_reason is not None: res.append(f"… truncated: {self.stop_reason}")
        return "\n".join(res)
    def _repr_pretty_(self, p, cycle): p.text("..." if cycle else repr(self))
class SearchResults(_Results):
    "List of `SearchLine` rows with rg-style text display."
    def __str__(self): return "\n".join(map(str, self))
SearchLine = _core.SearchLine
RgIter = _core.RgIter
Regex = _core.Regex



from .block import BlockResults, SearchBlock, _block_post
"""## Notebook search

Re-exported from `rgapi.nb` for convenience (`nbrg`, `nbrg_iter`, `nbrga`, `nbrga_iter`).
"""


from .nb import NbCell, NbResults, nbrg, nbrg_iter, nbrga, nbrga_iter, search_nb

__all__ = ["fd", "ls", "fd_iter", "rg", "rg_iter", "compile", "search_text", "rgstr", "search_path", "fda", "fda_iter", "rga", "rga_iter", "PathResults", "SearchResults", "SearchLine", "RgIter", "Regex", "nbrg", "nbrg_iter", "nbrga", "nbrga_iter"]
