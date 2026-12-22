//! The existing deterministic case/scaling policy, expressed without a JS runtime.
use super::inputs::{Budget, Literal};
use crate::error::{Error, ExitCode};
use crate::manifest::{NumberDomain, TypeDescription as Type};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
fn refused(message: &str) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
fn id(t: &Type) -> usize {
    std::ptr::from_ref(t) as usize
}
fn position(index: u32, part: u32) -> u32 {
    index
        .wrapping_add(1)
        .wrapping_mul(31)
        .wrapping_add(part)
        .wrapping_add(17)
}
fn field_index(mut index: u32, key: &str) -> u32 {
    for unit in key.encode_utf16() {
        index = position(index, u32::from(unit));
    }
    index
}
fn fields(fields: &std::collections::BTreeMap<String, Type>) -> Vec<(&String, &Type)> {
    let mut out = fields.iter().collect::<Vec<_>>();
    out.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    out
}
#[derive(Clone)]
pub(crate) enum Coverage {
    Array { node: usize, length: usize },
    Sample { node: usize, value: String },
    Pattern { node: usize, branch: usize },
    Enum { node: usize, value: Value },
    Wrapper { node: usize, branch: &'static str },
}
pub(crate) struct Policy {
    // Node keys are opaque identity keys, never dereferenced or serialized.
    // The owned schema's heap storage stays fixed after construction.
    types: Vec<Type>,
    seed: u32,
    scale: Option<(usize, Vec<Value>, &'static str)>,
    scale_ancestors: HashSet<usize>,
    fresh_ancestors: HashSet<usize>,
    pub(crate) coverage: Vec<Coverage>,
    patterns: HashMap<usize, crate::string_pattern::Pattern>,
    unique: Vec<(usize, Vec<Value>)>,
    observations: RefCell<HashMap<usize, Vec<(usize, usize)>>>,
    // Empty for the existing Python policy; SQLite chooses legal domains before generation.
    byte_nodes: HashSet<usize>,
    unicode_scalar_nodes: HashSet<usize>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SqliteDomain {
    Standard,
    UnicodeScalar,
    ByteArray,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Generation {
    pub index: u32,
    pub size: u32,
    pub edge: bool,
    pub benchmark: bool,
    pub coverage: Option<usize>,
    pub ordinal: u32,
    pub record: bool,
}
struct State<'a> {
    size: u32,
    edge: bool,
    benchmark: bool,
    coverage: Option<&'a Coverage>,
    ordinals: HashMap<usize, u32>,
    base: u32,
    record: bool,
}
impl State<'_> {
    fn next(&mut self, node: usize) -> u32 {
        let ordinal = self.ordinals.entry(node).or_insert(self.base);
        let result = *ordinal;
        *ordinal = ordinal.wrapping_add(1);
        result
    }
}
#[derive(Default)]
struct Builder {
    collections: Vec<(usize, Vec<Value>, &'static str, bool)>,
    coverage: Vec<Coverage>,
    patterns: HashMap<usize, crate::string_pattern::Pattern>,
    unique: Vec<(usize, Vec<Value>)>,
}
impl Policy {
    pub(crate) fn new(types: Vec<Type>, seed: u32) -> Result<Self, Error> {
        let mut builder = Builder::default();
        fn visit(
            t: &Type,
            path: Vec<Value>,
            inside: bool,
            field: bool,
            builder: &mut Builder,
        ) -> Result<(), Error> {
            let node = id(t);
            match t {
                Type::Undefined {} | Type::Date {} => {
                    return Err(refused(
                        "Python undefined and Date descriptions have no faithful mapping",
                    ));
                }
                Type::Optional { of } => {
                    if !field {
                        return Err(refused("Python optional arguments require an object field"));
                    }
                    for branch in ["missing", "undefined"] {
                        builder.coverage.push(Coverage::Wrapper { node, branch });
                    }
                    visit(of, path, inside, field, builder)?;
                }
                Type::Nullable { of } => {
                    builder.coverage.push(Coverage::Wrapper {
                        node,
                        branch: "null",
                    });
                    visit(of, path, inside, field, builder)?;
                }
                Type::Array {
                    items,
                    scale,
                    unique_by,
                } => {
                    if !inside && *scale != Some(false) {
                        builder.collections.push((
                            node,
                            path.clone(),
                            "array",
                            *scale == Some(true),
                        ));
                    }
                    if !unique_by.is_empty() {
                        builder
                            .coverage
                            .push(Coverage::Array { node, length: 4093 });
                        builder.unique.push((node, path.clone()));
                    }
                    let mut next = path;
                    next.push(json!("*"));
                    visit(items, next, true, false, builder)?;
                }
                Type::String {
                    samples,
                    pattern,
                    scale,
                } => {
                    if !inside && *scale != Some(false) {
                        builder
                            .collections
                            .push((node, path, "string", *scale == Some(true)));
                    }
                    for value in samples {
                        builder.coverage.push(Coverage::Sample {
                            node,
                            value: value.clone(),
                        });
                    }
                    if let Some(pattern) = pattern {
                        let compiled = crate::string_pattern::compile(pattern)?;
                        for branch in 0..compiled.len() {
                            builder.coverage.push(Coverage::Pattern { node, branch });
                        }
                        builder.patterns.insert(node, compiled);
                    }
                }
                Type::Enum { values } => {
                    for value in values {
                        builder.coverage.push(Coverage::Enum {
                            node,
                            value: value.clone(),
                        });
                    }
                }
                Type::Object { fields: object } => {
                    for (key, child) in fields(object) {
                        let mut next = path.clone();
                        next.push(json!(key));
                        visit(child, next, inside, true, builder)?;
                    }
                }
                _ => (),
            }
            Ok(())
        }
        for (index, t) in types.iter().enumerate() {
            visit(t, vec![json!(index)], false, false, &mut builder)?;
        }
        let Builder {
            collections,
            coverage,
            patterns,
            unique,
        } = builder;
        let scale = collections
            .iter()
            .find(|c| c.3)
            .or_else(|| collections.iter().find(|c| c.2 == "array"))
            .or(collections.first())
            .map(|c| (c.0, c.1.clone(), c.2));
        fn ancestors(t: &Type, target: Option<usize>, out: &mut HashSet<usize>) -> bool {
            let mut found = Some(id(t)) == target;
            match t {
                Type::Nullable { of } | Type::Optional { of } => {
                    found = ancestors(of, target, out) || found
                }
                Type::Array { items, .. } => found = ancestors(items, target, out) || found,
                Type::Object { fields } => {
                    for child in fields.values() {
                        found = ancestors(child, target, out) || found;
                    }
                }
                _ => (),
            }
            if found {
                out.insert(id(t));
            }
            found
        }
        fn fresh(t: &Type, out: &mut HashSet<usize>) -> bool {
            let found = match t {
                Type::Number { .. } => true,
                Type::String { pattern, .. } => pattern.as_ref().is_none_or(String::is_empty),
                Type::Nullable { of } | Type::Optional { of } => fresh(of, out),
                Type::Array { items, .. } => fresh(items, out),
                Type::Object { fields: object } => fields(object)
                    .into_iter()
                    .any(|(_, child)| fresh(child, out)),
                _ => false,
            };
            if found {
                out.insert(id(t));
            }
            found
        }
        // Extra collection probes follow the selected path decision, as in the
        // common policy; arrays under a scaled collection remain independently covered.
        let mut scale_ancestors = HashSet::new();
        let mut fresh_ancestors = HashSet::new();
        for t in &types {
            ancestors(t, scale.as_ref().map(|c| c.0), &mut scale_ancestors);
        }
        if scale.is_none() {
            types.iter().any(|t| fresh(t, &mut fresh_ancestors));
        }
        let mut by_node: HashMap<usize, Vec<Coverage>> = HashMap::new();
        for c in coverage {
            let node = match &c {
                Coverage::Array { node, .. }
                | Coverage::Sample { node, .. }
                | Coverage::Pattern { node, .. }
                | Coverage::Enum { node, .. }
                | Coverage::Wrapper { node, .. } => *node,
            };
            by_node.entry(node).or_default().push(c);
        }
        // Stable DFS order without repeatedly scanning unrelated coverage nodes.
        fn order(
            t: &Type,
            base: &HashMap<usize, Vec<Coverage>>,
            scaled: Option<usize>,
            out: &mut Vec<Coverage>,
        ) {
            let node = id(t);
            out.extend(base.get(&node).into_iter().flatten().cloned());
            match t {
                Type::Array { items, .. } => {
                    if Some(node) != scaled {
                        for length in [9, 17, 64] {
                            out.push(Coverage::Array { node, length });
                        }
                    }
                    order(items, base, scaled, out);
                }
                Type::Nullable { of } | Type::Optional { of } => order(of, base, scaled, out),
                Type::Object { fields: object } => {
                    for (_, child) in fields(object) {
                        order(child, base, scaled, out);
                    }
                }
                _ => (),
            }
        }
        let mut ordered = vec![];
        for t in &types {
            order(t, &by_node, scale.as_ref().map(|c| c.0), &mut ordered);
        }
        Ok(Self {
            types,
            seed,
            scale,
            scale_ancestors,
            fresh_ancestors,
            coverage: ordered,
            patterns,
            unique,
            observations: RefCell::new(HashMap::new()),
            byte_nodes: HashSet::new(),
            unicode_scalar_nodes: HashSet::new(),
        })
    }

