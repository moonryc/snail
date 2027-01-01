//! Prove that the exact TS/JS splice still occupies a single declaration slot.
use std::{mem::discriminant, ops::Range, path::Path};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Class, ClassElement, Declaration, ExportDefaultDeclarationKind, Expression, Program, Statement,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};

use crate::error::Error;

pub(super) fn verify(
    path: &Path,
    language: &str,
    source: &str,
    range: Range<usize>,
    replacement: &str,
    first_suffix_line: usize,
) -> Result<(), Error> {
    let original_error = || {
        Error::invalid(
            "original range is not one complete top-level declaration or class method in source",
        )
    };
    let replacement_error = || {
        Error::invalid(
            "candidate does not preserve the source declaration or class method boundary",
        )
    };
    let extension = path.extension().and_then(|ext| ext.to_str());
    let typescript = language == "ts" || matches!(extension, Some("ts" | "tsx" | "mts" | "cts"));
    let jsx = matches!(extension, Some("tsx" | "jsx"))
        || !typescript && matches!(extension, Some("js" | "mjs" | "cjs"));
    let source_type = match extension {
        Some("mjs" | "mts") => SourceType::mjs(),
        Some("cjs" | "cts") => SourceType::cjs(),
        _ => SourceType::unambiguous(),
    }
    .with_typescript(typescript)
    .with_jsx(jsx);
    let allocator = Allocator::default();
    let original = Parser::new(&allocator, source, source_type).parse();
    if !original.errors.is_empty() || crosses_comment(&original.program.comments, &range) {
        return Err(original_error());
    }
    if includes_prologue(&original.program, &range) {
        return Err(Error::invalid(
            "original range must not include a directive prologue or hashbang",
        ));
    }
    let old = Slot::find(&original.program.body, &range).ok_or_else(original_error)?;
    let original_kind = declaration_kind(old.node).filter(|_| old.is_inside(&range));
    let original_method = if old.is_inside(&range) {
        None
    } else {
        let class = as_class(old.node, &range).ok_or_else(original_error)?;
        let method = Slot::find(&class.body.body, &range).ok_or_else(original_error)?;
        if !method.is_inside(&range) || !matches!(method.node, ClassElement::MethodDefinition(_)) {
            return Err(original_error());
        }
        Some((class, method))
    };
    if original_kind.is_none() && original_method.is_none() {
        return Err(original_error());
    }
    if has_early_error(&original.program) {
        return Err(Error::invalid(
            "original source has a JavaScript/TypeScript early syntax error",
        ));
    }

    let mut spliced = String::with_capacity(source.len() - range.len() + replacement.len());
    spliced.push_str(&source[..range.start]);
    spliced.push_str(replacement);
    spliced.push_str(&source[range.end..]);
    let edited = range.start..range.start + replacement.len();
    let allocator = Allocator::default();
    let candidate = Parser::new(&allocator, &spliced, source_type).parse();
    if includes_prologue(&candidate.program, &edited)
        || !same_prologue(&original.program, &candidate.program)
    {
        return Err(Error::invalid(
            "candidate changes the source directive prologue or hashbang",
        ));
    }
    let new = Slot::find(&candidate.program.body, &edited).ok_or_else(replacement_error)?;

    if original_kind.is_some()
        && new.span.start as usize >= edited.start
        && new.span.end as usize > edited.end
        && let Some(next) = old.after.first()
    {
        let line = first_suffix_line
            + source.as_bytes()[range.end..next.span().start as usize]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
        return Err(Error::invalid(format!(
            "the candidate would join the following statement at line {line}"
        )));
    }
    if !candidate.errors.is_empty()
        || original.program.source_type != candidate.program.source_type
        || crosses_comment(&candidate.program.comments, &edited)
        || !old.same_neighbors(&new, &range, &edited)
    {
        return Err(replacement_error());
    }
    if let Some((before, old_method)) = original_method {
        let after = as_class(new.node, &edited).ok_or_else(replacement_error)?;
        let new_method = Slot::find(&after.body.body, &edited).ok_or_else(replacement_error)?;
        if outer_span(old.span, &range) != outer_span(new.span, &edited)
            || outer_span(before.span, &range) != outer_span(after.span, &edited)
            || discriminant(old.node) != discriminant(new.node)
            || !new_method.is_inside(&edited)
            || !old_method.same_neighbors(&new_method, &range, &edited)
            || !matches!((old_method.node, new_method.node),
                (ClassElement::MethodDefinition(a), ClassElement::MethodDefinition(b))
                    if a.kind == b.kind && a.r#static == b.r#static)
        {
            return Err(replacement_error());
        }
    } else if !new.is_inside(&edited) || declaration_kind(new.node) != original_kind {
        return Err(replacement_error());
    }
    if has_early_error(&candidate.program) {
        return Err(Error::invalid(
            "candidate makes the composed source invalid: JavaScript/TypeScript early syntax error",
        ));
    }
    Ok(())
}

// OXC stores the initial directives and hashbang outside `Program::body`.
fn prologue_spans<'a>(program: &'a Program<'_>) -> impl Iterator<Item = Span> + 'a {
    program
        .hashbang
        .iter()
        .map(|hashbang| hashbang.span)
        .chain(program.directives.iter().map(|directive| directive.span))
}

fn includes_prologue(program: &Program<'_>, edit: &Range<usize>) -> bool {
    prologue_spans(program)
        .any(|span| (span.start as usize) < edit.end && (span.end as usize) > edit.start)
}

fn same_prologue(before: &Program<'_>, after: &Program<'_>) -> bool {
    prologue_spans(before)
        .map(|span| (span, span.source_text(before.source_text)))
        .eq(prologue_spans(after).map(|span| (span, span.source_text(after.source_text))))
}

fn has_early_error<'a>(program: &'a Program<'a>) -> bool {
    !SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(program)
        .errors
        .is_empty()
}

