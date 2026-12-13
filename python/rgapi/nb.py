"""Notebook-aware search: run `rg`-style parallel search over `.ipynb` cell sources and prompt replies.

`nbrg` searches `.ipynb` cell sources in parallel and returns `NbCell` rows with stable cell IDs, cell types, and `nbdev` directives instead of escaped JSON lines. Search includes prompt replies but skips all other outputs and metadata. Invalid regexes or backtracking failures raise `ValueError`, and unreadable or unparseable notebooks are skipped with a `RuntimeWarning`.

```python
nbrg(r"@patch", root="nbs", cell_context=1)
nbrg(r"def foo", root="nbs", paths=True)
hits = await nbrga(r"test_eq", root="nbs")
```
"""
# - order: 2
# - title: Notebook search

from __future__ import annotations

from pathlib import Path
from fastcore.meta import delegates
from fastcore.nbio import dir_tag

from contextlib import aclosing

from . import MAXLEN, _core, _walk, _walk_args, _fs_path, _display_path, _acall, _abatches, _mk_results, _paths_reduce, _preview, _Results


__all__ = ["nbrg", "nbrg_iter", "nbrga", "nbrga_iter", "search_nb", "NbCell", "NbResults"]

"""## Searching notebook trees

Use `nbrg` for an eager `NbResults` list, `nbrg_iter` for lazy iteration, or `nbrga` and `nbrga_iter` from asyncio code. Pass `cell_context=1` to include neighboring cells, or `multiline=True` to match across lines within a cell.
"""


@delegates(_walk_args, but=["ext"])
def nbrg(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    cell_context:int=0, # Cells of context to include before/after each matching cell
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    paths:bool=False, # Return unique matched paths instead of rows
    multiline:bool=False, # Let the pattern match across lines within a cell
    max_results:int|None=None, # Return at most this many cells
    count:bool=False, # Return the number of matching cells instead of results
    timeout_ms:int|None=None, # Cancel the search after this long and return partial results
    maxlen:int=MAXLEN, # Maximum source characters per displayed cell
    **kwargs
):
    """Search `.ipynb` cell sources and prompt replies under `root` in parallel, returning matched cells, paths, or a count.

    For each `solveit_ai` cell, `source` includes the prompt's first Markdown reply after a newline. Other outputs and metadata are not searched. Backreferences and lookaround are line-local by default. `multiline=True` allows matching across lines within a cell, never across cells; `^` and `$` still anchor individual lines. Compilation or backtracking-limit failures raise `ValueError`; timeouts cannot interrupt an in-progress regex evaluation. Metadata `nbdev` directives display as a bracket tag after the cell id (e.g. `nb.ipynb:c1[export]:…`). A match preview starts at the first matched line and marks omitted earlier lines as `…[Ln]` (1-based), keeping any leading `#|` directive line as in `#| export…[L4]needle here`."""
    assert not (count and max_results), "count and max_results are mutually exclusive"
    assert not (count and timeout_ms is not None), "count and timeout_ms are mutually exclusive"
    assert not (paths and count), "paths and count are mutually exclusive"
    w = _walk(root, ext="ipynb", **kwargs)
    rows, timed_out = _core.nb_search(w, pattern, case_sensitive, smart_case, cell_context, multiline, timeout_ms)
    return _nb_post(rows, paths, count, max_results, timed_out, maxlen, w)


@delegates(_walk_args, but=["ext"])
def nbrg_iter(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    cell_context:int=0, # Cells of context to include before/after each matching cell
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    multiline:bool=False, # Let the pattern match across lines within a cell
    maxlen:int=MAXLEN, # Maximum source characters per displayed cell
    **kwargs
):
    "Search `.ipynb` cell sources and prompt replies lazily, yielding `NbCell` rows as they are found."
    it = _core.nb_iter(_walk(root, ext="ipynb", **kwargs), pattern, case_sensitive, smart_case, cell_context, multiline)
    return (_row_to_cell(row, maxlen) for row in it)


@delegates(_walk_args, but=["ext"])
async def nbrga(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    cell_context:int=0, # Cells of context to include before/after each matching cell
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    paths:bool=False, # Return unique matched paths instead of rows
    multiline:bool=False, # Let the pattern match across lines within a cell
    max_results:int|None=None, # Return at most this many cells
    count:bool=False, # Return the number of matching cells instead of results
    timeout_ms:int|None=None, # Cancel the search after this long and return partial results
    maxlen:int=MAXLEN, # Maximum source characters per displayed cell
    **kwargs
):
    "Async `nbrg`: search notebooks on Rust threads without blocking the event loop."
    assert not (count and max_results), "count and max_results are mutually exclusive"
    assert not (count and timeout_ms is not None), "count and timeout_ms are mutually exclusive"
    assert not (paths and count), "paths and count are mutually exclusive"
    w = _walk(root, ext="ipynb", **kwargs)
    rows, timed_out = await _acall(_core.nb_search_async, w, pattern, case_sensitive, smart_case, cell_context, multiline, timeout_ms)
    return _nb_post(rows, paths, count, max_results, timed_out, maxlen, w)


