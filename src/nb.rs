use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};

use crate::RegexMatcher;
use fancy_regex::Regex;
use ignore::{DirEntry, WalkState};
use serde::Deserialize;

use crate::search::{SearchLine, search_text};
use crate::walk::{PathFilters, StreamIter, WalkOptions, entry_err, rel_path, resolve_roots, send_error, spawn_walk};
use crate::{RgApiError, compile_regex};

static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6} \w").unwrap());

/// Heading level of the first nonblank line after skipping `#|` directives; zero unless it matches `^#{1,6} \w`.
pub fn heading_level(source: &str) -> usize {
    let line = source.lines().find(|l| !l.trim().is_empty() && !l.starts_with("#|")).unwrap_or("");
    if !HEADING_RE.is_match(line).unwrap_or(false) { return 0; }
    line.bytes().take_while(|&b| b == b'#').count()
}

/// A heading and its descendants; a non-heading selects itself. Zero levels represent non-heading cells.
pub fn section_range(levels: &[usize], idx: usize) -> std::ops::Range<usize> {
    if levels[idx] == 0 { return idx..idx + 1; }
    let end = (idx + 1..levels.len()).find(|&i| levels[i] > 0 && levels[i] <= levels[idx]).unwrap_or(levels.len());
    idx..end
}

/// Enclosing heading indices, outermost first, excluding the addressed cell.
pub fn ancestor_indices(levels: &[usize], idx: usize) -> Vec<usize> {
    let mut level = if levels[idx] == 0 { 7 } else { levels[idx] };
    let mut parents = Vec::new();
    for i in (0..idx).rev() {
        if levels[i] > 0 && levels[i] < level {
            parents.push(i);
            level = levels[i];
        }
    }
    parents.reverse();
    parents
}

/// Group 1 of every `` sigil`body` `` match in `text`, in order of appearance. `sigil` and `body` are regex fragments.
fn sigil_caps(text: &str, sigil: &str, body: &str) -> Vec<String> {
    let re = Regex::new(&format!("{sigil}`({body})`")).expect("sigil pattern compiles");
    re.captures_iter(text).map(|c| c.expect("internal regex search succeeds").get(1).unwrap().as_str().to_string()).collect()
}

/// Names written as `` &`name` `` or `` &`[a, b]` `` in `text`. A name holds word characters and dots.
fn tool_names(text: &str) -> Vec<String> {
    let groups = sigil_caps(text, "&", r"[\w.]+|\[[\w.,\s]+\]");
    groups.iter().flat_map(|g| g.split(['[', ']', ','])).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// nbformat multiline text, a string or a list of strings, as one string.
fn nb_text(v: &Value) -> String {
    match v { Value::String(s) => s.clone(), Value::Array(a) => a.iter().filter_map(|o| o.as_str()).collect(), _ => String::new() }
}

/// The sigil references in one notebook cell, in order of appearance.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CellRefs {
    /// Each `expr` written as `` $`expr` ``
    pub vars: Vec<String>,
    /// Each `cmd` written as `` !`cmd` ``
    pub cmds: Vec<String>,
    /// Each name written as `` &`name` `` or `` &`[a, b]` ``
    pub tools: Vec<String>,
}

/// The sigil references in `cell`, an nbformat cell. A prompt cell has `solveit_ai: true` in its metadata. `vars` and `cmds` come from a prompt cell's source. `tools` comes from the source of a prompt or Markdown cell. For every other cell, `tools` comes from the `text/markdown` data of its `display_data` and `execute_result` outputs. A prompt cell's outputs are never read.
pub fn cell_refs(cell: &Value) -> CellRefs {
    let src = nb_text(&cell["source"]);
    let prompt = cell["metadata"]["solveit_ai"] == true;
    let mut res = CellRefs::default();
    if prompt { (res.vars, res.cmds) = (sigil_caps(&src, r"\$", "[^`]+"), sigil_caps(&src, "!", "[^`]+")); }
    if prompt || cell["cell_type"] == "markdown" { res.tools = tool_names(&src); return res; }
    for o in cell["outputs"].as_array().into_iter().flatten() {
        if matches!(o["output_type"].as_str(), Some("display_data" | "execute_result")) { res.tools.extend(tool_names(&nb_text(&o["data"]["text/markdown"]))); }
    }
    res
}

