use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use crate::RegexMatcher;
use fancy_regex::Regex;
use serde::Deserialize;

use crate::search::{SearchLine, search_text_with, text_searcher, with_context};
use crate::walk::{StreamIter, WalkOptions, content_iter};
use crate::{RgApiError, compile_regex};
use grep_searcher::Searcher;

static HEADING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,6} \w").unwrap());

/// Heading level and line of the first nonblank line after skipping `#|` directives, if it matches `^#{1,6} \w`.
pub fn heading_line(source: &str) -> Option<(usize, &str)> {
    let line = source.lines().find(|l| !l.trim().is_empty() && !l.starts_with("#|"))?;
    HEADING_RE.is_match(line).unwrap_or(false).then(|| (line.bytes().take_while(|&b| b == b'#').count(), line))
}

/// Heading level of the first nonblank line after skipping `#|` directives; zero unless it matches `^#{1,6} \w`.
pub fn heading_level(source: &str) -> usize { heading_line(source).map_or(0, |(lvl, _)| lvl) }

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
    fn into_parsed(self, index: usize, replies: bool) -> ParsedCell {
        let (solveit_ai, nbdev) = match self.metadata {
            Some(m) => (m.solveit_ai, match m.nbdev {
                Value::Object(map) => map.into_iter().filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k, s)), Value::Bool(b) => Some((k, b.to_string())), _ => None
                }).collect(),
                _ => BTreeMap::new(),
            }),
            None => (false, BTreeMap::new()),
        };
        let id = match self.id { Some(Value::String(s)) => s, Some(v) => v.to_string(), None => index.to_string() };
        let mut source = self.source.into_text();
        if replies && solveit_ai {
            let mut rich = self.outputs.into_iter().filter(|o| matches!(o.output_type.as_str(), "display_data" | "execute_result"));
            if let Some(reply) = rich.find_map(|o| o.data?.markdown).map(Source::into_text).filter(|s| !s.is_empty()) {
                source.push('\n');
                source.push_str(&reply);
            }
        }
        ParsedCell { id, cell_type: self.cell_type.unwrap_or_default(), source, nbdev, solveit_ai }
    }
}

// nbformat `source` is a list of lines or a single string (or absent/null).
#[derive(Deserialize, Default)]
#[serde(untagged)]
enum Source { Lines(Vec<String>), Text(String), #[default] Empty }

impl Source {
    fn into_text(self) -> String { match self { Source::Lines(v) => v.concat(), Source::Text(s) => s, Source::Empty => String::new() } }
}

pub struct ParsedNb { pub language: Option<String>, pub cells: Vec<ParsedCell> }

pub struct ParsedCell {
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
    let cells = raw.cells.into_iter().enumerate().map(|(index, cell)| cell.into_parsed(index, replies)).collect();
    Ok(ParsedNb { language, cells })
}

fn notebook(path: &Path, replies: bool) -> Result<ParsedNb, RgApiError> {
    let bytes = fs::read(path).map_err(|err| RgApiError::unreadable(path, &err))?;
    parse(&bytes, replies).map_err(|err| RgApiError::skipped(format!("{}: {err}", path.display()), false))
}

fn process_file(
    searcher: &mut Searcher, disp: String, mut nb: ParsedNb, matcher: &RegexMatcher, cell_context: usize, max_count: Option<usize>
) -> Result<Vec<NbCell>, RgApiError> {
    let (mut hits, mut matched) = (Vec::with_capacity(nb.cells.len()), 0usize);
    for cell in &nb.cells {
        let h = search_text_with(searcher, disp.clone(), &cell.source, matcher)?;
        if !h.is_empty() { matched += 1; }
        hits.push(h);
        if max_count.is_some_and(|n| matched >= n) {
            let end = hits.len().saturating_add(cell_context).min(nb.cells.len());
            hits.resize_with(end, Vec::new);
            nb.cells.truncate(end);
            break;
        }
    }
    if matched == 0 { return Ok(Vec::new()); }
    Ok(with_context(nb.cells, hits, cell_context, cell_context).map(|(cell_index, cell, kind, matches)| NbCell { path: disp.clone(), cell_index,
            cell_id: cell.id, cell_type: cell.cell_type, kind, source: cell.source, matches, nbdev: cell.nbdev }).collect())
}

pub fn nb_search_file(
    path: &Path, display_path: String, pattern: &str, case_sensitive: Option<bool>, smart_case: bool, cell_context: usize, multiline: bool
) -> Result<Vec<NbCell>, RgApiError> {
    let matcher = compile_regex(pattern, case_sensitive, smart_case, multiline)?;
    let mut searcher = text_searcher(0, 0, multiline);
    process_file(&mut searcher, display_path, notebook(path, true)?, &matcher, cell_context, None)
}

pub type NbIter = StreamIter<NbCell>;

pub fn nb_iter(opts: &NbOptions) -> Result<NbIter, RgApiError> {
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, opts.multiline)?;
    let (cell_context, multiline, max_count) = (opts.cell_context, opts.multiline, opts.max_count);
    content_iter(&opts.walk, move || {
        let (matcher, mut searcher) = (matcher.clone(), text_searcher(0, 0, multiline));
        move |path, rel, _| {
            if max_count == Some(0) { return Ok(Vec::new()); }
            process_file(&mut searcher, rel, notebook(path, true)?, &matcher, cell_context, max_count)
        }
    })
}

pub fn nb_search(opts: &NbOptions) -> Result<Vec<NbCell>, RgApiError> { nb_iter(opts)?.collect() }
