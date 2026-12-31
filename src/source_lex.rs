//! Whole-file source-range lexical boundaries. Fail closed on ambiguous tokens.
use crate::error::Error;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(crate) struct LexFailure {
    offset: usize,
    reason: &'static str,
}
impl LexFailure {
    fn new(offset: usize, reason: &'static str) -> Self {
        Self { offset, reason }
    }
    pub(crate) fn range_error(self, text: &str) -> Error {
        Error::invalid(format!(
            "unsupported source context at line {}: {}",
            line_at(text, self.offset),
            self.reason
        ))
    }
}

pub(crate) fn line_at(text: &str, offset: usize) -> usize {
    1 + text.as_bytes()[..offset]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}

pub(crate) fn boundaries(
    text: &str,
    language: &str,
    start: usize,
    end: usize,
) -> Result<(), Error> {
    let invalid = || {
        Error::invalid(
            "unsupported source context: code_file boundary is inside a comment or literal, or source lexing is ambiguous",
        )
    };
    if language == "sql" {
        use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};
        let location = |offset: usize| {
            let before = &text[..offset];
            Location::new(
                before.bytes().filter(|b| *b == b'\n').count() as u64 + 1,
                before.rsplit('\n').next().unwrap_or("").chars().count() as u64 + 1,
            )
        };
        let (start, end) = (location(start), location(end));
        let tokens = Tokenizer::new(&sqlparser::dialect::PostgreSqlDialect {}, text)
            .tokenize_with_location()
            .map_err(|_| invalid())?;
        for token in tokens {
            let protected = match &token.token {
                Token::Whitespace(
                    Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_),
                ) => true,
                Token::Word(word) => word.quote_style.is_some(),
                Token::Placeholder(_) | Token::Number(..) => false,
                token => {
                    let s = token.to_string();
                    s.contains('\'') || s.starts_with('"') || s.starts_with('$')
                }
            };
            if protected
                && [start, end]
                    .iter()
                    .any(|p| token.span.start < *p && *p < token.span.end)
            {
                return Err(invalid());
            }
        }
    } else {
        let (spans, _) = js_scan(text).map_err(|failure| failure.range_error(text))?;
        for (offset, line_offset) in [(start, start), (end, end.saturating_sub(1))] {
            if let Some(span) = spans.iter().find(|s| s.start < offset && offset < s.end) {
                let token = match text.as_bytes()[span.start] {
                    b'`' => "template literal",
                    b'\'' | b'"' => "string literal",
                    b'/' if matches!(text.as_bytes().get(span.start + 1), Some(b'/' | b'*')) => {
                        "comment"
                    }
                    _ => "regular expression literal",
                };
                return Err(Error::invalid(format!(
                    "unsupported source context at line {}: code_file boundary is inside a {token}",
                    line_at(text, line_offset)
                )));
            }
        }
    }
    Ok(())
}

