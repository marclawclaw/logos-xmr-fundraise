//! The program's instructions: one per [`Fundraise`] operation, and
//! [`Program`], the state they act on. Monero chain state comes from each
//! sale's attestation ([`monero_lightclient::attestation`]), a separate program
//! whose state an instruction is given, read-only.
//!
//! This is the ABI a LEZ program exposes and a client encodes (borsh, or
//! JSON through serde). The program keeps a [`Program`] in its state, reads
//! the caller and the time from the transaction, calls [`Program::execute`],
//! and turns the returned [`crate::Effect`]s into token-program calls.
//!
//! A [`Program`] can run with all its records at hand, or partially, with
//! only those an instruction needs loaded (see [`monero_lightclient::store`]).

use alloc::vec::Vec;

use borsh::{BorshDeserialize, BorshSerialize};
use monero_lightclient::{
    attestation::Attestation,
    block::InclusionProof,
    key_image::KeyImageProof,
    payment::OutputProof,
    store::{Misses, Partial, StoreError, StoredChange},
    tx::TxEvidence,
    Hash,
};
use serde::{Deserialize, Serialize};

use crate::{AccountId, AttestationChoice, Clock, Context, Error, Fundraise, Globals, Outcome, SaleId, Terms, Time};

/// One call into the program. Each variant names the [`Fundraise`]
/// operation of the same name (in snake case) and carries its arguments; the
/// caller and the time come from the transaction.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Instruction {
    /// Open a sale (the caller is the seller and locks the pool and the
    /// bond), reading the attestation `attestation` names.
    OpenSale { attestation: AttestationChoice, terms: Terms },
    /// Register a payment to the sale address for `account`.
    Register { sale: SaleId, account: AccountId, tx: TxEvidence, inclusion: InclusionProof, output: OutputProof },
    /// Register a registered output's key image (the seller's proof).
    RegisterKeyImage { sale: SaleId, one_time_key: Hash, key_image: Hash, proof: KeyImageProof },
    /// Report a spend of a registered output at or below the window's end.
    ReportSpend { sale: SaleId, tx: TxEvidence, inclusion: InclusionProof },
    /// Report a key image not registered in time.
    MissedKeyImage { sale: SaleId, one_time_key: Hash },
    /// Close registration after `R`.
    Close { sale: SaleId },
    /// Claim the caller's share of the pool.
    Claim { sale: SaleId },
    /// Return the bond to the seller.
    ReleaseBond { sale: SaleId },
    /// Return the pool to the seller when nothing was registered.
    ReclaimPool { sale: SaleId },
}

/// What an instruction returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Returned {
    /// Nothing.
    Unit,
    /// A new sale's id.
    Sale(SaleId),
    /// An amount: piconero registered, tokens paid, a reward.
    Amount(#[serde(with = "crate::amount")] u128),
}

/// The small state a program keeps with every message.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct ProgramHead {
    /// The sales' globals.
    pub globals: Globals,
}

/// The program's state: every sale, complete or loaded in part.
#[derive(Clone, Debug)]
pub struct Program {
    /// The sales.
    pub fundraise: Fundraise,
    tracking: bool,
}

impl Program {
    /// An empty program on a clock of `second` units per second (LEZ: 1000).
    pub fn new(second: Time) -> Self {
        Program { fundraise: Fundraise::new(second), tracking: false }
    }

    /// A program holding only `head`, its records to be loaded (see
    /// [`monero_lightclient::store`]). It keeps track of what each run changes.
    pub fn partial(head: ProgramHead) -> Self {
        Program { fundraise: Fundraise::partial(head.globals), tracking: true }
    }

    /// Keep track of what runs change, rather than forgetting it after each.
    pub fn track_changes(&mut self) {
        self.tracking = true;
    }

    /// Name the program every sale's domain commits to (on LEZ, its account).
    pub fn set_program_id(&mut self, id: Hash) {
        self.fundraise.set_program_id(id);
    }

    /// The small state.
    pub fn head(&self) -> ProgramHead {
        ProgramHead { globals: self.fundraise.globals().clone() }
    }

    /// Every record, as stored keys and values.
    pub fn records(&self) -> Vec<StoredChange> {
        let mut out = Vec::new();
        self.fundraise.records(&mut out);
        out
    }

