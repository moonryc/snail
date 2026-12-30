//! Optional bounded evidence of the trusted timing scheduler's dispatch order.
//! No user source, argument values, worker replies, or protocol nonces enter it.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const MAX_ACTORS: usize = 2048;
const MAX_EVENTS: u64 = 2_000_000;

#[derive(Serialize)]
pub struct Trace {
    truncated: bool,
    actors: Vec<ActorTrace>,
}

#[derive(Serialize)]
struct ActorTrace {
    role: &'static str,
    pair: Option<usize>,
    variant: usize,
    events: u64,
    sha256: String,
    operations: BTreeMap<&'static str, u64>,
}

#[derive(Default)]
struct Collector {
    truncated: bool,
    actors: Vec<ActorState>,
    events: u64,
}

struct ActorState {
    role: &'static str,
    pair: Option<usize>,
    variant: usize,
    events: u64,
    digest: Sha256,
    operations: BTreeMap<&'static str, u64>,
}

thread_local! {
    static COLLECTOR: RefCell<Option<Rc<RefCell<Collector>>>> = const { RefCell::new(None) };
}

/// A single evaluation, on the caller's thread. Collection is inactive by default.
#[doc(hidden)]
pub fn collect<T>(enabled: bool, evaluate: impl FnOnce() -> T) -> (T, Option<Trace>) {
    if !enabled {
        return (evaluate(), None);
    }
    struct Restore(Option<Rc<RefCell<Collector>>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            COLLECTOR.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let state = Rc::new(RefCell::new(Collector::default()));
    let _restore = Restore(COLLECTOR.with(|slot| slot.replace(Some(Rc::clone(&state)))));
    let output = evaluate();
    let state = state.borrow();
    let trace = Trace {
        truncated: state.truncated,
        actors: state
            .actors
            .iter()
            .map(|actor| ActorTrace {
                role: actor.role,
                pair: actor.pair,
                variant: actor.variant,
                events: actor.events,
                sha256: format!("{:x}", actor.digest.clone().finalize()),
                operations: actor.operations.clone(),
            })
            .collect(),
    };
    (output, Some(trace))
}

pub(crate) struct Actor {
    collector: Rc<RefCell<Collector>>,
    slot: usize,
}

pub(crate) fn actor(role: &'static str, pair: Option<usize>, variant: usize) -> Option<Actor> {
    COLLECTOR.with(|slot| {
        let collector = Rc::clone(slot.borrow().as_ref()?);
        let mut state = collector.borrow_mut();
        let slot = state.actors.len();
        if slot == MAX_ACTORS {
            state.truncated = true;
            return None;
        }
        state.actors.push(ActorState {
            role,
            pair,
            variant,
            events: 0,
            digest: Sha256::new(),
            operations: BTreeMap::new(),
        });
        drop(state);
        Some(Actor { collector, slot })
    })
}

impl Actor {
    pub(crate) fn record(&self, operation: &'static str, coordinates: &[u64]) {
        let mut state = self.collector.borrow_mut();
        if state.events == MAX_EVENTS {
            state.truncated = true;
            return;
        }
        state.events += 1;
        let actor = &mut state.actors[self.slot];
        actor.events += 1;
        *actor.operations.entry(operation).or_default() += 1;
        actor.digest.update((operation.len() as u64).to_le_bytes());
        actor.digest.update(operation.as_bytes());
        actor
            .digest
            .update((coordinates.len() as u64).to_le_bytes());
        for i in coordinates {
            actor.digest.update(i.to_le_bytes());
        }
    }

    pub(crate) fn record_worker_request(&self, request: &serde_json::Value) {
        let operation = match request["op"].as_str() {
            Some("check") => "check",
            Some("prepare") => "prepare",
            Some("sample") => "sample",
            Some("native_sample") => "native_sample",
            Some("batch_result") => "batch_result",
            Some("oracle") => "oracle",
            Some("diagnose") => "diagnose",
            Some("inspect") => "inspect",
            Some("call") => "call",
            Some("result") => "result",
            _ => "other",
        };
        let coordinates = ["index", "batch", "count", "call", "prefix", "leaf"]
            .map(|field| request[field].as_u64().unwrap_or(u64::MAX));
        self.record(operation, &coordinates);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn digest_identifies_order_and_coordinates_not_actor_identity_or_private_data() {
        use serde_json::json;
        let (_, trace) = collect(true, || {
            for i in 0..4 {
                let actor = actor("primary", None, i).unwrap();
                let mut events = [
                    json!({"op":"check"}),
                    json!({"op":"sample","index":1,"batch":2}),
                ];
                events[0]["nonce"] = json!(i);
                events[0]["data"] = json!("private data excluded");
                if i == 2 {
                    events.reverse();
                }
                if i == 3 {
                    events[1]["index"] = json!(2);
                }
                for event in &events {
                    actor.record_worker_request(event);
                }
            }
        });
        let trace = trace.unwrap();
        assert!(!trace.truncated);
        let a = &trace.actors;
        assert_eq!(a[0].sha256, a[1].sha256);
        assert_ne!(a[0].sha256, a[2].sha256);
        assert_ne!(a[0].sha256, a[3].sha256);
        assert_eq!(a[0].operations, a[2].operations);
        assert_eq!(a[0].events, 2);
        assert!(actor("primary", None, 0).is_none());
    }
}
