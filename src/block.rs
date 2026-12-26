use std::{fs, str};

use crate::RegexMatcher;
use grep_searcher::Searcher;

use crate::search::{RgOptions, SearchLine, format_lnhash, search_text_with, text_searcher, with_context};
use crate::walk::{StreamIter, content_iter};
use crate::{RgApiError, compile_regex};

/// One blank-line-delimited block containing a match, or context for one.
pub struct SearchBlock {
    pub path: String, pub block_index: usize, pub start_line: u64, pub end_line: u64, pub start_lnhash: String, pub end_lnhash: String,
    pub kind: &'static str, // "match" | "context"
    pub source: String, pub matches: Vec<SearchLine>,
}

/// A run of nonblank lines. Line numbers start at one.
struct Block<'a> { start: u64, lines: Vec<&'a str> }
impl Block<'_> { fn end(&self) -> u64 { self.start + self.lines.len() as u64 - 1 } }

fn split_blocks(text: &str) -> Vec<Block<'_>> {
    let lines: Vec<_> = (1..).zip(text.lines()).collect();
    let blank = |line: &str| line.trim().is_empty();
    let runs = lines.chunk_by(|(_, a), (_, b)| blank(a) == blank(b)).filter(|run| !blank(run[0].1));
    runs.map(|run| Block { start: run[0].0, lines: run.iter().map(|(_, line)| *line).collect() }).collect()
}

fn process_file(
    searcher: &mut Searcher, path: String, bytes: &[u8], matcher: &RegexMatcher, before_context: usize, after_context: usize, max_count: Option<usize>
) -> Result<Vec<SearchBlock>, RgApiError> {
    if bytes.contains(&0) { return Ok(Vec::new()); }
    let Ok(text) = str::from_utf8(bytes) else { return Ok(Vec::new()) };
    let hits = search_text_with(searcher, path.clone(), text, matcher)?;
    if hits.is_empty() { return Ok(Vec::new()); }
    let blocks = split_blocks(text);
    let mut matched = vec![Vec::new(); blocks.len()];
    for hit in hits {
        let i = blocks.partition_point(|b| b.end() < hit.line_number);
        if blocks.get(i).is_some_and(|b| b.start <= hit.line_number) { matched[i].push(hit); }
    }
    if let Some(n) = max_count { matched.iter_mut().filter(|m| !m.is_empty()).skip(n).for_each(Vec::clear); }
    Ok(with_context(blocks, matched, before_context, after_context).map(|(block_index, b, kind, matches)| SearchBlock { path: path.clone(), block_index,
            start_line: b.start, end_line: b.end(), start_lnhash: format_lnhash(b.start, b.lines[0]),
            end_lnhash: format_lnhash(b.end(), b.lines[b.lines.len() - 1]), kind, source: b.lines.join("\n"), matches }).collect())
}

pub type BlockIter = StreamIter<SearchBlock>;

pub fn block_iter(opts: &RgOptions) -> Result<BlockIter, RgApiError> {
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, false)?;
    let (before, after, max_count) = (opts.before_context, opts.after_context, opts.max_count);
    content_iter(&opts.walk, move || {
        let (matcher, mut searcher) = (matcher.clone(), text_searcher(0, 0, false));
        move |path, rel, _| {
            if max_count == Some(0) { return Ok(Vec::new()); }
            let bytes = fs::read(path).map_err(|err| RgApiError::unreadable(path, &err))?;
            process_file(&mut searcher, rel, &bytes, &matcher, before, after, max_count)
        }
    })
}