struct Slot<'a, T> {
    before: &'a [T],
    node: &'a T,
    span: Span,
    after: &'a [T],
}

impl<'a, T: GetSpan> Slot<'a, T> {
    fn find(nodes: &'a [T], range: &Range<usize>) -> Option<Self> {
        let at = nodes.partition_point(|node| node.span().end as usize <= range.start);
        let (node, after) = nodes[at..].split_first()?;
        let span = node.span();
        if span.start as usize >= range.end
            || after
                .first()
                .is_some_and(|node| (node.span().start as usize) < range.end)
        {
            return None;
        }
        Some(Self {
            before: &nodes[..at],
            node,
            span,
            after,
        })
    }

    fn is_inside(&self, range: &Range<usize>) -> bool {
        self.span.start as usize >= range.start && self.span.end as usize <= range.end
    }

    fn same_neighbors(&self, other: &Self, old: &Range<usize>, new: &Range<usize>) -> bool {
        same_spans(self.before, other.before, 0, 0)
            && same_spans(self.after, other.after, old.end, new.end)
    }
}

fn same_spans<T: GetSpan>(old: &[T], new: &[T], old_base: usize, new_base: usize) -> bool {
    let relative = |span: Span, base| (span.start as usize - base, span.end as usize - base);
    old.len() == new.len()
        && old.iter().zip(new).all(|(a, b)| {
            discriminant(a) == discriminant(b)
                && relative(a.span(), old_base) == relative(b.span(), new_base)
        })
}

fn outer_span(span: Span, edit: &Range<usize>) -> Option<(u32, usize)> {
    ((span.start as usize) <= edit.start)
        .then_some((span.start, (span.end as usize).checked_sub(edit.end)?))
}

fn crosses_comment(comments: &[oxc_ast::ast::Comment], range: &Range<usize>) -> bool {
    comments.iter().any(|comment| {
        [range.start, range.end]
            .iter()
            .any(|&edge| (comment.span.start as usize) < edge && edge < comment.span.end as usize)
    })
}

#[derive(PartialEq, Eq)]
enum Kind {
    Function,
    Binding(VariableDeclarationKind),
    ExportedFunction,
    ExportedBinding(VariableDeclarationKind),
    DefaultFunction,
}

