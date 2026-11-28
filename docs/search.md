---
title: File discovery and search
description: Synchronous and asynchronous file walking and regex text search
order: 1
module: rgapi
---

`rgapi` runs ripgrep's directory walker and regex engine in process on Rust threads. All walk and search functions accept the same filter parameters (`ext`, `include`, `exclude`, `path_re`, `skip_dir`, `hidden`, `ignore`, `max_depth`).

## Discovering files

`fd` walks recursively respecting `.gitignore` and returns absolute `Path` objects in a `PathResults` list. `ls` lists one level with ignore rules disabled and directories included. Use `fd_iter` to stream paths lazily and stop early.

```python
fd(ext="py", exclude="test_*.py")
ls("src")
next(fd_iter(pattern="config", root="."))
```

{{< doc fd >}}

{{< doc ls >}}

{{< doc fd_iter >}}

## Searching text

`rg` searches files in parallel using fancy-regex patterns (supporting lookaround and backreferences) and returns `SearchResults` of `SearchLine` rows, or `BlockResults` when `summary=True`. Pass `lnhashs=True` for `exhash`-compatible line addresses, or use `rgstr` to search an in-memory string.

```python
rg(r"def \w+", ext="py", lnhashs=True)
rg(r"TODO", summary=True)
rgstr(r"error:\s+\w+", log_text, context=1)
```

{{< doc rg >}}

{{< doc rg_iter >}}

{{< doc rgstr >}}

## Async discovery and search

`fda`, `rga`, `fda_iter`, and `rga_iter` offload directory walking and searching to Rust worker threads so an asyncio event loop stays responsive. Breaking out of an async iterator cancels the Rust worker.

```python
paths = await fda(ext="rs")
hits = await rga(r"unsafe", ext="rs")
async for row in rga_iter(r"unwrap\(", ext="rs"):
    print(row)
    break
```

{{< doc fda >}}

{{< doc fda_iter >}}

{{< doc rga >}}

{{< doc rga_iter >}}

## Result types

{{< doc PathResults >}}

{{< doc SearchResults >}}

{{< doc SearchLine >}}

{{< doc rgapi.block.SearchBlock >}}

{{< doc rgapi.block.BlockResults >}}

## Helpers

`RgIter` is the iterator returned by `rg_iter`. Call its `cancel()` method to stop the background Rust search early without exhausting the iterator.

{{< doc RgIter >}}
