use super::function_shape;
use crate::{error::Error, manifest::is_identifier, source_lex::mask_js};

#[derive(Clone)]
pub(crate) struct Fragment {
    pub code: String,
    pub source: String,
    export: String,
    default: bool,
    method: Option<Method>,
}
#[derive(Clone)]
struct Method {
    name: String,
    modifiers: String,
    asynchronous: bool,
}
fn invalid() -> Error {
    Error::invalid(
        "code_file range must contain one complete function declaration, binding or class method",
    )
}
impl Fragment {
    pub fn parse(source: &str, prefix: &str, entry: Option<&str>) -> Result<Self, Error> {
        let masked = mask_js(source).ok_or_else(invalid)?;
        let mut inner = masked.trim_start();
        let mut export = String::new();
        let mut default = false;
        if let Some(rest) = inner
            .strip_prefix("export")
            .filter(|r| r.starts_with(char::is_whitespace))
        {
            if !crate::source_lex::top_level_prefix(prefix) {
                return Err(invalid());
            }
            inner = rest.trim_start();
            if let Some(rest) = inner
                .strip_prefix("default")
                .filter(|r| r.starts_with(char::is_whitespace))
            {
                default = true;
                inner = rest.trim_start();
            }
            export = source[..masked.len() - inner.len()].to_owned();
        }
        let mut code = if export.is_empty() {
            source.to_owned()
        } else {
            source[export.len()..].to_owned()
        };
        if default {
            let mask = mask_js(&code).ok_or_else(invalid)?;
            let text = mask.trim_start();
            let text = text.strip_prefix("async ").unwrap_or(text);
            if let Some(rest) = text.strip_prefix("function")
                && rest.trim_start().starts_with('(')
            {
                let name = entry.unwrap_or("default_function");
                if !is_identifier(name) {
                    return Err(invalid());
                }
                let offset = mask.len() - rest.len();
                code.insert_str(offset, &format!(" {name}"));
            }
        }
        if function_shape(&code) {
            if default
                && !mask_js(&code)
                    .ok_or_else(invalid)?
                    .trim_start()
                    .strip_prefix("async ")
                    .unwrap_or(code.trim_start())
                    .starts_with("function ")
            {
                return Err(invalid());
            }
            return Ok(Self {
                code,
                source: source.into(),
                export,
                default,
                method: None,
            });
        }
        if !export.is_empty() || !class_member_prefix(prefix) {
            return Err(invalid());
        }
        let (method, code) = method(source)?;
        Ok(Self {
            code,
            source: source.into(),
            export,
            default,
            method: Some(method),
        })
    }
    pub fn validate_method_candidate(&self, candidate: &str) -> Result<(), Error> {
        if self.method.is_some() {
            self.replacement(candidate)?;
        }
        Ok(())
    }
    pub fn replacement(&self, candidate: &str) -> Result<String, Error> {
        if let Some(method) = &self.method {
            no_receiver(candidate)?;
            let code = if function_shape(candidate) {
                candidate.to_owned()
            } else {
                method_fn(candidate)?
            };
            let mask = mask_js(&code).ok_or_else(invalid)?;
            let mut head = mask.trim_start();
            let asynchronous = head.starts_with("async ");
            head = head.strip_prefix("async ").unwrap_or(head);
            let rest = head.strip_prefix("function ").ok_or_else(invalid)?;
            let paren = rest.find('(').ok_or_else(invalid)?;
            if rest[..paren].trim() != method.name || asynchronous != method.asynchronous {
                return Err(invalid());
            }
            let offset = mask.len() - rest.len() + paren;
            return Ok(format!(
                "{}{}{}",
                method.modifiers,
                method.name,
                &code[offset..]
            ));
        }
        if !function_shape(candidate) {
            return Err(invalid());
        }
        let mask = mask_js(candidate).ok_or_else(invalid)?;
        if self.default
            && !mask
                .trim_start()
                .strip_prefix("async ")
                .unwrap_or(mask.trim_start())
                .starts_with("function ")
        {
            return Err(invalid());
        }
        Ok(format!("{}{candidate}", self.export))
    }
}
fn method_fn(source: &str) -> Result<String, Error> {
    method(source).map(|(_, code)| code)
}
fn no_receiver(code: &str) -> Result<(), Error> {
    let mask = mask_js(code).ok_or_else(invalid)?;
    if mask
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
        .any(|token| matches!(token, "this" | "super"))
    {
        return Err(Error::invalid("method uses this/super: not supported yet"));
    }
    Ok(())
}
fn method(source: &str) -> Result<(Method, String), Error> {
    no_receiver(source)?;
    let mask = mask_js(source).ok_or_else(invalid)?;
    let paren = mask.find('(').ok_or_else(invalid)?;
    let tokens = mask[..paren].split_whitespace().collect::<Vec<_>>();
    let Some(name) = tokens
        .last()
        .copied()
        .filter(|s| is_identifier(s) && *s != "constructor")
    else {
        return Err(invalid());
    };
    let modifiers = &tokens[..tokens.len() - 1];
    let flags = if modifiers
        .first()
        .is_some_and(|m| matches!(*m, "public" | "private" | "protected"))
    {
        &modifiers[1..]
    } else {
        modifiers
    };
    let flags = flags.strip_prefix(&["static"]).unwrap_or(flags);
    let flags = flags.strip_prefix(&["override"]).unwrap_or(flags);
    if !matches!(flags, [] | ["async"] | ["get"] | ["set"]) {
        return Err(invalid());
    }
    let asynchronous = flags == ["async"];
    let code = format!(
        "{}function {name}{}",
        if asynchronous { "async " } else { "" },
        &source[paren..]
    );
    if !function_shape(&code) {
        return Err(invalid());
    }
    let modifiers = if modifiers.is_empty() {
        String::new()
    } else {
        format!("{} ", modifiers.join(" "))
    };
    Ok((
        Method {
            name: name.into(),
            modifiers,
            asynchronous,
        },
        code,
    ))
}

