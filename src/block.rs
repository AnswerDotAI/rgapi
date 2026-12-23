use std::{fs, str};

use crate::RegexMatcher;

use crate::search::{RgOptions, SearchLine, format_lnhash, search_text, with_context};
use crate::walk::{StreamIter, content_iter};
use crate::{RgApiError, compile_regex};

/// One blank-line-delimited block containing a match, or context for one.
pub struct SearchBlock {
    pub path: String, pub block_index: usize, pub start_line: u64, pub end_line: u64, pub start_lnhash: String, pub end_lnhash: String,
    pub kind: &'static str, // "match" | "context"
    pub source: String, pub matches: Vec<SearchLine>,
}

struct BlockInfo { start_line: u64, end_line: u64, source: String }

fn split_blocks(text: &str) -> Vec<BlockInfo> {
    let mut blocks = Vec::new();
    let mut start = None;
    let mut lines = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line_no = i as u64 + 1;
        if line.trim().is_empty() {
            if let Some(first) = start.take() {
                blocks.push(BlockInfo { start_line: first, end_line: line_no - 1, source: lines.join("\n") });
                lines.clear();
            }
        } else {
            if start.is_none() { start = Some(line_no); }
            lines.push(line);
        }
    }
    if let Some(first) = start { blocks.push(BlockInfo { start_line: first, end_line: text.lines().count() as u64, source: lines.join("\n") }); }
    blocks
}

fn process_file(disp: String, bytes: &[u8], matcher: &RegexMatcher, before_context: usize, after_context: usize) -> Result<Vec<SearchBlock>, RgApiError> {
    if bytes.contains(&0) { return Ok(Vec::new()); }
    let text = match str::from_utf8(bytes) { Ok(text) => text, Err(_) => return Ok(Vec::new()) };
    let hits = search_text(disp.clone(), text, matcher, 0, 0, false)?;
    if hits.is_empty() { return Ok(Vec::new()); }
    let blocks = split_blocks(text);
    let mut matched = vec![Vec::new(); blocks.len()];
    for hit in hits {
        let i = blocks.partition_point(|b| b.end_line < hit.line_number);
        if blocks.get(i).is_some_and(|b| b.start_line <= hit.line_number) { matched[i].push(hit); }
    }
    Ok(with_context(blocks, matched, before_context, after_context).map(|(block_index, block, kind, matches)| SearchBlock { path: disp.clone(), block_index,
            start_line: block.start_line, end_line: block.end_line, start_lnhash: format_lnhash(block.start_line, block.source.lines().next().unwrap()),
            end_lnhash: format_lnhash(block.end_line, block.source.lines().last().unwrap()), kind, source: block.source, matches }).collect())
}

pub type BlockIter = StreamIter<SearchBlock>;

pub fn block_iter(opts: &RgOptions) -> Result<BlockIter, RgApiError> {
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, false)?;
    let (before, after) = (opts.before_context, opts.after_context);
    content_iter(&opts.walk, move |path, rel, _| {
        let bytes = fs::read(path).map_err(|err| RgApiError::unreadable(path, &err))?;
        process_file(rel, &bytes, &matcher, before, after)
    })
}
