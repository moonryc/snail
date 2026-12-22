//! Bounded, read-only source modules. Parsing never evaluates repository code.
use crate::{
    error::{Error, ExitCode},
    manifest::ParsedManifest,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

fn refused(reason: impl Into<String>) -> Error {
    Error::new(ExitCode::Unsupported, reason)
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Relative { id: String },
    Package { entry: String },
    Virtual { name: String },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceModule {
    pub source: String,
    pub source_hash: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageRequest {
    pub key: String,
    pub name: String,
    pub from: PathBuf,
}
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Context {
    pub root: String,
    pub module: bool,
    pub strict: bool,
    pub prelude: String,
    pub modules: BTreeMap<String, SourceModule>,
    pub imports: BTreeMap<String, BTreeMap<String, Target>>,
    pub package_requests: BTreeMap<String, PackageRequest>,
}
#[derive(Debug)]
struct Import {
    name: String,
}
struct Header {
    prelude: String,
    imports: Vec<Import>,
    module: bool,
    strict: bool,
}
fn parse_header(source: &str, typescript: bool) -> Result<Header, Error> {
    let allocator = Allocator::default();
    let source_type = SourceType::unambiguous().with_typescript(typescript);
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.errors.is_empty() {
        return Err(Error::invalid("cannot parse source module context"));
    }
    let mut prelude = String::new();
    let mut imports = Vec::new();
    let mut module = false;
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(d) => {
                if d.with_clause.is_some() || d.phase.is_some() {
                    return Err(refused("only ordinary static source imports are supported"));
                }
                module = true;
                prelude.push_str(&source[d.span.start as usize..d.span.end as usize]);
                prelude.push_str(";\n");
                if d.import_kind == ImportOrExportKind::Type {
                    continue;
                }
                imports.push(Import {
                    name: d.source.value.to_string(),
                });
            }
            Statement::ExportNamedDeclaration(d) => {
                if d.with_clause.is_some() {
                    return Err(refused("source import attributes are unsupported"));
                }
                module = true;
                if d.export_kind == ImportOrExportKind::Type {
                    continue;
                }
                if let Some(source) = &d.source {
                    imports.push(Import {
                        name: source.value.to_string(),
                    });
                }
            }
            Statement::ExportAllDeclaration(d) => {
                if d.with_clause.is_some() {
                    return Err(refused("source import attributes are unsupported"));
                }
                module = true;
                if d.export_kind == ImportOrExportKind::Type {
                    continue;
                }
                imports.push(Import {
                    name: d.source.value.to_string(),
                });
            }
            Statement::ExportDefaultDeclaration(_) => module = true,
            _ => (),
        }
    }
    let strict = parsed.program.directives.iter().any(|d| {
        matches!(
            &source[d.expression.span.start as usize..d.expression.span.end as usize],
            "\"use strict\"" | "'use strict'"
        )
    });
    if imports.len() > 128 || prelude.len() > 64 * 1024 {
        return Err(refused("module import limit exceeded"));
    }
    Ok(Header {
        prelude,
        imports,
        module,
        strict,
    })
}

pub fn imported_packages(file: &Path, typescript: bool) -> Result<(PathBuf, Vec<String>), Error> {
    let source =
        std::fs::read_to_string(file).map_err(|_| refused("cannot read module imports"))?;
    if source.len() > 8 * 1024 * 1024 {
        return Err(refused("module source exceeds 8 MiB"));
    }
    let header = parse_header(&source, typescript)?;
    let names: BTreeSet<_> = header
        .imports
        .into_iter()
        .map(|i| i.name)
        .filter(|s| !s.starts_with("./") && !s.starts_with("../"))
        .collect();
    Ok((repo_root(file, None)?, names.into_iter().collect()))
}

fn package_module_type(file: &Path) -> Result<bool, Error> {
    if file.extension().is_some_and(|e| e == "mjs" || e == "mts") {
        return Ok(true);
    }
    for dir in file.parent().unwrap().ancestors() {
        let path = dir.join("package.json");
        if path.is_file() {
            if std::fs::metadata(&path)
                .map_err(|_| refused("cannot read package module type"))?
                .len()
                > 1024 * 1024
            {
                return Err(refused("package.json exceeds 1 MiB"));
            }
            let value: serde_json::Value = serde_json::from_slice(
                &std::fs::read(path).map_err(|_| refused("cannot read package module type"))?,
            )
            .map_err(|_| refused("cannot parse package module type"))?;
            return Ok(value["type"] == "module");
        }
    }
    Ok(false)
}
fn repo_root(file: &Path, explicit: Option<&Path>) -> Result<PathBuf, Error> {
    if let Some(root) = explicit {
        return std::fs::canonicalize(root)
            .map_err(|_| refused("cannot resolve relative import repository"));
    }
    for dir in file.parent().unwrap().ancestors() {
        if dir.join(".git").exists() || dir.join("package.json").is_file() {
            return Ok(dir.to_owned());
        }
    }
    Ok(file.parent().unwrap().to_owned())
}
fn resolve(from: &Path, name: &str, root: &Path) -> Result<PathBuf, Error> {
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '%' | '?' | '#'))
    {
        return Err(refused(
            "relative imports require ordinary paths without URL suffixes or escapes",
        ));
    }
    let path = from.parent().unwrap().join(name);
    let candidates = match path.extension().and_then(|s| s.to_str()) {
        Some("ts" | "js") => vec![path],
        Some(_) => return Err(refused("relative imports support only .ts/.js files")),
        None => vec![
            path.with_extension("ts"),
            path.with_extension("js"),
            path.join("index.ts"),
            path.join("index.js"),
        ],
    };
    let file = candidates.iter().find(|p| p.is_file()).ok_or_else(|| {
        refused(format!(
            "relative module {name} not found (looked in: {})",
            from.parent().unwrap().display()
        ))
    })?;
    let file = std::fs::canonicalize(file)
        .map_err(|_| refused("cannot resolve relative source module"))?;
    if !file.starts_with(root) {
        return Err(refused(
            "relative source module must be inside the repository",
        ));
    }
    Ok(file)
}
impl Context {
    pub fn discover(parsed: &ParsedManifest) -> Result<Option<Self>, Error> {
        let Some(record) = parsed.code_files.iter().find(|r| r.variant == "original") else {
            return Ok(None);
        };
        if parsed.manifest.language == "sql" {
            return Ok(None);
        }
        let source = std::fs::read(&record.path)
            .map_err(|_| refused("cannot read code_file module context"))?;
        if source.len() > 8 * 1024 * 1024 || hash(&source) != record.file_hash {
            return Err(Error::invalid(
                "file changed since the run: cannot resolve module context",
            ));
        }
        let source =
            String::from_utf8(source).map_err(|_| refused("module source must be UTF-8"))?;
        let mut header = parse_header(&source, parsed.manifest.language == "ts")?;
        header.module |= package_module_type(&record.path)?;
        let strict = header.strict || record.fragment.as_ref().is_some_and(|f| f.is_method());
        if !header.module && !strict {
            return Ok(None);
        }
        let root = repo_root(&record.path, parsed.manifest.repo.as_deref())?;
        if !record.path.starts_with(&root)
            && header
                .imports
                .iter()
                .any(|i| i.name.starts_with("./") || i.name.starts_with("../"))
        {
            return Err(refused(
                "code_file must be inside its relative import repository",
            ));
        }

        let id = record
            .path
            .to_str()
            .ok_or_else(|| refused("relative imports require UTF-8 paths"))?
            .to_owned();
        let mut context = Self {
            root: id.clone(),
            module: header.module,
            strict,
            prelude: header.prelude,
            ..Self::default()
        };
        let mut active = BTreeSet::from([id.clone()]);
        let mut bytes = 0;
        context.visit_imports(&id, header.imports, &root, parsed, &mut active, &mut bytes)?;
        Ok(Some(context))
    }
    fn visit_imports(
        &mut self,
        from: &str,
        imports: Vec<Import>,
        root: &Path,
        parsed: &ParsedManifest,
        active: &mut BTreeSet<String>,
        bytes: &mut usize,
    ) -> Result<(), Error> {
        let mut targets = BTreeMap::new();
        for import in imports {
            let name = &import.name;
            let target = if parsed.manifest.imports.contains_key(name) {
                Target::Virtual { name: name.clone() }
            } else if name.starts_with("./") || name.starts_with("../") {
                let path = resolve(Path::new(from), name, root)?;
                let id = path
                    .to_str()
                    .ok_or_else(|| refused("relative imports require UTF-8 paths"))?
                    .to_owned();
                if active.contains(&id) {
                    return Err(refused("relative import cycle is unsupported"));
                }
                if !self.modules.contains_key(&id) {
                    if self.modules.len() >= 64 {
                        return Err(refused("relative module limit exceeded (64 files)"));
                    }
                    let source =
                        std::fs::read(&path).map_err(|_| refused("cannot read relative module"))?;
                    *bytes += source.len();
                    if source.len() > 256 * 1024 || *bytes > 8 * 1024 * 1024 {
                        return Err(refused("relative module source limit exceeded"));
                    }
                    let source_hash = hash(&source);
                    let source = String::from_utf8(source)
                        .map_err(|_| refused("relative modules must be UTF-8"))?;
                    let header =
                        parse_header(&source, path.extension().is_some_and(|s| s == "ts"))?;
                    if !header.module {
                        return Err(refused(
                            "relative source files require ESM import/export syntax",
                        ));
                    }
                    active.insert(id.clone());
                    self.modules.insert(
                        id.clone(),
                        SourceModule {
                            source,
                            source_hash,
                        },
                    );
                    self.visit_imports(&id, header.imports, root, parsed, active, bytes)?;
                    active.remove(&id);
                }
                Target::Relative { id }
            } else {
                if !parsed.manifest.packages.iter().any(|p| p == name) {
                    return Err(refused(format!("package not allowlisted: {name}")));
                }
                let entry = if from == self.root {
                    name.clone()
                } else {
                    let dir = Path::new(from).parent().unwrap().to_owned();
                    let mut key = format!(
                        "relative-package:{}",
                        hash(format!("{}\0{name}", dir.display()).as_bytes())
                    );
                    while parsed.manifest.imports.contains_key(&key) {
                        key.push('_');
                    }
                    self.package_requests
                        .entry(key.clone())
                        .or_insert(PackageRequest {
                            key: key.clone(),
                            name: name.clone(),
                            from: dir,
                        });
                    if self.package_requests.len() > 128 {
                        return Err(refused("relative package resolution limit exceeded"));
                    }
                    key
                };
                Target::Package { entry }
            };
            targets.insert(import.name, target);
        }
        self.imports.insert(from.to_owned(), targets);
        Ok(())
    }
    pub fn validate(&self) -> Result<(), Error> {
        for (id, module) in &self.modules {
            validate_module(&module.source, Some(&self.imports[id]))?;
        }
        Ok(())
    }
}