    /// The attestation program a run of `instruction` may read: that of the
    /// sale it concerns, for the instructions that check evidence or a
    /// deadline; `None` for the others, or an unknown sale.
    pub fn attestation_for(&self, instruction: &Instruction) -> Option<AccountId> {
        use Instruction as I;
        let sale = match instruction {
            I::OpenSale { attestation, .. } => return Some(attestation.program),
            I::RegisterKeyImage { .. } | I::MissedKeyImage { .. } => return None,
            I::Register { sale, .. }
            | I::ReportSpend { sale, .. }
            | I::Close { sale }
            | I::Claim { sale }
            | I::ReleaseBond { sale }
            | I::ReclaimPool { sale } => *sale,
        };
        self.fundraise.sale(sale).map(|s| s.source.program)
    }

    /// The attestation program the last run relied on, if any: the one whose
    /// state the program must check.
    pub fn consulted(&self) -> Option<AccountId> {
        self.fundraise.consulted()
    }

    /// Run `instruction` as `ctx.caller` at `ctx.now`, reading `attestation`
    /// if it needs Monero. A refused instruction changes nothing.
    pub fn execute(
        &mut self,
        ctx: &Context,
        instruction: Instruction,
        attestation: Option<&Attestation>,
    ) -> Result<Outcome<Returned>, Error> {
        let second = self.fundraise.globals().second;
        if attestation.is_some_and(|a| a.config().second != second) {
            return Err(Error::WrongAttestation);
        }
        let clock = attestation.map(|a| Clock {
            config: a.config_hash(),
            tip_height: a.chain().tip().height,
            tip: a.chain().tip().timestamp.saturating_mul(second),
            stalls: a.stalls().clone(),
        });
        self.fundraise.consulted.set(None);
        self.fundraise.set_clock(clock);
        let outcome = self.dispatch(ctx, instruction, attestation);
        self.fundraise.set_clock(None);
        let outcome = outcome?;
        if !self.tracking {
            self.fundraise.settle();
        }
        Ok(outcome)
    }

    fn dispatch(
        &mut self,
        ctx: &Context,
        instruction: Instruction,
        attestation: Option<&Attestation>,
    ) -> Result<Outcome<Returned>, Error> {
        use Instruction as I;
        let f = &mut self.fundraise;
        let chain = || attestation.ok_or(Error::AttestationMissing);
        fn amount<T: Into<u128>>(o: Outcome<T>) -> Outcome<Returned> {
            Outcome { value: Returned::Amount(o.value.into()), effects: o.effects }
        }
        fn unit(o: Outcome<()>) -> Outcome<Returned> {
            Outcome { value: Returned::Unit, effects: o.effects }
        }
        Ok(match instruction {
            I::OpenSale { attestation, terms } => {
                let o = f.open_sale(ctx, chain()?, attestation, terms)?;
                Outcome { value: Returned::Sale(o.value), effects: o.effects }
            }
            I::Register { sale, account, tx, inclusion, output } => {
                amount(f.register(ctx, sale, chain()?, account, &tx, &inclusion, &output)?)
            }
            I::RegisterKeyImage { sale, one_time_key, key_image, proof } => {
                unit(f.register_key_image(ctx, sale, &one_time_key, &key_image, &proof)?)
            }
            I::ReportSpend { sale, tx, inclusion } => amount(f.report_spend(ctx, sale, chain()?, &tx, &inclusion)?),
            I::MissedKeyImage { sale, one_time_key } => amount(f.missed_key_image(ctx, sale, &one_time_key)?),
            I::Close { sale } => amount(f.close(ctx, sale)?),
            I::Claim { sale } => amount(f.claim(ctx, sale)?),
            I::ReleaseBond { sale } => amount(f.release_bond(ctx, sale)?),
            I::ReclaimPool { sale } => amount(f.reclaim_pool(ctx, sale)?),
        })
    }
}

impl Partial for Program {
    fn load(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), StoreError> {
        self.fundraise.load(key, value)
    }

    fn misses(&self, out: &mut Misses) {
        self.fundraise.misses(out);
    }

    fn make_strict(&mut self) {
        self.fundraise.make_strict();
    }

    fn changes(&self, out: &mut Vec<StoredChange>) {
        self.fundraise.changes(out);
    }
}
