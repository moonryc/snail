//! Bounded, streaming native-value graphs, with strong identity anchors.
use super::native::{Invocation, Kind, Native, Object};
use crate::error::{Error, ExitCode};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
const MAX_NODES: usize = 2_001_024;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_DEPTH: usize = 256;
fn unsupported(message: &str) -> Error {
    Error::new(ExitCode::Unsupported, message)
}
#[derive(Default)]
pub(crate) struct Anchors {
    nodes: HashMap<usize, u64>,
    // Own references in first-encounter order, never randomized table order.
    // Equal graphs must have the same reference-release traversal.
    retained: Vec<Object>,
}
impl Drop for Anchors {
    fn drop(&mut self) {
        // Vec's public contract does not specify element destruction order.
        for object in self.retained.drain(..) {
            drop(object);
        }
    }
}
impl Anchors {
    fn id(&mut self, value: &Object) -> Result<u64, Error> {
        if let Some(id) = self.nodes.get(&value.identity()) {
            return Ok(*id);
        }
        if self.nodes.len() >= MAX_NODES {
            return Err(unsupported("Python identity graph exceeds its node limit"));
        }
        let id = self.nodes.len() as u64;
        self.nodes.insert(value.identity(), id);
        self.retained.push(value.clone());
        Ok(id)
    }
    pub(crate) fn before(args: &Object) -> Result<Self, Error> {
        let mut result = Self::default();
        let mut active = HashSet::new();
        result.walk(args, 0, &mut active)?;
        Ok(result)
    }
    fn walk(
        &mut self,
        value: &Object,
        depth: usize,
        active: &mut HashSet<usize>,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(unsupported("Python value exceeds its nesting limit"));
        }
        if active.contains(&value.identity()) {
            return Err(unsupported("Python cyclic values are not supported"));
        }
        if self.nodes.contains_key(&value.identity()) {
            return Ok(());
        }
        self.id(value)?;
        active.insert(value.identity());
        match value.kind()? {
            Kind::List | Kind::Tuple => {
                let length = value.len()?;
                if length > MAX_NODES {
                    return Err(unsupported("Python sequence exceeds its node limit"));
                }
                for i in 0..length {
                    self.walk(&value.item(i)?, depth + 1, active)?;
                }
            }
            Kind::Dict => {
                for (key, item) in value.entries()? {
                    self.walk(&key, depth + 1, active)?;
                    self.walk(&item, depth + 1, active)?;
                }
            }
            Kind::Set | Kind::FrozenSet => {
                for item in ordered_elements(value, depth)? {
                    self.walk(&item, depth + 1, active)?;
                }
            }
            _ => {}
        }
        active.remove(&value.identity());
        Ok(())
    }
}
struct Encoder<'a> {
    hash: Sha256,
    anchors: &'a mut Anchors,
    seen: HashSet<usize>,
    active: HashSet<usize>,
    bytes: usize,
    nodes: usize,
}
impl<'a> Encoder<'a> {
    fn new(anchors: &'a mut Anchors) -> Self {
        Self {
            hash: Sha256::new(),
            anchors,
            seen: HashSet::new(),
            active: HashSet::new(),
            bytes: 0,
            nodes: 0,
        }
    }
    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .filter(|n| *n <= MAX_BYTES)
            .ok_or_else(|| unsupported("Python canonical value exceeds 128 MiB"))?;
        self.hash.update(bytes);
        Ok(())
    }
    fn number(&mut self, value: u64) -> Result<(), Error> {
        self.write(&value.to_le_bytes())
    }
    fn blob(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.number(bytes.len() as u64)?;
        self.write(bytes)
    }
    fn node(&mut self, value: &Object, depth: usize) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(unsupported("Python value exceeds its nesting limit"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(unsupported("Python canonical value exceeds its node limit"));
        }
        let pointer = value.identity();
        if self.active.contains(&pointer) {
            return Err(unsupported("Python cyclic values are not supported"));
        }
        let id = self.anchors.id(value)?;
        if !self.seen.insert(pointer) {
            self.write(&[0x80])?;
            return self.number(id);
        }
        self.write(&[0x81])?;
        self.number(id)?;
        self.active.insert(pointer);
        let kind = value.kind()?;
        match kind {
            Kind::None => self.write(&[1])?,
            Kind::Bool => self.write(&[2, u8::from(value.boolean())])?,
            Kind::Int => {
                self.write(&[3])?;
                self.blob(&value.scalar_bytes()?)?;
            }
            Kind::Float => {
                self.write(&[4])?;
                let number = value.float();
                self.number(if number.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    number.to_bits()
                })?;
            }
            Kind::String => {
                self.write(&[5])?;
                self.blob(&value.scalar_bytes()?)?;
            }
            Kind::List | Kind::Tuple => {
                self.write(&[if kind == Kind::List { 6 } else { 7 }])?;
                let length = value.len()?;
                self.number(length as u64)?;
                if length > MAX_NODES {
                    return Err(unsupported("Python sequence exceeds its node limit"));
                }
                for i in 0..length {
                    self.node(&value.item(i)?, depth + 1)?;
                }
            }
            Kind::Dict => {
                self.write(&[8])?;
                self.number(value.len()? as u64)?;
                for (key, item) in value.entries()? {
                    self.node(&key, depth + 1)?;
                    self.node(&item, depth + 1)?;
                }
            }
            Kind::Set | Kind::FrozenSet => {
                self.write(&[if kind == Kind::Set { 9 } else { 10 }])?;
                let elements = ordered_elements(value, depth)?;
                self.number(elements.len() as u64)?;
                for item in elements {
                    self.node(&item, depth + 1)?;
                }
            }
        }
        self.active.remove(&pointer);
        Ok(())
    }
    fn finish(self) -> String {
        format!("{:x}", self.hash.finalize())
    }
}
fn ordered_elements(value: &Object, depth: usize) -> Result<Vec<Object>, Error> {
    let mut keyed = Vec::new();
    for item in value.elements()? {
        let mut anchors = Anchors::default();
        let mut encoder = Encoder::new(&mut anchors);
        encoder.node(&item, depth + 1)?;
        keyed.push((encoder.finish(), item));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    if keyed.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(unsupported(
            "Python unordered graph has ambiguous canonical elements",
        ));
    }
    Ok(keyed.into_iter().map(|(_, item)| item).collect())
}
pub(crate) fn result_hash(value: &Object) -> Result<String, Error> {
    // Number identities from the returned graph only, not from the arguments.
    let mut anchors = Anchors::default();
    let mut encoder = Encoder::new(&mut anchors);
    encoder.write(b"python-result-v1")?;
    encoder.node(value, 0)?;
    Ok(encoder.finish())
}
fn arguments(args: &Object, anchors: &mut Anchors) -> Result<String, Error> {
    let mut encoder = Encoder::new(anchors);
    encoder.write(b"python-arguments-v1")?;
    encoder.node(args, 0)?;
    Ok(encoder.finish())
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Hashes {
    pub outcome: String,
    pub arguments: String,
}
pub(crate) struct Prepared {
    pub args: Object,
    anchors: Anchors,
}
impl Prepared {
    pub(crate) fn new(args: Object) -> Result<Self, Error> {
        let anchors = Anchors::before(&args)?;
        Ok(Self { args, anchors })
    }
    pub(crate) fn complete(mut self, invocation: &Invocation) -> Result<(Hashes, Retained), Error> {
        let post = arguments(&self.args, &mut self.anchors)?;
        let mut encoder = Encoder::new(&mut self.anchors);
        encoder.write(b"python-outcome-v1")?;
        encoder.blob(
            invocation
                .exception
                .as_deref()
                .unwrap_or("return")
                .as_bytes(),
        )?;
        encoder.node(&self.args, 0)?;
        encoder.node(&invocation.value, 0)?;
        let hashes = Hashes {
            outcome: encoder.finish(),
            arguments: post.clone(),
        };
        Ok((
            hashes,
            Retained {
                args: self.args,
                anchors: self.anchors,
                immediate: post,
            },
        ))
    }
}
pub(crate) struct Retained {
    args: Object,
    anchors: Anchors,
    immediate: String,
}
#[cfg(test)]
impl Retained {
    pub(crate) fn anchors_in_identity_order(&self) -> bool {
        self.anchors
            .retained
            .iter()
            .enumerate()
            .all(|(id, value)| self.anchors.nodes.get(&value.identity()) == Some(&(id as u64)))
    }
}
#[derive(Default)]
pub(crate) struct CheckPhase {
    retained: Vec<Retained>,
}
impl CheckPhase {
    pub(crate) fn retain(&mut self, value: Retained) {
        self.retained.push(value);
    }
    pub(crate) fn finish(mut self, native: &Native) -> Result<(), Error> {
        native.collect()?;
        for value in &mut self.retained {
            if arguments(&value.args, &mut value.anchors)? != value.immediate {
                return Err(unsupported(
                    "Python deferred argument mutation after private full GC",
                ));
            }
        }
        native.validate()
    }
}
