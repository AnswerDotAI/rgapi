use ast::ClassSetItem;
use fancy_regex::{Assertion::{EndLine, StartLine}, Expr, Regex, RegexBuilder};
use grep_matcher::{LineTerminator, Match, Matcher, NoCaptures};
use regex_syntax::{ast::{self, Ast, Visitor}, hir::{Class, Hir, HirKind, translate::Translator}};
use std::{fmt::Display, ops::Range};

use crate::RgApiError;

/// fancy-regex counts every start position of an unanchored search against its backtracking limit. Its default of one million therefore fails hard patterns, such as those using backreferences, on lines longer than about a million characters. This limit allows lines of about 20 million characters. A catastrophic pattern still fails within about 0.2 seconds.
const BACKTRACK_LIMIT: usize = 20_000_000;

/// A fancy-regex matcher for grep-searcher. Ordinary line-safe patterns search whole buffers; other line-oriented patterns search individual lines, without terminators. Both paths use the same regex engine and return UTF-8 byte offsets.
#[derive(Debug, Clone)]
pub struct RegexMatcher { regex: Regex, line_oriented: bool, whole_buffer: bool }

impl RegexMatcher {
    pub(crate) fn path(pattern: &str, smart_case: bool) -> Result<Self, RgApiError> { Self::build(pattern, None, smart_case, false, false) }

    pub fn is_match_str(&self, text: &str) -> Result<bool, RgApiError> { Matcher::is_match(self, text.as_bytes()).map_err(regex_error) }

    fn build(pattern: &str, case_sensitive: Option<bool>, smart_case: bool, line_oriented: bool, line_anchors: bool) -> Result<Self, RgApiError> {
        // Parse with the same anchor defaults as the compiled regex. Fancy's resolved
        // tree excludes group names, escape names and comments from smart-case analysis.
        let parsed = if line_anchors { format!("(?mR){pattern}") } else { pattern.to_string() };
        let tree = Expr::parse_tree(&parsed).map_err(regex_error)?;
        let mut analysis = Analysis::default();
        let mut stack = vec![&tree.expr];
        while let Some(expr) = stack.pop() {
            analysis.expression(expr)?;
            stack.extend(expr.children_iter());
        }
        if line_oriented && analysis.literal_newline {
            return Err(RgApiError::new("a literal newline or carriage return is not allowed in a regex without multiline=True"));
        }
        let insensitive = case_sensitive.map_or(smart_case && analysis.literals.any && !analysis.literals.uppercase, |s| !s);
        let regex = RegexBuilder::new(pattern).multi_line(line_anchors).crlf(line_anchors).case_insensitive(insensitive).backtrack_limit(BACKTRACK_LIMIT)
            .build().map_err(regex_error)?;
        Ok(Self { regex, line_oriented, whole_buffer: !line_oriented || !analysis.line_local })
    }

    /// The byte range of every match in `text`, searched line by line unless the pattern allows searching it whole.
    pub(crate) fn find_all(&self, text: &str) -> Result<Vec<Range<usize>>, fancy_regex::Error> {
        let parts = if self.whole_buffer || text.is_empty() { vec![text] } else { text.lines().map(|line| line.strip_suffix('\r').unwrap_or(line)).collect() };
        parts.into_iter().flat_map(|part| {
            let start = part.as_ptr() as usize - text.as_ptr() as usize;
            self.regex.find_iter(part).map(move |m| m.map(|m| start + m.start()..start + m.end()))
        }).collect()
    }
}

/// Compile a content regex, including backreferences and lookaround. With `multiline=false`, matching is confined to individual lines and literal line endings are rejected. With `multiline=true`, the whole input is searched.
pub fn compile_regex(pattern: &str, case_sensitive: Option<bool>, smart_case: bool, multiline: bool) -> Result<RegexMatcher, RgApiError> {
    if pattern.is_empty() { return Err(RgApiError::new("pattern may not be empty")); }
    RegexMatcher::build(pattern, case_sensitive, smart_case, !multiline, true)
}

fn regex_error(error: impl Display) -> RgApiError { RgApiError::new(error.to_string()) }

impl Matcher for RegexMatcher {
    type Captures = NoCaptures;
    type Error = fancy_regex::Error;

