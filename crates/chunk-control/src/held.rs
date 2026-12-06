//! The open claims one holder holds, keyed by operation ID, as a topic stream follows them through control's claim
//! feed. A stream resumes with the changes after a position within retained history, and otherwise starts from a
//! snapshot; either way each update reflects the state at its position.

use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
};

use chunk_proto::sync::v1 as sync;

use crate::{
    Control, Generation, Result,
    state::{Claim, Holder, Phase, State, feed::Change},
};

/// What a kind of holder's topic carries for each open claim it holds.
pub(crate) trait Holding {
    type Value: Clone + PartialEq;
    /// What reading values needs from a state, read once per update that touches the holder's claims.
    type Context;

    /// The holder named `id`.
    fn holder(id: &str) -> Holder;

    fn context(state: &State) -> Result<Self::Context>;

    /// The value of the open claim `operation`.
    fn value(context: &Self::Context, operation: &str, claim: &Claim) -> Result<Self::Value>;
}

/// One holder's claims as one stream last sent them.
pub(crate) struct View<H: Holding> {
    holder: Holder,
    /// The value last sent for each key, so an unchanged claim is not sent again.
    sent: BTreeMap<String, H::Value>,
    /// The position of the last update.
    position: Generation,
    holding: PhantomData<H>,
}

/// What changed since a stream's previous update, keyed by operation ID.
pub(crate) struct Delta<V> {
    pub position: Generation,
    pub snapshot: bool,
    pub upserts: Vec<(String, V)>,
    pub removed: Vec<String>,
}

impl<H: Holding> View<H> {
    /// Opens the view of holder `id`'s claims and returns its first delta: the changes after `after` when that position
    /// is within retained history, or else a snapshot.
    pub fn open(control: &Control, id: &str, after: Option<Generation>) -> Result<(Self, Delta<H::Value>)> {
        let mut view = Self {
            holder: H::holder(id),
            sent: BTreeMap::new(),
            position: Generation::default(),
            holding: PhantomData,
        };
        let resumed = after.and_then(|after| Some((after, control.authority.feed().after(after)?)));
        let delta = if let Some((after, (changes, state))) = resumed {
            view.position = after;
            view.changes(&state, &changes)?
        } else {
            let state = control.state()?;
            view.snapshot(&state)?
        };
        Ok((view, delta))
    }

    /// The delta since the previous one, or `None` when control has not committed since. A commit that touched none of
    /// the holder's claims only advances the position, and one outside retained history sends a new snapshot.
    pub fn next(&mut self, control: &Control) -> Result<Option<Delta<H::Value>>> {
        match control.authority.feed().after(self.position) {
            Some((_, state)) if state.position() == self.position => Ok(None),
            Some((changes, state)) => self.changes(&state, &changes).map(Some),
            None => {
                let state = control.state()?;
                self.snapshot(&state).map(Some)
            }
        }
    }

    fn snapshot(&mut self, state: &State) -> Result<Delta<H::Value>> {
        let context = H::context(state)?;
        let mut sent = BTreeMap::new();
        for operation in state.claims.keys() {
            if let Some(value) = self.value(state, &context, operation)? {
                sent.insert(operation.clone(), value);
            }
        }
        self.sent = sent;
        self.position = state.position();
        let upserts = self.sent.iter().map(|(operation, value)| (operation.clone(), value.clone())).collect();
        Ok(Delta { position: self.position, snapshot: true, upserts, removed: Vec::new() })
    }

    /// The holder's claims that `changes` touched, read from `state`, which they lead to. A touched claim no longer
    /// held is removed whether or not this stream sent it, since a resumed stream's client may hold it.
    fn changes(&mut self, state: &State, changes: &[Change]) -> Result<Delta<H::Value>> {
        let touched: BTreeSet<_> =
            changes.iter().filter(|change| change.holder == self.holder).map(|change| &change.claim).collect();
        self.position = state.position();
        let mut delta = Delta { position: self.position, snapshot: false, upserts: Vec::new(), removed: Vec::new() };
        if touched.is_empty() {
            return Ok(delta);
        }
        let context = H::context(state)?;
        for operation in touched {
            match self.value(state, &context, operation)? {
                Some(value) if self.sent.get(operation) != Some(&value) => {
                    delta.upserts.push((operation.clone(), value.clone()));
                    self.sent.insert(operation.clone(), value);
                }
                Some(_) => {}
                None => {
                    self.sent.remove(operation);
                    delta.removed.push(operation.clone());
                }
            }
        }
        Ok(delta)
    }

    /// The value of `operation`'s claim, while it is open and this view's holder holds it.
    fn value(&self, state: &State, context: &H::Context, operation: &str) -> Result<Option<H::Value>> {
        let claim = state.claims.get(operation).filter(|claim| claim.phase != Phase::Released);
        match claim.filter(|claim| claim.holder() == self.holder) {
            Some(claim) => H::value(context, operation, claim).map(Some),
            None => Ok(None),
        }
    }
}

impl<V> Delta<V> {
    /// The delta as its topic's update, with each value encoded by `encode`.
    pub fn update(self, encode: impl Fn(V) -> Vec<u8>) -> sync::Update {
        let upserts = self.upserts.into_iter().map(|(operation, value)| sync::Entry {
            key: operation,
            state: Some(sync::entry::State::Value(encode(value).into())),
        });
        sync::Update {
            position: position(self.position),
            snapshot: self.snapshot,
            upserts: upserts.collect(),
            removed: self.removed,
            ..sync::Update::default()
        }
    }
}

pub(crate) fn position(generation: Generation) -> Option<sync::Position> {
    (generation.revision != 0).then_some(sync::Position { epoch: generation.epoch, revision: generation.revision })
}