fn declaration_kind(statement: &Statement<'_>) -> Option<Kind> {
    Some(match statement {
        Statement::FunctionDeclaration(_) => Kind::Function,
        Statement::VariableDeclaration(binding) => Kind::Binding(binding.kind),
        Statement::ExportNamedDeclaration(export) => match export.declaration.as_ref()? {
            Declaration::FunctionDeclaration(_) => Kind::ExportedFunction,
            Declaration::VariableDeclaration(binding) => Kind::ExportedBinding(binding.kind),
            _ => return None,
        },
        Statement::ExportDefaultDeclaration(export)
            if matches!(
                export.declaration,
                ExportDefaultDeclarationKind::FunctionDeclaration(_)
            ) =>
        {
            Kind::DefaultFunction
        }
        _ => return None,
    })
}

fn as_class<'a, 'tree>(
    statement: &'tree Statement<'a>,
    edit: &Range<usize>,
) -> Option<&'tree Class<'a>> {
    fn initialized_class<'a, 'tree>(
        binding: &'tree VariableDeclaration<'a>,
        edit: &Range<usize>,
    ) -> Option<&'tree Class<'a>> {
        binding.declarations.iter().find_map(|binding| {
            let Expression::ClassExpression(class) = binding.init.as_ref()? else {
                return None;
            };
            outer_span(class.span, edit)?;
            Some(class.as_ref())
        })
    }
    let class = match statement {
        Statement::ClassDeclaration(class) => class,
        Statement::VariableDeclaration(binding) => return initialized_class(binding, edit),
        Statement::ExportNamedDeclaration(export) => match export.declaration.as_ref()? {
            Declaration::ClassDeclaration(class) => class,
            Declaration::VariableDeclaration(binding) => return initialized_class(binding, edit),
            _ => return None,
        },
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::ClassDeclaration(class) => class,
            _ => return None,
        },
        Statement::ExpressionStatement(statement) => {
            let Expression::AssignmentExpression(assignment) = &statement.expression else {
                return None;
            };
            let Expression::ClassExpression(class) = &assignment.right else {
                return None;
            };
            class
        }
        _ => return None,
    };
    outer_span(class.span, edit)?;
    Some(class.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(prefix: &str, before: &str, after: &str, suffix: &str) -> Result<(), Error> {
        verify(
            Path::new("value.cjs"),
            "js",
            &format!("{prefix}{before}{suffix}"),
            prefix.len()..prefix.len() + before.len(),
            after,
            2 + prefix.bytes().filter(|&b| b == b'\n').count(),
        )
    }

    #[test]
    fn splice_refuses_directive_changes_but_preserves_the_prologue_outside_the_range() {
        let declaration = "const f = x => x;\n";
        let with_directive = "'use strict'\nconst f = x => x;\n";
        let with_hashbang = "#!/usr/bin/env node\nconst f = x => x;\n";
        for (before, after) in [
            (declaration, with_directive),
            (with_directive, declaration),
            (with_directive, "'use strict'\nconst f = x => 2 * x;\n"),
            (declaration, with_hashbang),
            (with_hashbang, declaration),
        ] {
            let error =
                check("", before, after, "function outside() { return this; }\n").unwrap_err();
            assert!(
                error.message.contains("directive prologue or hashbang"),
                "{error}"
            );
        }
        check(
            "#!/usr/bin/env node\n'use strict'\n",
            declaration,
            "const f = x => 2 * x;\n",
            "",
        )
        .unwrap();
    }

    #[test]
    fn splice_refuses_early_syntax_error_in_the_composed_source() {
        let error = check(
            "",
            "const f = x => x;\n",
            "const other = x => x;\n",
            "const other = 2;\n",
        )
        .unwrap_err();
        assert!(
            error.message.contains("candidate") && error.message.contains("early syntax error"),
            "{error}"
        );
    }

    #[test]
    fn splice_blames_the_original_for_a_partial_source_declaration() {
        let error = check("", "const f = x => x\n", "const f = x => x;\n", "+ 1;\n").unwrap_err();
        assert!(error.message.contains("original range"), "{error}");
    }
}
