//! The XMR fundraise LEZ program's messages, state and token calls, shared by
//! the guest (`methods/guest/src/bin/fundraise.rs`), host tools and clients.
//! Monero chain state comes from each sale's attestation, a program of its
//! own (`monero_attestation_types`, from
//! marclawclaw/logos-monero-attestation).
//!
//! The layout is zXMR's bridge program's, applied to `fundraise-core`:
//!
//! * the *root*, seed [`STATE_SEED`] ([`state_account`]), holds the small
//!   [`Root`]; every message from a transaction goes to it;
//! * each *record* (a sale, a contribution, a registered key image, a
//!   holding), seed `SHA-256(key)` ([`record_account`]), holds one record of
//!   the [`State`]: its data is the record's stored value.
//!
//! A message carries *claims*: the stored key and value of every record it
//! needs ([`Claim`]). The root builds a partial [`State`] from them, runs the
//! instruction on it, refuses if the run used a record not claimed, and sends
//! each claimed record a [`Message::Apply`] that checks the claim and writes
//! the new value, in the same transaction. A client learns the claims with
//! [`dry_run`].
//!
//! An instruction that reads Monero (evidence, or a deadline pushed back by
//! stalls) also carries the attestation's root and the records it read
//! ([`AttestationClaims`]); the root runs on them read-only and checks them
//! with an [`AttestationMessage::Expect`] to the attestation the sale names,
//! picked from the sale's record, never from the message.
//!
//! A message names its `caller`, who signs; it carries `now` (LEZ
//! milliseconds) and is valid only in blocks stamped in
//! `[now, now + MAX_CLOCK_SKEW)`. The sale's effects become calls to the token
//! and ATA programs ([`tokens`]).
//!
//! # Proof of work
//!
//! The only attestation program deployed so far checks no proofs of work
//! (`PowMode::Unchecked`): anyone can forge a chain with whatever payments
//! they like. `fundraise-core` accepts such an attestation only in a `devnet`
//! build. **A sale on it is a devnet prototype.**

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(missing_docs)]

extern crate alloc;

pub mod tokens;

use alloc::vec::Vec;

use borsh::{BorshDeserialize, BorshSerialize};
use fundraise_core::{Context, Error, Instruction, Outcome, Program, ProgramHead, Returned};
use monero_lightclient::{
    attestation::Attestation,
    store::{Misses, Partial, StoreError, StoredChange, StoredKey},
};

pub use fundraise_core;
pub use monero_attestation_types as attestation;
pub use monero_attestation_types::{
    is_chain_key, pda, record_account, record_seed, state_account, state_seed, AccountId, Apply, AttestationClaims,
    AttestationMessage, Claim, Write, CLOCK_UNITS_PER_SECOND, MAX_CLOCK_SKEW, STATE_SEED,
};
pub use tokens::TokenPrograms;

/// The messages the program accepts, borsh-encoded: the tag byte is the
/// variant index.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// Start the program, once, calling the token programs `tokens`.
    /// `deployer` signs; it has no powers afterwards (the program has no
    /// admin), and is recorded only so buyers can see who chose the token
    /// programs. The transaction declares the root, with the root PDA's
    /// evidence.
    Initialize {
        /// The initializing account; it signs.
        deployer: AccountId,
        /// The token and ATA programs, fixed for the deployment.
        tokens: TokenPrograms,
    },
    /// Run one instruction (borsh of `fundraise_core::Instruction`) as
    /// `caller`, who signs, at time `now`, on the records claimed, and on the
    /// state of the sale's attestation if it needs one.
    Execute {
        /// The account the sale sees as the caller; it signs.
        caller: AccountId,
        /// The current LEZ time (milliseconds); the transaction is valid only
        /// in blocks stamped in `[now, now + MAX_CLOCK_SKEW)`.
        now: u64,
        /// Borsh of a `fundraise_core::Instruction`.
        ix: Vec<u8>,
        /// The records the instruction uses, in key order.
        claims: Vec<Claim>,
        /// The state of the sale's attestation the instruction uses, if any.
        /// Ignored, and not checked, if the instruction did not consult one.
        attestation: Option<AttestationClaims>,
    },
    /// From the root to a record, in the same transaction: check the record
    /// holds `expect` and write it. Refused from anyone else.
    Apply {
        /// The record's stored key.
        key: StoredKey,
        /// What it holds (`None`: nothing).
        expect: Option<Vec<u8>>,
        /// What to do with it.
        write: Write,
    },
}