/// JSX may change how quotes/comments in all later text are read. Stop at the
/// first lexical JSX candidate, before an apostrophe in JSX text can confuse
/// the ordinary JS lexer. UI imports alone are not JSX.
pub(crate) fn source_context(text: &str, jsx_possible: bool) -> Result<Option<usize>, LexFailure> {
    let initial = Js {
        bytes: text.as_bytes(),
        position: 0,
        frames: vec![Frame::code(None)],
        protected: Vec::new(),
        depth: 0,
    };
    let mut pending = vec![initial];
    let mut found = None;
    let mut steps = 0usize;
    while let Some(mut state) = pending.pop() {
        while state.position < state.bytes.len() {
            if steps > 64 * 1024 * 1024 || pending.len() > 8 || state.protected.len() > 262_144 {
                return Err(LexFailure::new(
                    state.position,
                    "source lexing limit exceeded",
                ));
            }
            let position = state.position;
            let code = matches!(state.frames.last(), Some(Frame::Code { .. }));
            let rest = text.get(position..).unwrap_or_default();
            let comment = rest.starts_with("//") || rest.starts_with("/*");
            let quoted = rest.starts_with(['\'', '"']);
            if code
                && (rest.starts_with("<!--")
                    || rest.starts_with("-->")
                    || rest.starts_with(['\u{2028}', '\u{2029}']))
            {
                return Err(LexFailure::new(
                    position,
                    "legacy HTML comment marker or Unicode line separator",
                ));
            }
            if jsx_possible && state.bytes[position] == b'<' && code {
                let rest = &text[position..];
                let limit = rest.len().min(4096);
                let limit = (0..=limit)
                    .rev()
                    .find(|i| rest.is_char_boundary(*i))
                    .unwrap();
                let tag_end = rest[..limit]
                    .char_indices()
                    .skip(1)
                    .find(|(_, c)| matches!(c, '>' | '<' | '\n' | '\r'))
                    .map(|(i, c)| i + usize::from(c == '>'))
                    .unwrap_or(limit);
                let tag = &rest[..tag_end];
                let definite =
                    (tag.starts_with("</") || tag.starts_with("<>") || tag.ends_with("/>"))
                        && crate::manifest::looks_like_ui(tag);
                let name_end = rest[1..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || "_.:-".contains(c)))
                    .map(|i| i + 1)
                    .unwrap_or(rest.len());
                let opening = rest.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
                    && rest
                        .as_bytes()
                        .get(name_end)
                        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'));
                if (definite || opening)
                    && !matches!(state.previous(), Previous::Value | Previous::Property)
                {
                    // JSX makes later quotes uninterpretable to this ordinary
                    // lexer: conservatively reject special markers in its suffix.
                    if rest.contains(['\u{2028}', '\u{2029}'])
                        || rest.contains("<!--")
                        || rest.contains("-->")
                    {
                        return Err(LexFailure::new(
                            position,
                            "legacy HTML comment marker or Unicode line separator",
                        ));
                    }
                    found = Some(found.map_or(position, |old: usize| old.min(position)));
                    break;
                }
            }
            let next = state.step();
            if code && !quoted {
                let end = if next.is_err() && comment {
                    text.len()
                } else {
                    state.position
                };
                let consumed = text.get(position..end).unwrap_or_default();
                if consumed.contains(['\u{2028}', '\u{2029}'])
                    || (!comment && (consumed.contains("<!--") || consumed.contains("-->")))
                {
                    return Err(LexFailure::new(
                        position,
                        "legacy HTML comment marker or Unicode line separator",
                    ));
                }
            }
            steps += state.position.saturating_sub(position);
            match next {
                Ok(Some(other)) => pending.push(other),
                Ok(None) => (),
                Err(_) => break,
            }
        }
    }
    Ok(found)
}
pub(crate) fn top_level_prefix(text: &str) -> bool {
    js_scan(text).is_ok_and(|(_, depths)| depths.iter().all(|depth| *depth == 0))
}
pub(crate) fn mask_js(text: &str) -> Option<String> {
    mask_js_impl(text, false)
}
// The UI heuristic needs genuine opening quotes to recognize React imports.
// In particular, an inner literal's quote must not survive an enclosing template.
pub(crate) fn mask_js_with_quotes(text: &str) -> Option<String> {
    mask_js_impl(text, true)
}
fn mask_js_impl(text: &str, keep_quotes: bool) -> Option<String> {
    let mut bytes = text.as_bytes().to_vec();
    let mut covered = 0;
    for span in js_spans(text)? {
        let start = span.start.max(covered);
        if start >= span.end {
            continue;
        }
        let retain =
            keep_quotes && start == span.start && matches!(bytes[start], b'\'' | b'"' | b'`');
        covered = span.end;
        for byte in &mut bytes[start + usize::from(retain)..covered] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(bytes).ok()
}
// All valid lexical readings contribute protected spans. A boundary is accepted
// only when every reading considers it live. Most slashes have a unique reading;
// only parser-context-dependent predecessors branch (bounded work, fail closed).
pub(crate) fn js_spans(text: &str) -> Option<Vec<Range<usize>>> {
    js_scan(text).ok().map(|(spans, _)| spans)
}
fn js_scan(text: &str) -> Result<(Vec<Range<usize>>, Vec<usize>), LexFailure> {
    let initial = Js {
        bytes: text.as_bytes(),
        position: 0,
        frames: vec![Frame::code(None)],
        protected: Vec::new(),
        depth: 0,
    };
    let mut pending = vec![initial];
    let mut valid = Vec::new();
    let mut branches = 0;
    let mut valid_readings = 0;
    let mut depths = Vec::new();
    let mut scanned = 0usize;
    let mut furthest_failure = None;
    while let Some(mut state) = pending.pop() {
        let mut succeeded = true;
        while state.position < state.bytes.len() {
            if pending.len() > 8 || state.protected.len() > 262_144 || scanned > 64 * 1024 * 1024 {
                return Err(LexFailure::new(
                    state.position,
                    "source lexing limit exceeded",
                ));
            }
            let before = state.position;
            let next = state.step();
            scanned += state.position.saturating_sub(before);
            match next {
                Ok(Some(other)) => {
                    branches += 1;
                    if branches > 256 {
                        return Err(LexFailure::new(
                            before,
                            "too many ambiguous regular expressions and divisions",
                        ));
                    }
                    pending.push(other);
                }
                Ok(None) => (),
                Err(failure) => {
                    if furthest_failure.is_none_or(|(progress, _)| progress < state.position) {
                        furthest_failure = Some((state.position, failure));
                    }
                    succeeded = false;
                    break;
                }
            }
        }
        if succeeded && let Some(failure) = state.incomplete_template() {
            furthest_failure = Some((state.position, failure));
            succeeded = false;
        }
        if succeeded {
            valid_readings += 1;
            depths.push(state.depth);
            valid.extend(state.protected);
            valid.sort_unstable_by_key(|s| (s.start, s.end));
            valid.dedup();
            if valid.len() > 262_144 {
                return Err(LexFailure::new(
                    state.position,
                    "source lexing limit exceeded",
                ));
            }
        }
    }
    if valid_readings == 0 {
        Err(furthest_failure.expect("a rejected reading has a reason").1)
    } else {
        Ok((valid, depths))
    }
}
pub(crate) fn close_delimiter(open: u8) -> u8 {
    match open {
        b'{' => b'}',
        b'[' => b']',
        b'(' => b')',
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy)]
enum Previous {
    Value,
    Operator,
    Property,
    Unsure,
}
#[derive(Clone)]
enum Frame {
    Code {
        interpolation: Option<Interpolation>,
        previous: Previous,
        control: bool,
        parens: Vec<bool>,
    },
    Template {
        start: usize,
    },
}
#[derive(Clone)]
struct Interpolation {
    start: usize,
    delimiters: Vec<u8>,
}
impl Frame {
    fn code(interpolation: Option<Interpolation>) -> Self {
        Self::Code {
            interpolation,
            previous: Previous::Operator,
            control: false,
            parens: Vec::new(),
        }
    }
}
#[derive(Clone)]
struct Js<'a> {
    bytes: &'a [u8],
    position: usize,
    frames: Vec<Frame>,
    protected: Vec<Range<usize>>,
    depth: usize,
}
impl Js<'_> {
    fn previous(&self) -> Previous {
        match self.frames.last().unwrap() {
            Frame::Code { previous, .. } => *previous,
            _ => Previous::Operator,
        }
    }
    fn set_previous(&mut self, value: Previous) {
        if let Some(Frame::Code {
            previous, control, ..
        }) = self.frames.last_mut()
        {
            *previous = value;
            *control = false;
        }
    }
    fn incomplete_template(&self) -> Option<LexFailure> {
        match self.frames.last().unwrap() {
            Frame::Template { start } => Some(LexFailure::new(*start, "unclosed template literal")),
            Frame::Code {
                interpolation: Some(interpolation),
                ..
            } => Some(LexFailure::new(
                interpolation.start,
                "unclosed template interpolation",
            )),
            _ => None,
        }
    }
    fn step(&mut self) -> Result<Option<Self>, LexFailure> {
        let start = self.position;
        if self.frames.len() > 128 {
            return Err(LexFailure::new(start, "template nesting limit exceeded"));
        }
        let b = self.bytes[start];
        if matches!(self.frames.last(), Some(Frame::Template { .. })) {
            match b {
                b'\\' => {
                    self.position += 2;
                    if self.position > self.bytes.len() {
                        return Err(self.incomplete_template().unwrap());
                    }
                }
                b'`' => {
                    self.position += 1;
                    let Frame::Template { start } = self.frames.pop().unwrap() else {
                        unreachable!()
                    };
                    self.protected.push(start..self.position);
                    self.set_previous(Previous::Value);
                }
                b'$' if self.bytes.get(start + 1) == Some(&b'{') => {
                    self.position += 2;
                    self.frames.push(Frame::code(Some(Interpolation {
                        start,
                        delimiters: Vec::new(),
                    })));
                }
                _ => self.position += 1,
            }
            return Ok(None);
        }
        if let Some(Frame::Code {
            interpolation: Some(interpolation),
            ..
        }) = self.frames.last_mut()
        {
            match b {
                b'}' if interpolation.delimiters.is_empty() => {
                    self.position += 1;
                    self.frames.pop();
                    return Ok(None);
                }
                b'{' | b'(' | b'[' => interpolation.delimiters.push(b),
                b'}' | b')' | b']'
                    if interpolation.delimiters.pop().map(close_delimiter) != Some(b) =>
                {
                    return Err(LexFailure::new(
                        start,
                        "mismatched delimiter in template interpolation",
                    ));
                }
                _ => (),
            }
        }
        match b {
            b'\'' | b'"' => {
                self.string()
                    .ok_or_else(|| LexFailure::new(start, "unclosed string literal"))?;
                self.set_previous(Previous::Value);
            }
            b'`' => {
                self.position += 1;
                self.frames.push(Frame::Template { start });
            }
            b'/' if self.bytes.get(start + 1) == Some(&b'/') => {
                self.position += 2;
                while self.position < self.bytes.len() && !self.linebreak(self.position) {
                    self.position += 1;
                }
                self.protected.push(start..self.position);
            }
            b'/' if self.bytes.get(start + 1) == Some(&b'*') => {
                self.position += 2;
                while self.position + 1 < self.bytes.len()
                    && &self.bytes[self.position..self.position + 2] != b"*/"
                {
                    self.position += 1;
                }
                if self.position + 1 >= self.bytes.len() {
                    return Err(LexFailure::new(start, "unclosed block comment"));
                }
                self.position += 2;
                self.protected.push(start..self.position);
            }
            b'/' => match self.previous() {
                Previous::Value => {
                    self.position += 1;
                    self.set_previous(Previous::Operator);
                }
                Previous::Operator | Previous::Property => {
                    self.regex().ok_or_else(|| {
                        LexFailure::new(start, "unclosed regular expression literal")
                    })?;
                    self.set_previous(Previous::Value);
                }
                Previous::Unsure => {
                    let mut alternative = self.clone();
                    // Division is one reading; the regex reading is retained
                    // only if it forms a closed, line-bounded lexical token.
                    self.position += 1;
                    self.set_previous(Previous::Operator);
                    if alternative.regex().is_some() {
                        alternative.set_previous(Previous::Value);
                        return Ok(Some(alternative));
                    }
                }
            },
            b'(' => {
                if let Some(Frame::Code {
                    control,
                    parens,
                    previous,
                    ..
                }) = self.frames.last_mut()
                {
                    parens.push(*control);
                    *control = false;
                    *previous = Previous::Operator;
                }
                self.position += 1;
            }
            b')' => {
                let control = match self.frames.last_mut() {
                    Some(Frame::Code { parens, .. }) => parens.pop().unwrap_or(false),
                    _ => false,
                };
                self.set_previous(if control {
                    Previous::Unsure
                } else {
                    Previous::Value
                });
                self.position += 1;
            }
            b'.' | b'#' => {
                self.position += 1;
                self.set_previous(Previous::Property);
            }
            b'[' => {
                self.position += 1;
                self.set_previous(Previous::Operator);
            }
            b']' => {
                self.position += 1;
                self.set_previous(Previous::Value);
            }
            b'{' => {
                if self.frames.len() == 1 {
                    self.depth += 1;
                }
                self.position += 1;
                self.set_previous(Previous::Operator);
            }
            b'}' => {
                if self.frames.len() == 1 {
                    self.depth = self
                        .depth
                        .checked_sub(1)
                        .ok_or_else(|| LexFailure::new(start, "unexpected '}'"))?;
                }
                self.position += 1;
                self.set_previous(Previous::Unsure);
            }
            b'+' | b'-' if self.bytes.get(start + 1) == Some(&b) => {
                self.position += 2;
                self.set_previous(Previous::Unsure);
            }
            b'!' if matches!(self.previous(), Previous::Value) => {
                self.position += 1;
                self.set_previous(Previous::Unsure);
            }
            b if b.is_ascii_whitespace() => self.position += 1,
            b if b.is_ascii_digit() => {
                self.position += 1;
                while self.position < self.bytes.len()
                    && (self.bytes[self.position].is_ascii_alphanumeric()
                        || matches!(self.bytes[self.position], b'.' | b'_'))
                {
                    self.position += 1;
                }
                self.set_previous(Previous::Value);
            }
            b if b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') || b >= 128 => {
                self.position += 1;
                while self.position < self.bytes.len()
                    && (self.bytes[self.position].is_ascii_alphanumeric()
                        || matches!(self.bytes[self.position], b'_' | b'$')
                        || self.bytes[self.position] >= 128)
                {
                    self.position += 1;
                }
                let word = &self.bytes[start..self.position];
                let property = matches!(self.previous(), Previous::Property);
                let contextual = !property && matches!(word, b"await" | b"yield" | b"of");
                let control = !property
                    && matches!(
                        word,
                        b"if" | b"while" | b"for" | b"with" | b"switch" | b"catch"
                    );
                let operator = !matches!(self.previous(), Previous::Property)
                    && (control
                        || matches!(
                            word,
                            b"return"
                                | b"throw"
                                | b"case"
                                | b"delete"
                                | b"void"
                                | b"typeof"
                                | b"instanceof"
                                | b"in"
                                | b"of"
                                | b"yield"
                                | b"await"
                                | b"else"
                                | b"do"
                                | b"new"
                                | b"break"
                                | b"continue"
                                | b"debugger"
                                | b"default"
                        ));
                self.set_previous(if contextual {
                    Previous::Unsure
                } else if operator {
                    Previous::Operator
                } else {
                    Previous::Value
                });
                if let Some(Frame::Code {
                    control: pending, ..
                }) = self.frames.last_mut()
                {
                    *pending = control;
                }
            }
            _ => {
                self.position += 1;
                self.set_previous(Previous::Operator);
            }
        }
        Ok(None)
    }
    fn linebreak(&self, offset: usize) -> bool {
        matches!(self.bytes.get(offset), Some(b'\n' | b'\r'))
            || matches!(
                self.bytes.get(offset..offset + 3),
                Some([0xe2, 0x80, 0xa8 | 0xa9])
            )
    }
    fn string(&mut self) -> Option<()> {
        let start = self.position;
        let quote = self.bytes[start];
        self.position += 1;
        while self.position < self.bytes.len() {
            match self.bytes[self.position] {
                b'\\' => {
                    self.position += 1;
                    if self.position >= self.bytes.len() {
                        return None;
                    }
                    if self.bytes[self.position] == b'\r'
                        && self.bytes.get(self.position + 1) == Some(&b'\n')
                    {
                        self.position += 1;
                    }
                    self.position += 1;
                }
                b if b == quote => {
                    self.position += 1;
                    self.protected.push(start..self.position);
                    return Some(());
                }
                b'\n' | b'\r' => return None,
                _ => self.position += 1,
            }
        }
        None
    }
    fn regex(&mut self) -> Option<()> {
        let start = self.position;
        self.position += 1;
        let mut class = false;
        while self.position < self.bytes.len() {
            match self.bytes[self.position] {
                b'\n' | b'\r' => return None,
                b'\\' => {
                    self.position += 2;
                    if self.position > self.bytes.len()
                        || matches!(self.bytes[self.position - 1], b'\n' | b'\r')
                    {
                        return None;
                    }
                }
                b'[' => {
                    class = true;
                    self.position += 1;
                }
                b']' => {
                    class = false;
                    self.position += 1;
                }
                b'/' if !class => {
                    self.position += 1;
                    while self.position < self.bytes.len()
                        && self.bytes[self.position].is_ascii_alphabetic()
                    {
                        self.position += 1;
                    }
                    self.protected.push(start..self.position);
                    return Some(());
                }
                _ => self.position += 1,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_templates_comments_escapes_and_live_neighbors() {
        let text = "const text = `outer ${ {x: `inner ${'/*'}`} }\nfunction f(){return 1}\n`;\nfunction f(){return 2}\n";
        let start = text.find("function f").unwrap();
        assert!(boundaries(text, "js", start, start + 25).is_err());
        let start = text.rfind("function f").unwrap();
        assert!(boundaries(text, "js", start, text.len()).is_ok());
        assert!(boundaries("/* missing end", "js", 0, 2).is_err());
    }
}

/// Inspect identifier tokens in code, including recursively nested template
/// interpolations. Whole-template masking remains unchanged for range checks.
pub(crate) fn identifier_uses(text: &str, names: &[&str]) -> Option<Vec<bool>> {
    if text.len() > 256 * 1024 {
        return None;
    }
    let initial = Js {
        bytes: text.as_bytes(),
        position: 0,
        frames: vec![Frame::code(None)],
        protected: Vec::new(),
        depth: 0,
    };
    let mut pending = vec![(initial, vec![false; names.len()], 0)];
    let mut found = vec![false; names.len()];
    let mut valid = false;
    let mut branches = 0;
    let mut scanned = 0usize;
    while let Some((mut state, mut used, mut covered_to)) = pending.pop() {
        let mut succeeded = true;
        while state.position < state.bytes.len() {
            if pending.len() > 8 || state.protected.len() > 262_144 || scanned > 64 * 1024 * 1024 {
                return None;
            }
            let before = state.position;
            let code = matches!(state.frames.last(), Some(Frame::Code { .. }));
            let next = state.step();
            scanned += state.position.saturating_sub(before);
            // Escaped identifiers may span several boundary-lexer steps;
            // Unicode whitespace may also join a later token to that step.
            if code && state.position > covered_to {
                covered_to = inspect_word_step(
                    text,
                    before.max(covered_to),
                    state.position,
                    names,
                    &mut used,
                )?;
            }
            match next {
                Ok(Some(other)) => {
                    branches += 1;
                    if branches > 256 {
                        return None;
                    }
                    pending.push((other, used.clone(), covered_to));
                }
                Ok(None) => (),
                Err(_) => {
                    succeeded = false;
                    break;
                }
            }
        }
        if succeeded && state.position == text.len() && state.frames.len() == 1 {
            valid = true;
            for (found, used) in found.iter_mut().zip(used) {
                *found |= used;
            }
        }
    }
    valid.then_some(found)
}
fn identifier_char(text: &str, start: usize) -> Option<(char, usize)> {
    let rest = text.get(start..)?;
    if let Some(rest) = rest.strip_prefix("\\u") {
        let (digits, consumed) = if let Some(rest) = rest.strip_prefix('{') {
            let end = rest.find('}')?;
            if !(1..=6).contains(&end) {
                return None;
            }
            (&rest[..end], 4 + end)
        } else {
            (rest.get(..4)?, 6)
        };
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some((
            char::from_u32(u32::from_str_radix(digits, 16).ok()?)?,
            start + consumed,
        ))
    } else {
        let c = rest.chars().next()?;
        (c != '\\').then_some((c, start + c.len_utf8()))
    }
}
fn word_character(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '$')
        || (!c.is_ascii() && !c.is_whitespace() && c != '\u{feff}')
}
fn inspect_word_step(
    text: &str,
    start: usize,
    end: usize,
    names: &[&str],
    used: &mut [bool],
) -> Option<usize> {
    let b = *text.as_bytes().get(start)?;
    if !(b.is_ascii_alphabetic() || matches!(b, b'_' | b'$' | b'\\') || b >= 128) {
        return Some(start);
    }
    let mut cursor = start;
    while cursor < end {
        let (c, next) = identifier_char(text, cursor)?;
        if !word_character(c) {
            cursor = next;
            continue;
        }
        let mut word = String::new();
        while cursor < text.len() {
            let (c, next) = identifier_char(text, cursor)?;
            if !word_character(c) {
                break;
            }
            word.push(c);
            cursor = next;
        }
        for (name, used) in names.iter().zip(used.iter_mut()) {
            *used |= word == *name;
        }
    }
    Some(cursor)
}

#[cfg(test)]
mod identifier_inspection_tests {
    use super::*;
    #[test]
    fn interpolation_identifiers_are_code_but_literal_text_is_not() {
        let names = ["this", "super", "Pricing"];
        for (code, expected) in [
            (
                r#"f(x) { return `this super Pricing ${x}`; }"#,
                vec![false, false, false],
            ),
            (
                r#"f(x) { return `\${this.x}`; }"#,
                vec![false, false, false],
            ),
            (
                r#"f(x) { return `${`nested${this.x}`}`; }"#,
                vec![true, false, false],
            ),
            (
                r#"f(x) { return `${super.f(x)}`; }"#,
                vec![false, true, false],
            ),
            (
                r#"f(x) { return `${`nested${Pricing.rate}`}`; }"#,
                vec![false, false, true],
            ),
            (
                r#"f(x) { return Pr\u0069cing.rate; }"#,
                vec![false, false, true],
            ),
            (
                r#"f(x) { return \u{50}ricing.rate; }"#,
                vec![false, false, true],
            ),
            (
                "f(x) { return \u{a0}Pricing.rate; }",
                vec![false, false, true],
            ),
            (
                r#"f(x) { return `${'this Pricing'}${/super/.test(x)}`; }"#,
                vec![false, false, false],
            ),
            (
                "f(x) { const Pricing={}; return Pr\\u0069cing\u{a0}in\u{a0}this; }",
                vec![true, false, true],
            ),
        ] {
            assert_eq!(identifier_uses(code, &names), Some(expected), "{code}");
        }
    }
}