    /// Domain-constrained generation for SQLite, using the same seed, phases,
    /// coverage and array-shape scheduler. Existing Python defaults are unchanged.
    pub(crate) fn new_sqlite(
        types: Vec<Type>,
        seed: u32,
        domains: &[SqliteDomain],
    ) -> Result<Self, Error> {
        if types.len() != domains.len() {
            return Err(refused("SQLite generator domain count mismatch"));
        }
        let mut policy = Self::new(types, seed)?;
        for (kind, domain) in policy.types.iter().zip(domains) {
            let inner = match kind {
                Type::Nullable { of } => of.as_ref(),
                _ => kind,
            };
            match (domain, inner) {
                (SqliteDomain::Standard, _) => (),
                (
                    SqliteDomain::UnicodeScalar,
                    Type::String {
                        pattern: None,
                        samples,
                        ..
                    },
                ) if samples.is_empty() => {
                    policy.unicode_scalar_nodes.insert(id(inner));
                }
                (
                    SqliteDomain::ByteArray,
                    Type::Array {
                        items,
                        scale: Some(false),
                        unique_by,
                    },
                ) if unique_by.is_empty()
                    && matches!(
                        items.as_ref(),
                        Type::Number {
                            domain: NumberDomain::Integer
                        }
                    ) =>
                {
                    policy.byte_nodes.insert(id(items));
                }
                _ => {
                    return Err(refused(
                        "SQLite generator domain does not match parameter type",
                    ));
                }
            }
        }
        Ok(policy)
    }
    fn random(&self, index: u32) -> u32 {
        let mut x = self.seed ^ (index.wrapping_add(1).wrapping_mul(2654435761));
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    }
    pub(crate) fn types(&self) -> &[Type] {
        &self.types
    }
    pub(crate) fn memo_sensitive(&self) -> bool {
        self.scale.is_none() && self.fresh_ancestors.is_empty()
    }
    pub(crate) fn generated(
        &self,
        request: Generation,
        budget: &mut Budget,
    ) -> Result<Vec<Literal>, Error> {
        let Generation {
            index,
            size,
            edge,
            benchmark,
            coverage,
            ordinal,
            record,
        } = request;
        let coverage = coverage.map(|index| &self.coverage[index]);
        let mut state = State {
            size,
            edge,
            benchmark,
            coverage,
            ordinals: HashMap::new(),
            base: ordinal,
            record,
        };
        budget.charge(32)?;
        self.types
            .iter()
            .enumerate()
            .map(|(part, t)| self.generate(t, position(index, part as u32), &mut state, budget))
            .collect()
    }
    pub(crate) fn seeded(&self, index: u32, budget: &mut Budget) -> Result<Vec<Literal>, Error> {
        self.generated(
            Generation {
                index: self.random(index) % 10000,
                size: 1 + self.random(index + 16) % 16,
                ordinal: index,
                record: true,
                ..Generation::default()
            },
            budget,
        )
    }
    pub(crate) fn batch(
        &self,
        _size_index: usize,
        size: u32,
        batch: u32,
        call: u32,
        budget: &mut Budget,
    ) -> Result<Vec<Literal>, Error> {
        let token = batch
            .wrapping_add(1)
            .wrapping_mul(104729)
            .wrapping_add(call.wrapping_add(1).wrapping_mul(7919))
            .wrapping_add(19);
        let ordinal = batch.wrapping_add(call);
        self.generated(
            Generation {
                index: token,
                size,
                benchmark: true,
                ordinal,
                ..Generation::default()
            },
            budget,
        )
    }
    fn generate(
        &self,
        t: &Type,
        index: u32,
        state: &mut State<'_>,
        budget: &mut Budget,
    ) -> Result<Literal, Error> {
        let (size, edge, benchmark, coverage) =
            (state.size, state.edge, state.benchmark, state.coverage);
        let node = id(t);
        let target = self.scale.as_ref().is_some_and(|c| c.0 == node);
        let present = coverage.is_some()
            || (benchmark
                && (self.scale_ancestors.contains(&node) || self.fresh_ancestors.contains(&node)));
        match t {
            Type::Nullable { of } => {
                if matches!(coverage,Some(Coverage::Wrapper{node:n,branch:"null"})if *n==node)
                    || (!present && index.is_multiple_of(4))
                {
                    budget.charge(32)?;
                    return Ok(Literal::Null);
                }
                return self.generate(of, self.random(position(index, 0x4f1bbc)), state, budget);
            }
            Type::Optional { of } => {
                if let Some(Coverage::Wrapper { node: n, branch }) = coverage
                    && *n == node
                {
                    return Ok(if *branch == "missing" {
                        Literal::Omitted
                    } else {
                        Literal::Undefined
                    });
                }
                if !present && index % 4 < 2 {
                    return Ok(if index.is_multiple_of(4) {
                        Literal::Omitted
                    } else {
                        Literal::Undefined
                    });
                }
                return self.generate(of, self.random(position(index, 0x4f1bbc)), state, budget);
            }
            Type::Enum { values } => {
                let value = if let Some(Coverage::Enum { node: n, value }) = coverage
                    && *n == node
                {
                    value
                } else {
                    &values[state.next(node) as usize % values.len()]
                };
                return Literal::from_json(value, budget);
            }
            _ => (),
        }
        budget.charge(32)?;
        Ok(match t {
            Type::Number { domain } => {
                if self.byte_nodes.contains(&node) {
                    let value = if edge {
                        [0u8, 1, 127, 128, 254, 255][index as usize % 6]
                    } else {
                        (self.random(index) >> 24) as u8
                    };
                    return Ok(Literal::Integer(value.to_string()));
                }
                let value = if edge {
                    let edges = number_edges(domain);
                    edges[index as usize % edges.len()]
                } else if coverage.is_some() {
                    f64::from(1 + self.random(index) % 17)
                } else if benchmark && self.scale.is_none() {
                    let value = f64::from(self.random(index)) - 2147483648.0;
                    if matches!(domain, NumberDomain::Integer) {
                        value
                    } else {
                        value / 8.0
                    }
                } else {
                    let value = f64::from(self.random(index) % (size.saturating_mul(2).max(3)))
                        - f64::from(size);
                    if matches!(domain, NumberDomain::Integer) {
                        value
                    } else {
                        match index % 4 {
                            0 => value / 8.0,
                            1 => value + 0.5,
                            _ => value,
                        }
                    }
                };
                if matches!(domain, NumberDomain::Integer) {
                    Literal::Integer(format!("{value:.0}"))
                } else {
                    Literal::Float(value.to_bits())
                }
            }
            Type::String {
                samples, pattern, ..
            } => {
                let units = if let Some(Coverage::Sample { node: n, value }) = coverage
                    && *n == node
                {
                    value.encode_utf16().collect()
                } else if edge && pattern.is_none() {
                    if self.unicode_scalar_nodes.contains(&node) {
                        scalar_string_edge(index)
                    } else {
                        string_edge(index)
                    }
                } else {
                    let ordinal = state.next(node);
                    if let Some(Coverage::Pattern { node: n, branch }) = coverage
                        && *n == node
                    {
                        self.pattern(
                            node,
                            ordinal,
                            if target { size } else { 4 },
                            edge,
                            Some(*branch),
                        )
                    } else if !edge
                        && !samples.is_empty()
                        && (ordinal as usize % (samples.len() + 1)) < samples.len()
                    {
                        samples[ordinal as usize % (samples.len() + 1)]
                            .encode_utf16()
                            .collect()
                    } else if pattern.is_some() {
                        self.pattern(node, ordinal, if target { size } else { 4 }, edge, None)
                    } else if edge {
                        if self.unicode_scalar_nodes.contains(&node) {
                            scalar_string_edge(index)
                        } else {
                            string_edge(index)
                        }
                    } else {
                        let text = match index % 3 {
                            0 => "e\u{301}",
                            1 => "😀",
                            _ => "שלום",
                        };
                        let length = if target { size } else { 4 };
                        let mut value = text.repeat(length as usize);
                        value.push_str(&self.random(index).to_string());
                        value.encode_utf16().collect()
                    }
                };
                budget.add_bytes(units.len() * 2)?;
                Literal::Text(units)
            }
            Type::Boolean {} => Literal::Boolean(!index.is_multiple_of(2)),
            Type::Null {} => Literal::Null,
            Type::Array {
                items, unique_by, ..
            } => {
                let length = if let Some(coverage) = coverage {
                    if let Coverage::Array { node: n, length } = coverage
                        && *n == node
                    {
                        *length
                    } else {
                        2
                    }
                } else if edge {
                    [0, 1, 2, 5, 11, 3, 8, 4, 6, 7, 12][index as usize % 11].min(if target {
                        12
                    } else {
                        8
                    })
                } else if target {
                    size as usize
                } else {
                    4
                };
                let mut values = Vec::new();
                let mut seen = HashSet::new();
                let mut attempt = 0u32;
                for part in 0..length {
                    if unique_by.is_empty() {
                        values.push(self.generate(
                            items,
                            if edge && index.is_multiple_of(3) {
                                index
                            } else {
                                position(index, part as u32)
                            },
                            state,
                            budget,
                        )?);
                        continue;
                    }
                    let mut added = false;
                    for _ in 0..64 {
                        let mut trial = Budget::default();
                        let value =
                            self.generate(items, position(index, attempt), state, &mut trial)?;
                        attempt = attempt.wrapping_add(1);
                        let Literal::Object(fields) = &value else {
                            return Err(refused("Python unique_by requires object items"));
                        };
                        let keys = unique_by
                            .iter()
                            .map(|key| {
                                fields
                                    .iter()
                                    .find(|field| &field.0 == key)
                                    .map(|field| &field.1)
                                    .unwrap_or(&Literal::Undefined)
                            })
                            .collect::<Vec<_>>();
                        let key = serde_json::to_vec(&keys)
                            .map_err(|e| Error::internal("encode unique input fields", e))?;
                        if seen.insert(key) {
                            budget.absorb(trial)?;
                            values.push(value);
                            added = true;
                            break;
                        }
                    }
                    if !added {
                        break;
                    }
                }
                if state.record && !unique_by.is_empty() {
                    let mut observations = self.observations.borrow_mut();
                    let rows = observations.entry(node).or_default();
                    let row = (length, values.len());
                    if rows.len() < 64 && !rows.contains(&row) {
                        rows.push(row);
                    }
                }
                Literal::Array(values)
            }
            Type::Object { fields: object } => {
                let mut out = vec![];
                for (key, t) in fields(object) {
                    let value = self.generate(t, field_index(index, key), state, budget)?;
                    if value != Literal::Omitted {
                        budget.charge(32 + key.len() * 2)?;
                        out.push((key.clone(), value));
                    }
                }
                Literal::Object(out)
            }
            _ => return Err(refused("Python input description has no supported mapping")),
        })
    }
    fn pattern(
        &self,
        node: usize,
        index: u32,
        size: u32,
        edge: bool,
        forced: Option<usize>,
    ) -> Vec<u16> {
        let branches = &self.patterns[&node];
        let branch = &branches[forced.unwrap_or(index as usize) % branches.len()];
        let mut out = vec![];
        for (part, atom) in branch.iter().enumerate() {
            let r = self.random(position(index, part as u32));
            let cap = atom.max.min(atom.min.max(size as usize));
            let n = if edge {
                if !index.is_multiple_of(2) {
                    atom.max
                } else {
                    atom.min
                }
            } else {
                atom.min + r as usize % (cap - atom.min + 1)
            };
            for j in 0..n {
                let c = atom.chars[self.random(position(r, j as u32)) as usize % atom.chars.len()];
                out.extend(c.encode_utf16(&mut [0; 2]).iter().copied());
            }
        }
        out
    }
    pub(crate) fn scaling(&self) -> Value {
        let observations = self.observations.borrow();
        let unique=self.unique.iter().map(|(node,path)|json!({"path":path,"requested_actual":observations.get(node).into_iter().flatten().map(|(requested,actual)|json!({"requested":requested,"actual":actual})).collect::<Vec<_>>(),"observations":"initial correctness and size probes","note":"requested sizes are upper bounds; finite key domains may shorten arrays"})).collect::<Vec<_>>();
        json!({"status":if self.scale.is_some(){"scaled"}else{"unscaled"},"path":self.scale.as_ref().map(|c|&c.1),"collection":self.scale.as_ref().map(|c|c.2),"rule":"one collection; explicit scale:true or first array DFS, then first string; nested collections bounded","memo_sensitive":self.memo_sensitive(),"correctness_nested_array_lengths":[9,17,64],"unique_arrays":unique})
    }
}
fn number_edges(domain: &NumberDomain) -> Vec<f64> {
    let values = vec![
        0.0,
        -0.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1.0,
        -1.0,
        9007199254740991.0,
        -9007199254740991.0,
        9007199254740992.0,
        0.1,
        -0.1,
        0.5,
        -0.5,
        2147483648.0,
        -2147483648.0,
        2147483647.0,
        -2147483649.0,
    ];
    values
        .into_iter()
        .filter(|value| match domain {
            NumberDomain::Any => true,
            NumberDomain::Finite => value.is_finite(),
            NumberDomain::Integer => {
                value.is_finite()
                    && value.fract() == 0.0
                    && value.abs() <= 9007199254740991.0
                    && value.to_bits() != (-0.0_f64).to_bits()
            }
        })
        .collect()
}
fn string_edge(index: u32) -> Vec<u16> {
    let values = [
        "",
        "a",
        "e\u{301}",
        "é",
        "😀",
        "👩‍👩‍👧‍👦",
        "שלום",
        "مرحبا",
        "\0",
        "𝒜",
    ];
    if index % 11 == 10 {
        vec![0xd800]
    } else {
        values[index as usize % 11].encode_utf16().collect()
    }
}

// SQLite TEXT accepts Unicode scalar UTF-8, so choose this domain before
// generation. The shared lone-surrogate edge lies outside that domain.
fn scalar_string_edge(index: u32) -> Vec<u16> {
    let values = [
        "",
        "a",
        "e\u{301}",
        "é",
        "😀",
        "👩‍👩‍👧‍👦",
        "שלום",
        "مرحبا",
        "\0",
        "𝒜",
        "\u{7f}",
        "\u{80}",
        "\u{d7ff}",
        "\u{e000}",
        "\u{ffff}",
        "\u{10000}",
        "\u{10ffff}",
    ];
    values[index as usize % values.len()]
        .encode_utf16()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn neutral(value: &Literal) -> Value {
        match value {
            Literal::Float(bits) => json!({"kind":"number","value":bits.to_string()}),
            Literal::Integer(value) => {
                json!({"kind":"number","value":value.parse::<f64>().unwrap().to_bits().to_string()})
            }
            Literal::Array(values) => {
                json!({"kind":"array","value":values.iter().map(neutral).collect::<Vec<_>>()})
            }
            Literal::Object(values) => {
                json!({"kind":"object","value":values.iter().map(|(key,value)|json!([key,neutral(value)])).collect::<Vec<_>>()})
            }
            _ => serde_json::to_value(value).unwrap(),
        }
    }
    fn difference(a: &Value, b: &Value, path: &str) -> Option<String> {
        match (a, b) {
            (Value::Array(a), Value::Array(b)) => {
                if a.len() != b.len() {
                    return Some(format!(
                        "{path}.length: reference {}, native {}",
                        a.len(),
                        b.len()
                    ));
                }
                for (index, (a, b)) in a.iter().zip(b).enumerate() {
                    if let Some(diff) = difference(a, b, &format!("{path}[{index}]")) {
                        return Some(diff);
                    }
                }
                None
            }
            (Value::Object(a), Value::Object(b)) => {
                if a.len() != b.len() {
                    return Some(format!(
                        "{path}.fields: reference {}, native {}",
                        a.len(),
                        b.len()
                    ));
                }
                for (key, a) in a {
                    let Some(b) = b.get(key) else {
                        return Some(format!("{path}.{key}: missing native field"));
                    };
                    if let Some(diff) = difference(a, b, &format!("{path}.{key}")) {
                        return Some(diff);
                    }
                }
                None
            }
            _ if a == b => None,
            _ => Some(format!("{path}: reference {a}, native {b}")),
        }
    }
    #[test]
    fn python_default_retains_its_lone_surrogate_edge() {
        let policy = Policy::new(
            vec![Type::String {
                samples: vec![],
                pattern: None,
                scale: Some(false),
            }],
            7,
        )
        .unwrap();
        let mut budget = Budget::default();
        let mut found = false;
        for index in 0..11 {
            let values = policy
                .generated(
                    Generation {
                        index,
                        edge: true,
                        ..Generation::default()
                    },
                    &mut budget,
                )
                .unwrap();
            found |= matches!(&values[0], Literal::Text(units) if units.as_slice() == [0xd800]);
        }
        assert!(found);
    }

    #[test]
    fn shared_case_descriptions_match_the_existing_policy() {
        let schemas = [
            json!([{"type":"number"},{"type":"number","domain":"integer"},{"type":"nullable","of":{"type":"number","domain":"finite"}},{"type":"string","scale":false,"samples":["neutral"]},{"type":"boolean"},{"type":"null"}]),
            json!([{"type":"array","unique_by":["id"],"items":{"type":"object","fields":{"id":{"type":"enum","values":["a","b","c"]},"payload":{"type":"number","domain":"integer"},"optional":{"type":"optional","of":{"type":"nullable","of":{"type":"boolean"}}}}}},{"type":"string","scale":false,"pattern":"ab|[x-z]{1,3}","samples":["ab","xy"]}]),
            json!([{"type":"object","fields":{"😀":{"type":"array","items":{"type":"array","items":{"type":"number"}}},"\u{e000}":{"type":"string","samples":["sample"]},"wrapped":{"type":"optional","of":{"type":"nullable","of":{"type":"string","scale":false}}}}}]),
        ];
        let source = include_str!("../harness.cjs");
        let prefix =
            &source[source.find("const bind =").unwrap()..source.find("const plan =").unwrap()];
        let policy_source = &source[source.find("const numberEdges =").unwrap()
            ..source.find("// Private pre-call anchors").unwrap()];
        let batch_source = &source[source.find("function batchArgs(").unwrap()
            ..source.find("let prepared=null").unwrap()];
        for schema in schemas {
            let types: Vec<Type> = serde_json::from_value(schema.clone()).unwrap();
            let policy = Policy::new(types, 7).unwrap();
            let mut requests = vec![];
            let mut expected = vec![];
            let mut add = |index, size, edge, benchmark, coverage, ordinal| {
                requests.push(json!({"index":index,"size":size,"edge":edge,"benchmark":benchmark,"coverage":coverage,"ordinal":ordinal}));
                let values = policy
                    .generated(
                        Generation {
                            index,
                            size,
                            edge,
                            benchmark,
                            coverage,
                            ordinal,
                            record: true,
                        },
                        &mut Budget::default(),
                    )
                    .unwrap();
                expected.push(Value::Array(values.iter().map(neutral).collect()));
            };
            for i in 0..33 {
                add(i, 12, true, false, None, i);
            }
            for i in 0..16 {
                add(
                    policy.random(i) % 10000,
                    1 + policy.random(i + 16) % 16,
                    false,
                    false,
                    None,
                    i,
                );
            }
            for i in 0..policy.coverage.len() {
                add(i as u32, 4, false, false, Some(i), i as u32);
            }
            for (batch, call) in [(0u32, 0u32), (0, 1), (1, 0), (29, 16)] {
                let values = policy
                    .batch(0, 3, batch, call, &mut Budget::default())
                    .unwrap();
                requests.push(json!({"batch":batch,"call":call,"size":3}));
                expected.push(Value::Array(values.iter().map(neutral).collect()));
            }
            let mut patterns = serde_json::Map::new();
            fn patterns_for(t: &Type, out: &mut serde_json::Map<String, Value>) {
                match t {
                    Type::String {
                        pattern: Some(text),
                        ..
                    } => {
                        out.insert(
                            text.clone(),
                            serde_json::to_value(crate::string_pattern::compile(text).unwrap())
                                .unwrap(),
                        );
                    }
                    Type::Array { items, .. } => patterns_for(items, out),
                    Type::Nullable { of } | Type::Optional { of } => patterns_for(of, out),
                    Type::Object { fields } => {
                        for t in fields.values() {
                            patterns_for(t, out);
                        }
                    }
                    _ => (),
                }
            }
            for t in policy.types() {
                patterns_for(t, &mut patterns);
            }
            let plan = json!({"inputs":{"types":schema,"cases":[]},"seed":7,"patterns":patterns,"sizes":[3],"requests":requests});
            // Reuse the production policy, rather than maintaining a second JS
            // implementation. This bounded fixture encodes data only, not timings.
            let encoder = r#"
function encode(v) {
  if(v===undefined) return {kind:'undefined'};
  if(v===null) return {kind:'null'};
  if(typeof v==='boolean') return {kind:'boolean',value:v};
  if(typeof v==='number') {const b=new ArrayBuffer(8),d=new DataView(b);d.setFloat64(0,v,false);return {kind:'number',value:d.getBigUint64(0,false).toString()};}
  if(typeof v==='string') {const units=[];for(let i=0;i<v.length;i++) units.push(v.charCodeAt(i));return {kind:'text',value:units};}
  if(Array.isArray(v)) return {kind:'array',value:v.map(encode)};
  return {kind:'object',value:Object.keys(v).map(k=>[k,encode(v[k])])};
}
function canonical(v) {return encode(v);}
const descriptions=plan.requests.map(r=>{
  const args=r.batch===undefined?generatedArgs(r.index,r.size,r.edge,r.benchmark,r.coverage===null?null:coveragePlans[r.coverage],r.ordinal):batchArgs(0,r.batch,r.call);
  return args.map(encode);
});
process.stdout.write(JSON.stringify(descriptions));
"#;
            let script = format!(
                "{prefix}\nconst plan=JSON.parse(process.argv[1]);\n{policy_source}\n{batch_source}\n{encoder}"
            );
            let output = std::process::Command::new(crate::execution::find_node().unwrap())
                .args(["-e", &script, &plan.to_string()])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            let actual = actual.as_array().unwrap();
            assert_eq!(actual.len(), expected.len());
            for (index, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
                assert!(
                    actual == expected,
                    "case {index}: {}",
                    difference(actual, expected, "$").unwrap()
                );
            }
        }
    }
    #[test]
    fn unsupported_schemas_and_integer_mapping_are_explicit() {
        for value in [
            json!([{"type":"date"}]),
            json!([{"type":"undefined"}]),
            json!([{"type":"optional","of":{"type":"number"}}]),
        ] {
            assert!(Policy::new(serde_json::from_value(value).unwrap(), 7).is_err());
        }
        let policy = Policy::new(
            vec![Type::Number {
                domain: NumberDomain::Integer,
            }],
            7,
        )
        .unwrap();
        assert!(matches!(
            policy.batch(0, 10, 0, 0, &mut Budget::default()).unwrap()[0],
            Literal::Integer(_)
        ));
        assert_eq!(policy.scaling()["status"], "unscaled");
        assert!(!policy.memo_sensitive());
    }
}