/// The root actor's state.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Root {
    /// The sales' small state.
    pub head: ProgramHead,
    /// The account that initialized the program.
    pub deployer: AccountId,
    /// The token and ATA programs the effects call.
    pub tokens: TokenPrograms,
}

/// The program's state: the sales, and the attestation an instruction may
/// read. Complete in tests; partial, with the records a message claims, in
/// the program.
#[derive(Clone, Debug)]
pub struct State {
    /// The sales.
    pub program: Program,
    /// The state of the attestation the instruction may consult, read-only.
    pub attestation: Option<Attestation>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    /// The state a program starts with.
    pub fn new() -> Self {
        State { program: Program::new(CLOCK_UNITS_PER_SECOND), attestation: None }
    }

    /// A state holding only `head`, its records to be loaded, reading
    /// `attestation`.
    pub fn partial(head: ProgramHead, attestation: Option<Attestation>) -> Self {
        State { program: Program::partial(head), attestation }
    }

    /// Every record, as stored keys and values.
    pub fn records(&self) -> Vec<StoredChange> {
        self.program.records()
    }

    /// Run `ix` as `caller` at `now`: what it returned and the token effects
    /// to carry out ([`tokens::TokenPrograms::effects`]).
    pub fn execute(&mut self, caller: AccountId, now: u64, ix: Instruction) -> Result<Outcome<Returned>, Error> {
        self.program.execute(&Context { caller, now }, ix, self.attestation.as_ref())
    }
}

/// Light-client keys go to the attestation, the rest to the sales. The
/// attestation is read-only: its changes, which a run cannot make, are not
/// reported.
impl Partial for State {
    fn load(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), StoreError> {
        if is_chain_key(key) {
            self.attestation.as_mut().ok_or(StoreError::UnknownTag)?.load(key, value)
        } else {
            self.program.load(key, value)
        }
    }

    fn misses(&self, out: &mut Misses) {
        self.program.misses(out);
        if let Some(a) = &self.attestation {
            a.misses(out);
        }
    }

    fn make_strict(&mut self) {
        self.program.make_strict();
        if let Some(a) = &mut self.attestation {
            a.make_strict();
        }
    }

    fn changes(&self, out: &mut Vec<StoredChange>) {
        self.program.changes(out);
    }
}

/// What a message did to the records it claimed: one [`Message::Apply`] per
/// claim, as `(key, expect, write)`, in claim order. Fails if the run changed
/// a record not claimed.
pub fn applies(claims: &[Claim], state: &State) -> Result<Vec<Apply>, StoredKey> {
    let mut changes = Vec::new();
    state.changes(&mut changes);
    monero_attestation_types::applies(claims, changes)
}

/// A client's dry run: what `f` returned, and what a message running it must
/// carry.
#[cfg(feature = "std")]
#[derive(Debug)]
pub struct DryRun<T> {
    /// What `f` returned.
    pub out: T,
    /// The sale records it used.
    pub claims: Vec<Claim>,
    /// The attestation state it used, if it consulted the attestation.
    pub attestation: Option<AttestationClaims>,
    /// The attestation program it consulted: the one whose root and records
    /// the transaction must declare.
    pub consulted: Option<AccountId>,
    /// The state as `f` left it.
    pub state: State,
}

/// A client's dry run of `f` from `root`, reading the attestation whose root
/// is `attestation` (that of the sale the instruction concerns, if it may
/// need one), fetching records of either with `fetch` as the run asks for
/// them: light-client keys ([`is_chain_key`]) from the attestation program,
/// the others from this one.
#[cfg(feature = "std")]
pub fn dry_run<T, E>(
    root: &Root,
    attestation: Option<&attestation::AttestationHead>,
    fetch: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>, E>,
    f: impl FnMut(&mut State) -> T,
) -> Result<DryRun<T>, monero_lightclient::store::RunError<E>> {
    let fresh = || State::partial(root.head.clone(), attestation.map(|h| Attestation::partial(h.clone())));
    let (out, state, used) = monero_lightclient::store::run_loading(fresh, fetch, f)?;
    let consulted = state.program.consulted();
    let (chain, records): (Vec<_>, Vec<_>) = used.into_iter().partition(|(k, _)| is_chain_key(k));
    let to_claims = |v: Vec<StoredChange>| v.into_iter().map(|(key, value)| Claim { key, value }).collect();
    let attestation = match (consulted, attestation) {
        (Some(_), Some(head)) => {
            Some(AttestationClaims { root: borsh::to_vec(head).expect("encodes"), claims: to_claims(chain) })
        }
        _ => None,
    };
    Ok(DryRun { out, claims: to_claims(records), attestation, consulted, state })
}
