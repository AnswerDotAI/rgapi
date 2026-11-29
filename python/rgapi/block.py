"""Block summaries for `rg(summary=True)` and `rga(summary=True)`.

Each `SearchBlock` groups contiguous non-blank lines containing one or more matches into a single pilcrow-joined summary row, returned in a `BlockResults` list.
"""
# - order: 3
# - title: Block summaries

from . import MAXLEN, _Results, _mk_results, _preview

__all__ = ["SearchBlock", "BlockResults"]


class SearchBlock:
    """A blank-line-delimited source block containing a match, or context for one.

    The display format is `path:start-end:source`, with `-` in place of the last colon on context rows. Hashed locations use `start_lnhash,end_lnhash` (or one hash for a single line). Newline runs display as `¶` while keeping indentation; `maxlen` limits the displayed preview, not the stored `source`."""
    def __init__(
        self,
        path:str,              # Relative path label for the file
        block_index:int,       # 0-based index of this block within `path`
        start_line:int,        # 1-based first line number of the block
        end_line:int,          # 1-based last line number of the block
        start_lnhash:str,      # Hash-verified `lineno|hash|` address of `start_line`
        end_lnhash:str,        # Hash-verified `lineno|hash|` address of `end_line`
        kind:str,              # `'match'` or `'context'`
        source:str,            # Full source text of the block
        matches:list,          # Matching `SearchLine` rows within this block
        maxlen:int=MAXLEN,     # Maximum source characters shown in `str()`
        display_lnhash:bool=False, # Format locations with `lnhash` addresses instead of line numbers
    ):
        self.path,self.block_index,self.start_line,self.end_line = path,block_index,start_line,end_line
        self.start_lnhash,self.end_lnhash,self.display_lnhash = start_lnhash,end_lnhash,display_lnhash
        self.kind,self.source,self.matches,self.maxlen = kind,source,matches,maxlen

    def asdict(self) -> dict:
        "Return all block fields (with `matches` converted via `asdict()`) as a plain `dict`."
        return dict(path=self.path, block_index=self.block_index, start_line=self.start_line, end_line=self.end_line,
            start_lnhash=self.start_lnhash, end_lnhash=self.end_lnhash, kind=self.kind, source=self.source,
            matches=[m.asdict() for m in self.matches])

    def __repr__(self):
        return f"SearchBlock(path={self.path!r}, start_line={self.start_line}, end_line={self.end_line}, kind={self.kind!r}, matches={len(self.matches)})"

    def __str__(self):
        if self.display_lnhash: lines = self.start_lnhash if self.start_line == self.end_line else f"{self.start_lnhash},{self.end_lnhash}"
        else: lines = str(self.start_line) if self.start_line == self.end_line else f"{self.start_line}-{self.end_line}"
        sep = ":" if self.kind == "match" else "-"
        return f"{self.path}:{lines}{sep}{_preview(self.source, self.maxlen)}"

    def _repr_pretty_(self, p, cycle): p.text("..." if cycle else str(self))


class BlockResults(_Results):
    "List of `SearchBlock` rows with one-line block summary display."
    def __str__(self): return "\n".join(map(str, self))


def _row_to_block(row, maxlen=MAXLEN, display_lnhash=False):
    path,bi,start,end,start_hash,end_hash,kind,source,matches = row
    return SearchBlock(path, bi, start, end, start_hash, end_hash, kind, source, list(matches), maxlen, display_lnhash)

def _cap_blocks(blocks, max_results, before_context, after_context):
    if max_results is None: return blocks,False
    matches = [b for b in blocks if b.kind == "match"]
    kept = matches[:max_results]
    keys = {(b.path,b.block_index) for b in kept}
    def _keep(b):
        if b.kind == "match": return (b.path,b.block_index) in keys
        return any(b.path == m.path and m.block_index-before_context <= b.block_index <= m.block_index+after_context for m in kept)
    return [b for b in blocks if _keep(b)],len(matches)>max_results

def _block_post(rows, max_results, before_context, after_context, timed_out, maxlen, display_lnhash=False):
    blocks = [_row_to_block(row, maxlen, display_lnhash) for row in rows]
    blocks.sort(key=lambda b: (b.path,b.block_index))
    return _mk_results(BlockResults, *_cap_blocks(blocks, max_results, before_context, after_context), timed_out)
