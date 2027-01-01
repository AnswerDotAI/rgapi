use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nbmini::ParsedCell;

use crate::search::{SearchLine, TextSearcher, with_context};
use crate::walk::{StreamIter, WalkOptions, content_iter};
use crate::{RgApiError, compile_regex};

#[derive(Debug, Clone, Default)]
pub struct NbOptions {
    pub walk: WalkOptions, pub pattern: String, pub case_sensitive: Option<bool>, pub smart_case: bool, pub cell_context: usize, pub multiline: bool,
    /// Maximum matching cells per file.
    pub max_count: Option<usize>,
}

/// One emitted cell (a match, or context for a match).
pub struct NbCell {
    pub path: String, pub cell_index: usize, pub cell_id: String, pub cell_type: String,
    pub kind: &'static str, // "match" | "context"
    /// Cell source, followed for prompts by a newline and the Markdown reply if present.
    pub source: String, pub matches: Vec<SearchLine>, pub nbdev: BTreeMap<String, String>,
}

fn notebook(path: &Path) -> Result<Vec<ParsedCell>, RgApiError> {
    let bytes = fs::read(path).map_err(|err| RgApiError::unreadable(path, &err))?;
    let mut nb = nbmini::parse_notebook(&bytes).map_err(|err| RgApiError::skipped(Some(path.to_path_buf()), format!("{}: {err}", path.display()), false))?;
    for cell in &mut nb.cells {
        if cell.solveit_ai && let Some(reply) = &cell.md_output {
            cell.source.push('\n');
            cell.source.push_str(reply);
        }
    }
    Ok(nb.cells)
}

fn process_file(
    searcher: &mut TextSearcher, disp: String, mut cells: Vec<ParsedCell>, cell_context: usize, max_count: Option<usize>) -> Result<Vec<NbCell>, RgApiError> {
    let (mut hits, mut matched) = (Vec::with_capacity(cells.len()), 0usize);
    for cell in &cells {
        let h = searcher.search(&disp, &cell.source)?;
        if !h.is_empty() { matched += 1; }
        hits.push(h);
        if max_count.is_some_and(|n| matched >= n) {
            let end = hits.len().saturating_add(cell_context).min(cells.len());
            hits.resize_with(end, Vec::new);
            cells.truncate(end);
            break;
        }
    }
    if matched == 0 { return Ok(Vec::new()); }
    Ok(with_context(cells, hits, cell_context, cell_context).map(|(cell_index, cell, kind, matches)| NbCell { path: disp.clone(), cell_index, cell_id: cell.id,
            cell_type: cell.cell_type, kind, source: cell.source, matches, nbdev: cell.nbdev }).collect())
}

pub fn nb_search_file(
    path: &Path, display_path: String, pattern: &str, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> Result<Vec<NbCell>, RgApiError> {
    let mut searcher = TextSearcher::new(compile_regex(pattern, case_sensitive, smart_case, multiline)?);
    process_file(&mut searcher, display_path, notebook(path)?, cell_context, None)
}

pub type NbIter = StreamIter<NbCell>;

/// Stream matching cells across notebooks under `opts.walk`. Defaults empty `opts.walk.exts` to `["ipynb"]`.
pub fn nb_iter(opts: &NbOptions) -> Result<NbIter, RgApiError> {
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, opts.multiline)?;
    let (cell_context, max_count) = (opts.cell_context, opts.max_count);
    let walk = if opts.walk.exts.is_empty() { Cow::Owned(WalkOptions { exts: vec!["ipynb".into()], ..opts.walk.clone() }) } else { Cow::Borrowed(&opts.walk) };
    content_iter(&walk, move || {
        let mut searcher = TextSearcher::new(matcher.clone());
        move |path, rel, _| {
            if max_count == Some(0) { return Ok(Vec::new()); }
            process_file(&mut searcher, rel, notebook(path)?, cell_context, max_count)
        }
    })
}

pub fn nb_search(opts: &NbOptions) -> Result<Vec<NbCell>, RgApiError> { nb_iter(opts)?.collect() }
