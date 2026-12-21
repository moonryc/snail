//! Whole-file source-range lexical boundaries. Fail closed on ambiguous tokens.
use crate::error::Error;
use std::ops::Range;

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
        let spans = js_spans(text).ok_or_else(invalid)?;
        if spans
            .iter()
            .any(|s| [start, end].iter().any(|p| s.start < *p && *p < s.end))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

/// JSX may change how quotes/comments in all later text are read. Stop at the
/// first lexical JSX candidate, before an apostrophe in JSX text can confuse
/// the ordinary JS lexer. UI imports alone are not JSX.
pub(crate) fn source_context(text: &str, jsx_possible: bool) -> Result<Option<usize>, ()> {
    let initial = Js {
        bytes: text.as_bytes(),
        position: 0,
        frames: vec![Frame::code(0)],
        protected: Vec::new(),
        depth: 0,
    };
    let mut pending = vec![initial];
    let mut found = None;
    let mut steps = 0usize;
    while let Some(mut state) = pending.pop() {
        while state.position < state.bytes.len() {
            if steps > 64 * 1024 * 1024 || pending.len() > 8 || state.protected.len() > 262_144 {
                return Err(());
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
                return Err(());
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
                        return Err(());
                    }
                    found = Some(found.map_or(position, |old: usize| old.min(position)));
                    break;
                }
            }
            let next = state.step();
            if code && !quoted {
                let end = if next.is_none() && comment {
                    text.len()
                } else {
                    state.position
                };
                let consumed = text.get(position..end).unwrap_or_default();
                if consumed.contains(['\u{2028}', '\u{2029}'])
                    || (!comment && (consumed.contains("<!--") || consumed.contains("-->")))
                {
                    return Err(());
                }
            }
            steps += state.position.saturating_sub(position);
            match next {
                Some(Some(other)) => pending.push(other),
                Some(None) => (),
                None => break,
            }
        }
    }
    Ok(found)
}
pub(crate) fn top_level_prefix(text: &str) -> bool {
    js_scan(text).is_some_and(|(_, depths)| depths.iter().all(|depth| *depth == 0))
}
pub(crate) fn mask_js(text: &str) -> Option<String> {
    let mut bytes = text.as_bytes().to_vec();
    for span in js_spans(text)? {
        for byte in &mut bytes[span] {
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
    js_scan(text).map(|(spans, _)| spans)
}
fn js_scan(text: &str) -> Option<(Vec<Range<usize>>, Vec<usize>)> {
    let initial = Js {
        bytes: text.as_bytes(),
        position: 0,
        frames: vec![Frame::code(0)],
        protected: Vec::new(),
        depth: 0,
    };
    let mut pending = vec![initial];
    let mut valid = Vec::new();
    let mut branches = 0;
    let mut valid_readings = 0;
    let mut depths = Vec::new();
    let mut scanned = 0usize;
    while let Some(mut state) = pending.pop() {
        let mut succeeded = true;
        while state.position < state.bytes.len() {
            if pending.len() > 8 || state.protected.len() > 262_144 || scanned > 64 * 1024 * 1024 {
                return None;
            }
            let before = state.position;
            let next = state.step();
            scanned += state.position.saturating_sub(before);
            match next {
                Some(Some(other)) => {
                    branches += 1;
                    if branches > 256 {
                        return None;
                    }
                    pending.push(other);
                }
                Some(None) => (),
                None => {
                    succeeded = false;
                    break;
                }
            }
        }
        if succeeded && state.position == state.bytes.len() && state.frames.len() == 1 {
            valid_readings += 1;
            depths.push(state.depth);
            valid.extend(state.protected);
            valid.sort_unstable_by_key(|s| (s.start, s.end));
            valid.dedup();
            if valid.len() > 262_144 {
                return None;
            }
        }
    }
    if valid_readings == 0 {
        None
    } else {
        Some((valid, depths))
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
        braces: usize,
        previous: Previous,
        control: bool,
        parens: Vec<bool>,
    },
    Template {
        start: usize,
    },
}
impl Frame {
    fn code(braces: usize) -> Self {
        Self::Code {
            braces,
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
    fn step(&mut self) -> Option<Option<Self>> {
        if self.frames.len() > 128 {
            return None;
        }
        let start = self.position;
        let b = self.bytes[start];
        if matches!(self.frames.last(), Some(Frame::Template { .. })) {
            match b {
                b'\\' => {
                    self.position += 2;
                    if self.position > self.bytes.len() {
                        return None;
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
                    self.frames.push(Frame::code(1));
                }
                _ => self.position += 1,
            }
            return Some(None);
        }
        match b {
            b'\'' | b'"' => {
                self.string()?;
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
                    return None;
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
                    self.regex()?;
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
                        return Some(Some(alternative));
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
                if let Some(Frame::Code { braces, .. }) = self.frames.last_mut()
                    && *braces > 0
                {
                    *braces += 1;
                }
                self.position += 1;
                self.set_previous(Previous::Operator);
            }
            b'}' => {
                if self.frames.len() == 1 {
                    self.depth = self.depth.checked_sub(1)?;
                }
                self.position += 1;
                if let Some(Frame::Code { braces, .. }) = self.frames.last_mut()
                    && *braces > 0
                {
                    *braces -= 1;
                    if *braces == 0 {
                        self.frames.pop();
                        return Some(None);
                    }
                }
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
        Some(None)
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
        frames: vec![Frame::code(0)],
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
                Some(Some(other)) => {
                    branches += 1;
                    if branches > 256 {
                        return None;
                    }
                    pending.push((other, used.clone(), covered_to));
                }
                Some(None) => (),
                None => {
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