#[derive(Debug, Clone, Default)]
pub struct NbOptions {
    pub walk: WalkOptions, pub pattern: String, pub case_sensitive: Option<bool>, pub smart_case: bool, pub cell_context: usize, pub multiline: bool
}

/// One emitted cell (a match, or context for a match).
pub struct NbCell {
    pub path: String, pub cell_index: usize, pub cell_id: String, pub cell_type: String,
    pub kind: &'static str, // "match" | "context"
    /// Cell source, followed for prompts by a newline and the Markdown reply if present.
    pub source: String, pub matches: Vec<SearchLine>, pub nbdev: BTreeMap<String, String>,
}

// Deserialize only the fields used for search and display. In particular, skip embedded images and plots.
#[derive(Deserialize)]
struct RawNb { #[serde(default)] cells: Vec<RawCell>, #[serde(default)] metadata: Value }

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawMeta { nbdev: Value, solveit_ai: bool }

#[derive(Deserialize)]
struct RawData { #[serde(rename = "text/markdown")] markdown: Option<Source> }

#[derive(Deserialize)]
struct RawOutput { #[serde(default)] output_type: String, data: Option<RawData> }

#[derive(Deserialize)]
struct RawCell {
    id: Option<Value>, cell_type: Option<String>, metadata: Option<RawMeta>, #[serde(default)] source: Source, #[serde(default)] outputs: Vec<RawOutput>
}

impl RawCell {
    fn text(&self, append_reply: bool) -> String {
        let mut text = self.source.text();
        if append_reply {
            let mut rich = self.outputs.iter().filter(|o| matches!(o.output_type.as_str(), "display_data" | "execute_result"));
            if let Some(reply) = rich.find_map(|o| o.data.as_ref()?.markdown.as_ref()) {
                let reply = reply.text();
                if !reply.is_empty() {
                    text.push('\n');
                    text.push_str(&reply);
                }
            }
        }
        text
    }
    fn id_string(&self, index: usize) -> String { match &self.id { Some(Value::String(s)) => s.clone(), Some(v) => v.to_string(), None => index.to_string() } }
    fn nbdev_meta(&self) -> BTreeMap<String, String> {
        let Some(Value::Object(map)) = self.metadata.as_ref().map(|m| &m.nbdev) else { return BTreeMap::new(); };
        map.iter().filter_map(|(k, v)| match v {
            Value::String(s) => Some((k.clone(), s.clone())), Value::Bool(b) => Some((k.clone(), b.to_string())), _ => None
        }).collect()
    }
}

// nbformat `source` is a list of lines or a single string (or absent/null).
#[derive(Deserialize, Default)]
#[serde(untagged)]
enum Source { Lines(Vec<String>), Text(String), #[default] Empty }

impl Source {
    fn text(&self) -> String { match self { Source::Lines(v) => v.concat(), Source::Text(s) => s.clone(), Source::Empty => String::new() } }
}

pub struct ParsedNb { pub language: Option<String>, pub cells: Vec<ParsedCell> }

pub struct ParsedCell {
    pub index: usize,
    /// The cell ID, or its zero-based index as a string when absent.
    pub id: String, pub cell_type: String, pub source: String, pub nbdev: BTreeMap<String, String>, pub solveit_ai: bool,
}

/// Parse cell sources without appending Solveit replies.
pub fn parse_notebook(bytes: &[u8]) -> Result<ParsedNb, RgApiError> { parse(bytes, false) }

/// Read cell sources. An unreadable or malformed notebook gives a skipped error naming the path.
pub fn read_notebook(path: &Path) -> Result<ParsedNb, RgApiError> { notebook(path, false) }

fn parse(bytes: &[u8], replies: bool) -> Result<ParsedNb, RgApiError> {
    let raw: RawNb = serde_json::from_slice(bytes).map_err(|err| RgApiError::new(err.to_string()))?;
    let language = raw.metadata["kernelspec"]["language"].as_str().or_else(|| raw.metadata["language_info"]["name"].as_str()).map(str::to_owned);
    let cells = raw.cells.into_iter().enumerate().map(|(index, cell)| {
        let solveit_ai = cell.metadata.as_ref().is_some_and(|m| m.solveit_ai);
        ParsedCell { index, id: cell.id_string(index), source: cell.text(replies && solveit_ai), nbdev: cell.nbdev_meta(), solveit_ai,
            cell_type: cell.cell_type.unwrap_or_default() }
    }).collect();
    Ok(ParsedNb { language, cells })
}

fn notebook(path: &Path, replies: bool) -> Result<ParsedNb, RgApiError> {
    let bytes = fs::read(path).map_err(|err| RgApiError::unreadable(path, &err))?;
    parse(&bytes, replies).map_err(|err| RgApiError::skipped(format!("{}: {err}", path.display()), false))
}

fn process_file(disp: String, nb: ParsedNb, matcher: &RegexMatcher, cell_context: usize, multiline: bool) -> Result<Vec<NbCell>, RgApiError> {
    let n = nb.cells.len();
    let mut matches = BTreeMap::new();
    for cell in &nb.cells {
        let hits = search_text(disp.clone(), &cell.source, matcher.clone(), 0, 0, multiline)?;
        if !hits.is_empty() {
            let i = cell.index;
            for j in i.saturating_sub(cell_context)..(i + cell_context + 1).min(n) { matches.entry(j).or_insert_with(Vec::new); }
            matches.insert(i, hits);
        }
    }
    let mut out = Vec::with_capacity(matches.len());
    for (i, hits) in matches {
        let cell = &nb.cells[i];
        let kind = if hits.is_empty() { "context" } else { "match" };
        out.push(NbCell { path: disp.clone(), cell_index: i, cell_id: cell.id.clone(), cell_type: cell.cell_type.clone(), kind, source: cell.source.clone(),
            matches: hits, nbdev: cell.nbdev.clone() });
    }
    Ok(out)
}

pub fn nb_search_file(
    path: &Path, display_path: String, pattern: &str, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> Result<Vec<NbCell>, RgApiError> {
    let matcher = compile_regex(pattern, case_sensitive, smart_case, multiline)?;
    process_file(display_path, notebook(path, true)?, &matcher, cell_context, multiline)
}

fn nb_entry(
    entry: Result<DirEntry, ignore::Error>, base: &Path, filters: &PathFilters, matcher: &RegexMatcher, cell_context: usize, multiline: bool,
    max_depth: Option<usize>) -> Result<Vec<NbCell>, RgApiError> {
    let dent = match entry { Ok(dent) => dent, Err(err) => return entry_err(err, max_depth).map_or(Ok(Vec::new()), Err) };
    let path = dent.path();
    let Some(ft) = dent.file_type() else { return Ok(Vec::new()); };
    if !ft.is_file() { return Ok(Vec::new()); }
    let rel = rel_path(base, path);
    if !filters.path_allowed(Path::new(&rel))? { return Ok(Vec::new()); }
    process_file(rel, notebook(path, true)?, matcher, cell_context, multiline)
}

pub type NbIter = StreamIter<NbCell>;

pub fn nb_iter(opts: &NbOptions) -> Result<NbIter, RgApiError> {
    let (roots, base) = resolve_roots(&opts.walk, true, false)?;
    let filters = Arc::new(PathFilters::new(&opts.walk)?);
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, opts.multiline)?;
    let (cell_context, multiline, max_depth) = (opts.cell_context, opts.multiline, opts.walk.max_depth);
    Ok(spawn_walk(roots, base, &opts.walk, filters, Vec::new(), move |dent, base, filters, tx, cancel| {
        match nb_entry(dent, base, filters, &matcher, cell_context, multiline, max_depth) {
            Ok(cells) => {
                for cell in cells { if cancel.load(Ordering::Relaxed) || tx.send(Ok(cell)).is_err() { return WalkState::Quit; } }
                WalkState::Continue
            }
            Err(err) => send_error(tx, err),
        }
    }))
}

pub fn nb_search(opts: &NbOptions) -> Result<Vec<NbCell>, RgApiError> { nb_iter(opts)?.collect() }
