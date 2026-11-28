---
title: Notebook search
description: Cell-level ripgrep search across Jupyter notebooks
order: 2
module: rgapi.nb
---

`nbrg` searches `.ipynb` cell sources in parallel and returns `NbCell` rows with stable cell IDs, cell types, and nbdev directives instead of escaped JSON lines. Outputs and cell metadata are never searched.

## Searching notebook trees

Use `nbrg` for an eager `NbResults` list, `nbrg_iter` for lazy iteration, or `nbrga` and `nbrga_iter` from asyncio code. Pass `cell_context=1` to include neighboring cells, or `multiline=True` to match patterns across lines within a cell.

```python
nbrg(r"@patch", root="nbs", cell_context=1)
nbrg(r"def foo", root="nbs", paths=True)
hits = await nbrga(r"test_eq", root="nbs")
```

{{< doc nbrg >}}

{{< doc nbrg_iter >}}

{{< doc nbrga >}}

{{< doc nbrga_iter >}}

## Single-file search and results

`search_nb` searches one `.ipynb` file directly without walking a directory tree.

{{< doc search_nb >}}

{{< doc NbCell >}}

{{< doc NbResults >}}