    fn new_captures(&self) -> Result<NoCaptures, Self::Error> { Ok(NoCaptures::new()) }
    fn line_terminator(&self) -> Option<LineTerminator> { self.line_oriented.then(LineTerminator::crlf) }

    fn find_at(&self, haystack: &[u8], mut at: usize) -> Result<Option<Match>, Self::Error> {
        if at > haystack.len() { return Ok(None); }
        // grep-matcher advances empty matches by one byte; fancy's VM must never
        // start its next search in the middle of a UTF-8 character.
        while at < haystack.len() && haystack[at] & 0xC0 == 0x80 { at += 1; }
        if self.whole_buffer { return self.regex.find_from_pos(haystack, at).map(|m| m.map(|m| Match::new(m.start(), m.end()))); }
        // Keep the beginning of the current line for anchors and lookbehind when
        // grep-matcher asks for another match part-way through it.
        let mut start = haystack[..at].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        loop {
            if start > 0 && start == haystack.len() { return Ok(None); }
            let end = haystack[start..].iter().position(|&b| b == b'\n').map_or(haystack.len(), |i| start + i);
            let line = &haystack[start..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let pos = at.saturating_sub(start);
            if pos <= line.len() && let Some(m) = self.regex.find_from_pos(line, pos)? { return Ok(Some(Match::new(start + m.start(), start + m.end()))); }
            if end == haystack.len() { return Ok(None); }
            start = end + 1;
        }
    }
}

#[derive(Default)]
struct Analysis { literals: Literals, literal_newline: bool, line_local: bool }

impl Analysis {
    fn expression(&mut self, expr: &Expr) -> Result<(), RgApiError> {
        match expr {
            Expr::Literal { val, .. } => {
                for c in val.chars() { self.literals.add(c); }
                self.literal_newline |= val.contains(['\r', '\n']);
            }
            Expr::Delegate { inner, .. } => {
                let ast = ast::parse::Parser::new().parse(inner).map_err(regex_error)?;
                self.literals = ast::visit(&ast, std::mem::take(&mut self.literals)).unwrap();
                let class = Translator::new().translate(inner, &ast).map_err(regex_error)?;
                let newline = contains_newline(&class);
                self.line_local |= newline;
                self.literal_newline |= newline && matches!(class.kind(), HirKind::Literal(_));
            }
            Expr::Any { newline, crlf } => self.line_local |= *newline || !crlf,
            Expr::Empty | Expr::Concat(_) | Expr::Alt(_) | Expr::Group(_) | Expr::Repeat { .. } | Expr::Assertion(StartLine { .. } | EndLine { .. }) => {}
            // Text anchors, word boundaries and fancy constructs use line-local input,
            // so captures and assertions cannot inspect neighbouring lines.
            _ => self.line_local = true,
        }
        Ok(())
    }
}

/// Whether a character class can match a line ending. A class of one character is a literal.
fn contains_newline(class: &Hir) -> bool {
    match class.kind() {
        HirKind::Literal(lit) => matches!(&*lit.0, b"\r" | b"\n"),
        HirKind::Class(Class::Unicode(c)) => c.ranges().iter().any(|r| ['\r', '\n'].iter().any(|&c| r.start() <= c && c <= r.end())), _ => false
    }
}

/// What smart case needs to know about a pattern's literal characters.
#[derive(Default)]
struct Literals { any: bool, uppercase: bool }
impl Literals {
    fn add(&mut self, c: char) {
        self.any = true;
        self.uppercase |= c.is_uppercase();
    }
}
impl Visitor for Literals {
    type Output = Self;
    type Err = std::convert::Infallible;
    fn finish(self) -> Result<Self, Self::Err> { Ok(self) }
    fn visit_pre(&mut self, ast: &Ast) -> Result<(), Self::Err> { if let Ast::Literal(lit) = ast { self.add(lit.c); } Ok(()) }
    fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), Self::Err> {
        match item {
            ClassSetItem::Literal(lit) => self.add(lit.c),
            ClassSetItem::Range(r) => {
                self.add(r.start.c);
                self.add(r.end.c);
            }
            _ => {}
        }
        Ok(())
    }
}
