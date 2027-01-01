//! Check function bindings against the real statement boundary, not a slice's EOF.
use crate::{error::Error, source_lex::mask_js};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Comment, Declaration, Statement};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use std::ops::Range;

pub(super) fn validate(
    source: &str,
    selected: Range<usize>,
    typescript: bool,
    jsx: bool,
) -> Result<(), Error> {
    // Keep the existing lexical policy for functions and class methods. In
    // particular, a binding's expression can keep going on a later line even
    // when the selected text is a syntactically valid function on its own.
    let Some(masked) = mask_js(&source[selected.clone()]) else {
        return Ok(()); // The ordinary range gate handles lexical failures.
    };
    let text = masked.trim_start();
    let inner = text
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(text, str::trim_start);
    if super::binding_rest(inner).is_none() {
        return Ok(());
    }
    let allocator = Allocator::default();
    let source_type = SourceType::unambiguous()
        .with_typescript(typescript)
        .with_jsx(jsx);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    let mut matcher = BindingMatch {
        source,
        selected,
        comments: &parsed.program.comments,
        found: false,
    };
    if parsed.errors.is_empty() {
        matcher.visit_program(&parsed.program);
    }
    if matcher.found {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "code_file range must contain one complete function binding (starting at line {})",
            crate::source_lex::line_at(source, matcher.selected.start)
        )))
    }
}

struct BindingMatch<'s> {
    source: &'s str,
    selected: Range<usize>,
    comments: &'s [Comment],
    found: bool,
}

impl BindingMatch<'_> {
    fn only_trivia(&self, mut start: usize, end: usize) -> bool {
        let first = self
            .comments
            .partition_point(|c| c.span.end as usize <= start);
        for comment in &self.comments[first..] {
            let before = comment.span.start as usize;
            if before >= end {
                break;
            }
            let after = comment.span.end as usize;
            if before < start || after > end || !self.source[start..before].trim().is_empty() {
                return false;
            }
            start = after;
        }
        self.source[start..end].trim().is_empty()
    }
}

impl<'a> Visit<'a> for BindingMatch<'_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        let span = statement.span();
        let (start, end) = (span.start as usize, span.end as usize);
        if self.found || start >= self.selected.end || end <= self.selected.start {
            return;
        }
        // Match only a declaration statement (not e.g. a for-loop initializer).
        let binding = match statement {
            Statement::VariableDeclaration(binding) => Some(binding),
            Statement::ExportNamedDeclaration(export) => match &export.declaration {
                Some(Declaration::VariableDeclaration(binding)) => Some(binding),
                _ => None,
            },
            _ => None,
        };
        if binding.is_some_and(|decl| decl.declarations.len() == 1)
            && self.selected.start <= start
            && end <= self.selected.end
            && self.only_trivia(self.selected.start, start)
            && self.only_trivia(end, self.selected.end)
        {
            self.found = true;
        } else {
            walk::walk_statement(self, statement);
        }
    }
}