@delegates(_walk_args, but=["ext"])
async def nbrga_iter(
    pattern:str, # Regex pattern to search for
    root:str|Path|list=".", # Directory or file to search, or a list of them (expands `~`)
    cell_context:int=0, # Cells of context to include before/after each matching cell
    case_sensitive:bool|None=None, # True/False forces case; None allows `smart_case`
    smart_case:bool=False, # Match `rg --smart-case` behavior
    multiline:bool=False, # Let the pattern match across lines within a cell
    batch_max:int=512, # Largest batch of cells delivered to the event loop at once
    maxlen:int=MAXLEN, # Maximum source characters per displayed cell
    **kwargs
):
    "Async `nbrg_iter`: yield `NbCell` rows as they are found; early exit cancels the search."
    async with aclosing(_abatches(_core.nb_iter_async, batch_max, _walk(root, ext="ipynb", **kwargs), pattern,
        case_sensitive, smart_case, cell_context, multiline)) as batches:
        async for rows in batches:
            for row in rows: yield _row_to_cell(row, maxlen)

"""## Single-file search and results

`search_nb` searches one `.ipynb` file directly without walking a directory tree.
"""


def search_nb(
    pattern:str,                  # Regex pattern to search for
    path,                         # Notebook file to search (expands `~`)
    cell_context:int=0,           # Cells of context to include before/after each matching cell
    case_sensitive:bool|None=None,# True/False forces case; None allows `smart_case`
    smart_case:bool=False,        # Match `rg --smart-case` behavior
    display_path:str|Path|None=None, # Path stored in results; defaults to `path`
    maxlen:int=MAXLEN,                # Maximum source characters per displayed cell
) -> NbResults:
    "Search one `.ipynb` file's cell sources and prompt replies with line-local backreferences and lookaround, returning matched cells."
    disp = _display_path(path if display_path is None else display_path)
    rows = _core.nb_search_file(pattern, _fs_path(path), disp, case_sensitive=case_sensitive,
        smart_case=smart_case, cell_context=cell_context, multiline=False)
    res = NbResults(_rows_to_cells(rows, maxlen))
    res.sort(key=lambda c: c.cell_index)
    return res
class NbCell:
    """A notebook cell that matched (or provides context for) a search.

    Fields: `path`, `cell_index`, `cell_id`, `cell_type` (code, markdown, or raw), `kind` (match or context), the searched `source` (including a prompt's reply), `matches` as matching `SearchLine`s, and `nbdev` (`metadata.nbdev` directives dict). Display is `path:cell_id[directives]:source`, with `-` in place of the last colon on context rows. Newline runs display as ¶, keeping indentation. `maxlen` limits the displayed source, not the stored `source`."""
    def __init__(
        self,
        path:str,          # Relative path label for the notebook
        cell_index:int,    # 0-based index of the cell within the notebook
        cell_id:str,       # Stable notebook cell ID
        cell_type:str,     # Cell type: `'code'`, `'markdown'`, or `'raw'`
        kind:str,          # `'match'` or `'context'`
        source:str,        # Full cell source, including a prompt's reply
        matches:list,      # Matching `SearchLine` rows within this cell
        maxlen:int=MAXLEN, # Maximum source characters shown in `str()`
        nbdev:dict=None,   # Optional `metadata.nbdev` directives dict
    ):
        self.path,self.cell_index,self.cell_id = path,cell_index,cell_id
        self.cell_type,self.kind,self.source,self.matches,self.maxlen = cell_type,kind,source,matches,maxlen
        self.nbdev = dict(nbdev) if nbdev else {}

    def asdict(self) -> dict:
        "Return all cell fields (with `matches` converted via `asdict()`) as a plain `dict`."
        return dict(path=self.path, cell_index=self.cell_index, cell_id=self.cell_id, cell_type=self.cell_type, kind=self.kind, source=self.source,
            matches=[m.asdict() for m in self.matches], nbdev=dict(self.nbdev))

    def __repr__(self):
        nb = f", nbdev={self.nbdev!r}" if self.nbdev else ""
        return f"NbCell(path={self.path!r}, cell_id={self.cell_id!r}, cell_type={self.cell_type!r}, kind={self.kind!r}, matches={len(self.matches)}{nb})"

    def __str__(self):
        sep = ":" if self.kind == "match" else "-"
        tag = dir_tag({"nbdev": self.nbdev}) if self.nbdev else ""
        return f"{self.path}:{self.cell_id}{tag}{sep}{_preview(self._anchored(), self.maxlen)}"

    def _anchored(self):
        "Source from the first matched line, prefixed `…[Ln]` when lines are elided; a leading `#|` directive line is kept"
        if not self.matches: return self.source
        n = self.matches[0].line_number
        lines = self.source.split("\n")
        pre = lines[0] if lines[0].startswith("#|") else ""
        if n <= (2 if pre else 1): return self.source
        tail = "\n".join(lines[n-1:])
        return f"{pre}…[L{n}]{tail}"

    def _repr_pretty_(self, p, cycle): p.text("..." if cycle else str(self))


class NbResults(_Results):
    "List of `NbCell` rows with rg-style text display."
    def __str__(self): return "\n".join(map(str, self))


def _row_to_cell(row, maxlen=MAXLEN):
    p,ci,cid,ct,kind,src,matches,nbdev = row
    return NbCell(p, ci, cid, ct, kind, src, list(matches), maxlen, nbdev)
def _rows_to_cells(rows, maxlen=MAXLEN): return [_row_to_cell(row, maxlen) for row in rows]




def _nb_post(rows, paths, count, max_results, timed_out, maxlen, w):
    "Reduce collected notebook rows to the requested `nbrg`/`nbrga` result form"
    res = _rows_to_cells(rows, maxlen)
    res.sort(key=lambda c: (c.path, c.cell_index))
    if count: return len(res)
    if paths: return _paths_reduce(res, w, max_results, timed_out)
    capped = max_results is not None and len(res) > max_results
    return _mk_results(NbResults, res[:max_results] if capped else res, capped, timed_out)