fn literal(e: &Expression<'_>) -> bool {
    matches!(
        e,
        Expression::BooleanLiteral(_)
            | Expression::NullLiteral(_)
            | Expression::NumericLiteral(_)
            | Expression::BigIntLiteral(_)
            | Expression::StringLiteral(_)
    )
}
fn pure(e: &Expression<'_>, bound: &BTreeSet<String>) -> bool {
    match e.get_inner_expression() {
        e if literal(e) => true,
        Expression::Identifier(i) => {
            bound.contains(i.name.as_str())
                || matches!(i.name.as_str(), "undefined" | "NaN" | "Infinity")
        }
        Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::RegExpLiteral(_) => true,
        Expression::TemplateLiteral(t) => t.expressions.iter().all(literal),
        Expression::UnaryExpression(u) => literal(&u.argument),
        Expression::BinaryExpression(b) => literal(&b.left) && literal(&b.right),
        Expression::ArrayExpression(a) => a.elements.iter().all(|e| {
            matches!(e, ArrayExpressionElement::Elision(_))
                || e.as_expression().is_some_and(|e| pure(e, bound))
        }),
        Expression::ObjectExpression(o) => o.properties.iter().all(|p| match p {
            ObjectPropertyKind::ObjectProperty(p) => !p.computed && pure(&p.value, bound),
            _ => false,
        }),
        Expression::ClassExpression(c) => pure_class(c, bound),
        _ => false,
    }
}
fn pure_class(c: &Class<'_>, bound: &BTreeSet<String>) -> bool {
    c.decorators.is_empty()
        && c.super_class
            .as_ref()
            .is_none_or(|e| matches!(e, Expression::NullLiteral(_)))
        && c.body.body.iter().all(|e| match e {
            ClassElement::MethodDefinition(m) => m.decorators.is_empty() && !m.computed,
            ClassElement::PropertyDefinition(p) => {
                p.decorators.is_empty()
                    && !p.computed
                    && (!p.r#static || p.value.as_ref().is_none_or(|e| pure(e, bound)))
            }
            ClassElement::StaticBlock(b) => pure_statements(&b.body, bound),
            _ => false,
        })
}
fn binding(d: &Declaration<'_>, names: &mut BTreeSet<String>) {
    match d {
        Declaration::VariableDeclaration(d) => {
            for v in &d.declarations {
                if let BindingPatternKind::BindingIdentifier(i) = &v.id.kind {
                    names.insert(i.name.to_string());
                }
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                names.insert(id.name.to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                names.insert(id.name.to_string());
            }
        }
        _ => (),
    }
}
fn pure_declaration(d: &Declaration<'_>, bound: &BTreeSet<String>) -> bool {
    match d {
        Declaration::VariableDeclaration(d) => {
            matches!(
                d.kind,
                VariableDeclarationKind::Var
                    | VariableDeclarationKind::Let
                    | VariableDeclarationKind::Const
            ) && d.declarations.iter().all(|d| {
                matches!(d.id.kind, BindingPatternKind::BindingIdentifier(_))
                    && d.init.as_ref().is_none_or(|e| pure(e, bound))
            })
        }
        Declaration::FunctionDeclaration(_) => true,
        Declaration::ClassDeclaration(c) => pure_class(c, bound),
        _ => false,
    }
}
fn pure_statements(statements: &[Statement<'_>], parent: &BTreeSet<String>) -> bool {
    let mut bound = parent.clone();
    for s in statements {
        if let Some(d) = s.as_declaration() {
            binding(d, &mut bound);
        }
        if let Statement::ExportNamedDeclaration(e) = s
            && let Some(d) = &e.declaration
        {
            binding(d, &mut bound);
        }
        if let Statement::ImportDeclaration(i) = s
            && let Some(specifiers) = &i.specifiers
        {
            for s in specifiers {
                bound.insert(s.local().name.to_string());
            }
        }
    }
    statements.iter().all(|s| match s {
        Statement::EmptyStatement(_)
        | Statement::ImportDeclaration(_)
        | Statement::ExportAllDeclaration(_) => true,
        Statement::ExportNamedDeclaration(e) => e
            .declaration
            .as_ref()
            .is_none_or(|d| pure_declaration(d, &bound)),
        Statement::ExportDefaultDeclaration(e) => match &e.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(_) => true,
            ExportDefaultDeclarationKind::ClassDeclaration(c) => pure_class(c, &bound),
            d => d.as_expression().is_some_and(|e| pure(e, &bound)),
        },
        Statement::ExpressionStatement(e) => pure(&e.expression, &bound),
        s => s
            .as_declaration()
            .is_some_and(|d| pure_declaration(d, &bound)),
    })
}
pub fn validate_pure(source: &str) -> Result<(), Error> {
    validate_module(source, None)
}
fn validate_module(source: &str, targets: Option<&BTreeMap<String, Target>>) -> Result<(), Error> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    if !parsed.errors.is_empty() {
        return Err(refused("cannot parse relative module"));
    }
    if let Some(targets) = targets {
        for statement in &parsed.program.body {
            let source = match statement {
                Statement::ExportNamedDeclaration(e) => e.source.as_ref(),
                Statement::ExportAllDeclaration(e) => Some(&e.source),
                _ => None,
            };
            if let Some(source) = source
                && !matches!(
                    targets.get(source.value.as_str()),
                    Some(Target::Relative { .. })
                )
            {
                return Err(refused(
                    "package and virtual re-exports are unsupported; use an import and a local export",
                ));
            }
        }
    }
    if !pure_statements(&parsed.program.body, &BTreeSet::new()) {
        return Err(refused(
            "relative module has a side-effecting or unsupported top-level declaration",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn module_initialization_allows_definitions_not_hidden_effects() {
        for source in [
            "export const n=2; export function f(x){return x*n;}",
            "export class Box { field=helper(); static label='box'; method(){return this.field;} } function helper(){return 1;}",
            "const options={enabled:true,callback:()=>compute()}; export {options};",
        ] {
            assert!(validate_pure(source).is_ok(), "{source}");
        }
        for source in [
            "const n=Math.max(1,2); export{n};",
            "const o={ get n(){return 2;} }; export const n=o.n;",
            "export class C { static value=compute(); }",
            "export class C { static { globalThis.flag=1; } }",
            "using resource=undefined; export{};",
        ] {
            assert!(validate_pure(source).is_err(), "{source}");
        }
    }
    #[test]
    fn header_distinguishes_script_strictness_from_module_syntax() {
        let script = parse_header("'use strict'; const f=()=>this;", false).unwrap();
        assert!(script.strict);
        assert!(!script.module);
        assert!(
            !parse_header("function f(){with({x:1}){return x;}}", false)
                .unwrap()
                .module
        );
        assert!(
            parse_header(
                "import {x} from './util'; export function f(){return x;}",
                false
            )
            .unwrap()
            .module
        );
        assert!(parse_header("import {x} from './util' with {type:'json'};", false).is_err());
    }
}
