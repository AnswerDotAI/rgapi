use grep_searcher::Searcher;
use std::borrow::Borrow;
use std::fmt::Display;
use std::path::Path;
use std::str;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::matcher::RegexMatcher;
use grep_matcher::{LineTerminator, Matcher};
use grep_searcher::{BinaryDetection, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkError, SinkMatch};

use crate::walk::{StreamIter, WalkOptions, content_iter};
use crate::{RgApiError, compile_regex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSpan { pub start: usize, pub end: usize }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind { Match, Before, After, Context }
impl SearchKind {
    pub fn as_str(self) -> &'static str { match self { Self::Match => "match", Self::Before => "before", Self::After => "after", Self::Context => "context" } }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchLine { pub kind: SearchKind, pub path: String, pub line_number: u64, pub lnhash: String, pub line: String, pub matches: Vec<MatchSpan> }

#[derive(Debug, Clone, Default)]
pub struct RgOptions {
    pub walk: WalkOptions, pub pattern: String, pub case_sensitive: Option<bool>, pub smart_case: bool, pub before_context: usize, pub after_context: usize,
    /// Maximum matching lines (or blocks in `block_iter`) per file.
    pub max_count: Option<usize>,
}

pub fn rg(opts: &RgOptions) -> Result<Vec<SearchLine>, RgApiError> { rg_iter(opts)?.collect() }

pub fn rg_iter(opts: &RgOptions) -> Result<RgIter, RgApiError> {
    let matcher = compile_regex(&opts.pattern, opts.case_sensitive, opts.smart_case, false)?;
    let (before, after, max_count) = (opts.before_context, opts.after_context, opts.max_count);
    content_iter(&opts.walk, move || {
        let (matcher, mut s) = (matcher.clone(), file_searcher(before, after, max_count));
        move |path, rel, cancel| if max_count == Some(0) { Ok(Vec::new()) } else { search_path_with(&mut s, path, rel, &matcher, Some(cancel)) }
    })
}

pub type RgIter = StreamIter<SearchLine>;

pub(crate) fn format_lnhash(lineno: u64, line: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hash = crc32fast::hash(line.as_bytes()) as usize;
    format!("{}|{}{}|", lineno, ALPHABET[(hash >> 6) & 63] as char, ALPHABET[hash & 63] as char)
}

fn searcher(before_context: usize, after_context: usize) -> SearcherBuilder {
    let mut builder = SearcherBuilder::new();
    builder.line_number(true).line_terminator(LineTerminator::crlf()).before_context(before_context).after_context(after_context);
    builder
}

fn file_searcher(before_context: usize, after_context: usize, max_count: Option<usize>) -> Searcher {
    searcher(before_context, after_context).max_matches(max_count.map(|n| n as u64)).binary_detection(BinaryDetection::quit(0)).build()
}

pub(crate) struct TextSearcher { searcher: Searcher, matcher: RegexMatcher }
impl TextSearcher {
    pub(crate) fn new(matcher: RegexMatcher) -> Self { Self { searcher: searcher(0, 0).multi_line(matcher.line_terminator().is_none()).build(), matcher } }
    pub(crate) fn search(&mut self, display_path: &str, text: &str) -> Result<Vec<SearchLine>, RgApiError> {
        search_slice(&mut self.searcher, display_path, text, &self.matcher)
    }
}

pub fn search_path(
    path: &Path, display_path: String, matcher: impl Borrow<RegexMatcher>, before_context: usize, after_context: usize) -> Result<Vec<SearchLine>, RgApiError> {
    let mut s = file_searcher(before_context, after_context, None);
    search_path_with(&mut s, path, display_path, matcher.borrow(), None)
}

fn search_path_with(
    searcher: &mut Searcher, path: &Path, display_path: String, matcher: &RegexMatcher, cancel: Option<&AtomicBool>) -> Result<Vec<SearchLine>, RgApiError> {
    let mut out = Vec::new();
    let sink = CollectSink { path: &display_path, matcher, lines: &mut out, cancel };
    let file = std::fs::File::open(path).map_err(|err| RgApiError::unreadable(path, &err))?;
    match searcher.search_file(matcher, &file, sink) {
        Ok(()) => Ok(out), Err(SearchError::InvalidUtf8) => Ok(Vec::new()), Err(err) => Err(RgApiError::new(err.to_string()))
    }
}

fn search_slice(searcher: &mut Searcher, display_path: &str, text: &str, matcher: &RegexMatcher) -> Result<Vec<SearchLine>, RgApiError> {
    let mut out = Vec::new();
    let sink = CollectSink { path: display_path, matcher, lines: &mut out, cancel: None };
    searcher.search_slice(matcher, text.as_bytes(), sink).map_err(|e| RgApiError::new(e.to_string()))?;
    Ok(out)
}

/// Search `text`. Pass a borrowed matcher to search many texts, since a clone starts with empty regex caches.
pub fn search_text(
    display_path: String, text: &str, matcher: impl Borrow<RegexMatcher>, before_context: usize, after_context: usize, multiline: bool
) -> Result<Vec<SearchLine>, RgApiError> {
    let mut s = searcher(before_context, after_context).multi_line(multiline).build();
    search_slice(&mut s, &display_path, text, matcher.borrow())
}

/// Pair each item that has hits, or lies within `before` or `after` items of one that does, with its index, kind and hits.
pub(crate) fn with_context<T>(
    items: Vec<T>, hits: Vec<Vec<SearchLine>>, before: usize, after: usize) -> impl Iterator<Item = (usize, T, &'static str, Vec<SearchLine>)> {
    let mut keep = vec![false; items.len()];
    let mut end = 0;
    for (i, h) in hits.iter().enumerate() {
        if h.is_empty() { continue; }
        let (lo, hi) = (i.saturating_sub(before).max(end), items.len().min(i.saturating_add(after).saturating_add(1)));
        if lo < hi {
            keep[lo..hi].fill(true);
            end = hi;
        }
    }
    items.into_iter().zip(hits).enumerate().zip(keep).filter(|(_, keep)| *keep)
        .map(|((i, (item, hits)), _)| (i, item, if hits.is_empty() { "context" } else { "match" }, hits))
}

struct CollectSink<'a> { path: &'a str, matcher: &'a RegexMatcher, lines: &'a mut Vec<SearchLine>, cancel: Option<&'a AtomicBool> }
impl CollectSink<'_> { fn cancelled(&self) -> bool { self.cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) } }

impl Sink for CollectSink<'_> {
    type Error = SearchError;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        if self.cancelled() { return Ok(false); }
        let raw = str::from_utf8(mat.bytes()).map_err(|_| SearchError::InvalidUtf8)?;
        let line = strip_eol(raw);
        let line_number = mat.line_number().unwrap_or(0);
        let text = if self.matcher.line_terminator().is_some() { line } else { raw };
        let spans = spans_for(self.matcher, text).map_err(|e| SearchError::Message(e.to_string()))?;
        self.lines.push(SearchLine { kind: SearchKind::Match, path: self.path.to_owned(), line_number, lnhash: format_lnhash(line_number, line),
            line: line.to_string(), matches: spans });
        Ok(!self.cancelled())
    }

    fn context(&mut self, _searcher: &Searcher, ctx: &SinkContext<'_>) -> Result<bool, Self::Error> {
        if self.cancelled() { return Ok(false); }
        let kind = match ctx.kind() {
            SinkContextKind::Before => SearchKind::Before, SinkContextKind::After => SearchKind::After, SinkContextKind::Other => SearchKind::Context
        };
        let line = bytes_to_line(ctx.bytes())?;
        let line_number = ctx.line_number().unwrap_or(0);
        self.lines.push(SearchLine { kind, path: self.path.to_owned(), line_number, lnhash: format_lnhash(line_number, &line), line, matches: Vec::new() });
        Ok(!self.cancelled())
    }
    fn binary_data(&mut self, _searcher: &Searcher, _binary_byte_offset: u64) -> Result<bool, Self::Error> { self.lines.clear(); Ok(false) }
}

#[derive(Debug)]
enum SearchError { Message(String), InvalidUtf8 }
impl Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Message(msg) => write!(f, "{msg}"), Self::InvalidUtf8 => write!(f, "invalid utf-8") }
    }
}
impl std::error::Error for SearchError {}
impl SinkError for SearchError { fn error_message<T: Display>(message: T) -> Self { Self::Message(message.to_string()) } }
fn strip_eol(s: &str) -> &str { s.strip_suffix('\n').map_or(s, |s| s.strip_suffix('\r').unwrap_or(s)) }

fn bytes_to_line(bytes: &[u8]) -> Result<String, SearchError> {
    let s = str::from_utf8(bytes).map_err(|_| SearchError::InvalidUtf8)?;
    Ok(strip_eol(s).to_string())
}

/// Return byte offsets for every match in `text`.
pub fn spans_for(matcher: &RegexMatcher, text: &str) -> Result<Vec<MatchSpan>, RgApiError> {
    let mut spans = Vec::new();
    matcher.find_iter(text.as_bytes(), |m| {
        spans.push(MatchSpan { start: m.start(), end: m.end() });
        true
    }).map_err(|e| RgApiError::new(e.to_string()))?;
    Ok(spans)
}
