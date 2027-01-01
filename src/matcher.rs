use ast::ClassSetItem;
use fancy_regex::{Assertion::{EndLine, LeftWordBoundary, RightWordBoundary, StartLine, WordBoundary}, Expr, Regex, RegexBuilder};
use grep_matcher::{LineTerminator, Match, Matcher, NoCaptures};
use regex_syntax::{ast::{self, Ast, Visitor}, hir::{Class, Hir, HirKind, translate::Translator}};
use std::fmt::Display;

use crate::RgApiError;

/// fancy-regex counts every start position of an unanchored search against its backtracking limit. Its default of one million therefore fails hard patterns, such as those using backreferences, on lines longer than about a million characters. This limit allows lines of about 20 million characters. A catastrophic pattern still fails within about 0.2 seconds.
const BACKTRACK_LIMIT: usize = 20_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope { Line, Multiline, Path }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchMode { Whole, LineBuffer, LineByLine }

/// A fancy-regex matcher for grep-searcher. Ordinary line-safe patterns search whole buffers; other line-oriented patterns search individual lines, without terminators. Both paths use the same regex engine and return UTF-8 byte offsets.
#[derive(Debug, Clone)]
pub struct RegexMatcher { regex: Regex, mode: MatchMode }

impl RegexMatcher {
    pub(crate) fn path(pattern: &str, smart_case: bool) -> Result<Self, RgApiError> { Self::build(pattern, None, smart_case, Scope::Path) }

    pub(crate) fn is_line_oriented(&self) -> bool { self.mode != MatchMode::Whole }

    pub fn is_match_str(&self, text: &str) -> Result<bool, RgApiError> { Matcher::is_match(self, text.as_bytes()).map_err(regex_error) }

    fn build(pattern: &str, case_sensitive: Option<bool>, smart_case: bool, scope: Scope) -> Result<Self, RgApiError> {
        let (smart, line_check) = (case_sensitive.is_none() && smart_case, scope == Scope::Line);
        let mut analysis = Analysis::default();
        if smart || line_check {
            // Parse with the same anchor defaults as the compiled regex. Fancy's resolved
            // tree excludes group names, escape names and comments from smart-case analysis.
            let tree = if line_check {
                Expr::parse_tree(&format!("(?mR){pattern}")).map_err(|err| regex_error(Expr::parse_tree(pattern).err().unwrap_or(err)))?
            } else { Expr::parse_tree(pattern).map_err(regex_error)? };
            let mut stack = vec![&tree.expr];
            while let Some(expr) = stack.pop() {
                analysis.expression(expr)?;
                stack.extend(expr.children_iter());
            }
            if line_check && analysis.literal_newline {
                return Err(RgApiError::new("a literal newline or carriage return is not allowed in a regex without multiline=True"));
            }
        }
        let insensitive = case_sensitive.map_or(smart && analysis.literals.any && !analysis.literals.uppercase, |s| !s);
        let line_anchors = scope != Scope::Path;
        let regex = RegexBuilder::new(pattern).multi_line(line_anchors).crlf(line_anchors).case_insensitive(insensitive).backtrack_limit(BACKTRACK_LIMIT)
            .build().map_err(regex_error)?;
        let mode = if !line_check { MatchMode::Whole } else if analysis.line_local { MatchMode::LineByLine } else { MatchMode::LineBuffer };
        Ok(Self { regex, mode })
    }
}

/// Compile a content regex, including backreferences and lookaround. With `multiline=false`, matching is confined to individual lines and literal line endings are rejected. With `multiline=true`, the whole input is searched.
pub fn compile_regex(pattern: &str, case_sensitive: Option<bool>, smart_case: bool, multiline: bool) -> Result<RegexMatcher, RgApiError> {
    if pattern.is_empty() { return Err(RgApiError::new("pattern may not be empty")); }
    RegexMatcher::build(pattern, case_sensitive, smart_case, if multiline { Scope::Multiline } else { Scope::Line })
}

fn regex_error(error: impl Display) -> RgApiError { RgApiError::new(error.to_string()) }

impl Matcher for RegexMatcher {
    type Captures = NoCaptures;
    type Error = fancy_regex::Error;

    fn new_captures(&self) -> Result<NoCaptures, Self::Error> { Ok(NoCaptures::new()) }
    fn line_terminator(&self) -> Option<LineTerminator> { self.is_line_oriented().then(LineTerminator::crlf) }

    fn find_at(&self, haystack: &[u8], mut at: usize) -> Result<Option<Match>, Self::Error> {
        let buf =
            if self.mode == MatchMode::LineBuffer { haystack.strip_suffix(b"\n").map_or(haystack, |b| b.strip_suffix(b"\r").unwrap_or(b)) } else { haystack };
        if at > buf.len() { return Ok(None); }
        if self.mode == MatchMode::LineBuffer && at > 0 && at < buf.len() && buf[at - 1] == b'\r' && buf[at] == b'\n' { at += 1; }
        // grep-matcher advances empty matches by one byte; fancy's VM must never
        // start its next search in the middle of a UTF-8 character.
        while at < buf.len() && buf[at] & 0xC0 == 0x80 { at += 1; }
        if self.mode != MatchMode::LineByLine { return self.regex.find_from_pos(buf, at).map(|m| m.map(|m| Match::new(m.start(), m.end()))); }
        // Keep the beginning of the current line for anchors and lookbehind when
        // grep-matcher asks for another match part-way through it.
        let mut start = buf[..at].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        loop {
            if start > 0 && start == buf.len() { return Ok(None); }
            let end = buf[start..].iter().position(|&b| b == b'\n').map_or(buf.len(), |i| start + i);
            let line = &buf[start..end];
            let line = if end < buf.len() { line.strip_suffix(b"\r").unwrap_or(line) } else { line };
            let pos = at.saturating_sub(start);
            if pos <= line.len() && let Some(m) = self.regex.find_from_pos(line, pos)? { return Ok(Some(Match::new(start + m.start(), start + m.end()))); }
            if end == buf.len() { return Ok(None); }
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
            Expr::Empty | Expr::Concat(_) | Expr::Alt(_) | Expr::Group(_) | Expr::Repeat { .. } => {}
            Expr::Assertion(StartLine { crlf: true } | EndLine { crlf: true } | WordBoundary | LeftWordBoundary | RightWordBoundary) => {}
            // Text anchors, \B, half-boundaries and fancy constructs use line-local input,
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