// Only a direct member of a simple top-level named class. Protected text is
// masked, so braces in comments/literals cannot manufacture a class context.
pub(super) fn class_member_prefix(prefix: &str) -> bool {
    let Some(mask) = mask_js(prefix) else {
        return false;
    };
    let mut stack = Vec::new();
    let mut boundary = 0;
    let mut member = 0;
    let mut class = false;
    for (i, b) in mask.bytes().enumerate() {
        match b {
            b'{' => {
                if stack.is_empty() {
                    let words = mask[boundary..i].split_whitespace().collect::<Vec<_>>();
                    let words = words
                        .iter()
                        .rposition(|w| *w == "class")
                        .map_or(&[][..], |i| &words[i..]);
                    class = matches!(words, ["class", name] if is_identifier(name))
                        || matches!(words, ["class", name, "extends", base] if is_identifier(name) && is_identifier(base));
                    member = i + 1;
                }
                stack.push(b);
            }
            b'(' | b'[' => stack.push(b),
            b'}' | b')' | b']' => {
                let expected = match b {
                    b'}' => b'{',
                    b')' => b'(',
                    _ => b'[',
                };
                if stack.pop() != Some(expected) {
                    return false;
                }
                if stack.is_empty() {
                    boundary = i + 1;
                }
                if stack == *b"{" && b == b'}' {
                    member = i + 1;
                }
            }
            b';' if stack.is_empty() => boundary = i + 1,
            b';' if stack == *b"{" => member = i + 1,
            _ => (),
        }
    }
    class && stack == *b"{" && mask[member..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacements_preserve_export_and_class_context() {
        for (original, replacement, expected) in [
            (
                "export function f(x) { return x; }",
                "function f(x) { return x + 1; }",
                "export function f(x) { return x + 1; }",
            ),
            (
                "export const f = x => x;",
                "const f = x => x + 1;",
                "export const f = x => x + 1;",
            ),
            (
                "export default function(x) { return x; }",
                "function f(x) { return x + 1; }",
                "export default function f(x) { return x + 1; }",
            ),
            (
                "export async function f(x) { return x; }",
                "async function f(x) { return x + 1; }",
                "export async function f(x) { return x + 1; }",
            ),
        ] {
            let fragment = Fragment::parse(original, "", Some("f")).unwrap();
            assert_eq!(fragment.replacement(replacement).unwrap(), expected);
        }
        for (method, candidate, expected) in [
            (
                "public static async f(x) { return x; }",
                "async function f(x) { return x+1; }",
                "public static async f(x) { return x+1; }",
            ),
            (
                "protected override f(x) { return x; }",
                "function f(x) { return x+1; }",
                "protected override f(x) { return x+1; }",
            ),
            (
                "private get f() { return 1; }",
                "function f() { return 2; }",
                "private get f() { return 2; }",
            ),
            (
                "f(x) { return x; }",
                "function f(x) { return x+1; }",
                "f(x) { return x+1; }",
            ),
            (
                "static f(x) { return x; }",
                "function f(x) { return x+1; }",
                "static f(x) { return x+1; }",
            ),
            (
                "async f(x) { return x; }",
                "async function f(x) { return x+1; }",
                "async f(x) { return x+1; }",
            ),
            (
                "static async f(x) { return x; }",
                "async function f(x) { return x+1; }",
                "static async f(x) { return x+1; }",
            ),
            (
                "get f() { return 1; }",
                "function f() { return 2; }",
                "get f() { return 2; }",
            ),
            (
                "set f(x) { void x; }",
                "function f(x) { void x; }",
                "set f(x) { void x; }",
            ),
        ] {
            let fragment = Fragment::parse(
                method,
                "import { x } from './util';\nclass C {\n",
                Some("f"),
            )
            .unwrap();
            assert_eq!(fragment.replacement(candidate).unwrap(), expected);
            assert!(
                fragment
                    .replacement("function other(x) { return x; }")
                    .is_err()
            );
            assert!(fragment.replacement("f() {} g() {}").is_err());
        }
        let fragment = Fragment::parse("f(x) { return x; }", "class C {\n", Some("f")).unwrap();
        assert_eq!(
            fragment.replacement("f(x) { return x+1; }").unwrap(),
            "f(x) { return x+1; }"
        );
        assert!(Fragment::parse("f() {}", "class C {\n @decorate\n", Some("f")).is_err());
    }
}
