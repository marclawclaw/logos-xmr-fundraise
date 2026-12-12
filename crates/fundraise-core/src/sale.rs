//! The sales' state and their operations.

use alloc::{vec, vec::Vec};
use core::cell::Cell;

use borsh::{BorshDeserialize, BorshSerialize};
use monero_lightclient::{
    attestation::PowMode,
    block::InclusionProof,
    chain::{ChainView, Inclusion},
    key_image::KeyImageProof,
    payment::{verify_payment_to_checked, OutputProof},
    store::{Misses, Partial, StoreError, StoredChange, Table},
    tx::{Tx, TxEvidence},
    wide::mul_div,
    Hash,
};
use serde::{Deserialize, Serialize};

use crate::{
    contribution_message, sale_domain, AccountId, Amount, AttestationChoice, BondStatus, ChainSource, Clock, Context,
    Contribution, Effect, Error, Holding, Outcome, Piconero, Sale, SaleId, Terms, Time, Violation,
};

/// Blocks of evidence a sale keeps in hand beyond its deadlines, about two
/// days: its periods plus this must fit in the attestation's retention.
pub const EVIDENCE_MARGIN_BLOCKS: u64 = 1440;

/// The record tables' tags. Below 0x10 are the attestation's records.
pub mod tags {
    /// A sale, by id.
    pub const SALE: u8 = 0x20;
    /// A contribution, by attestation program and one-time key.
    pub const CONTRIBUTION: u8 = 0x21;
    /// A registered key image's one-time key, by attestation program and key image.
    pub const KEY_IMAGE: u8 = 0x22;
    /// An account's holding, by sale and account.
    pub const HOLDING: u8 = 0x23;
}

/// The small state kept with every message: on LEZ, the program's root.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct Globals {
    /// The next sale's id.
    pub next_sale: SaleId,
    /// The program's identity, which every sale's domain carries: on LEZ, its
    /// account.
    pub program_id: Hash,
    /// Clock units per second (1000 on LEZ).
    pub second: Time,
}

/// Every sale, as records that can be loaded in part ([`monero_lightclient::store`]).
///
/// Each operation takes a [`Context`], checks everything before changing
/// anything (a refused operation leaves the state as it was), and returns the
/// token [`Effect`]s the surrounding program must carry out in the same
/// transaction. Monero evidence is checked against the sale's attestation, a
/// [`ChainView`], and deadlines that wait for Monero evidence read its
/// [`Clock`] ([`Fundraise::set_clock`]).
#[derive(Clone, Debug)]
pub struct Fundraise {
    pub(crate) sales: Table<SaleId, Sale>,
    pub(crate) contributions: Table<(AccountId, Hash), Contribution>,
    pub(crate) key_images: Table<(AccountId, Hash), Hash>,
    pub(crate) holdings: Table<(SaleId, AccountId), Holding>,
    pub(crate) globals: Globals,
    pub(crate) clock: Option<Clock>,
    pub(crate) consulted: Cell<Option<AccountId>>,
}

macro_rules! each_table {
    ($self:ident, $m:ident $(, $arg:expr)*) => {{
        $self.sales.$m(tags::SALE $(, $arg)*);
        $self.contributions.$m(tags::CONTRIBUTION $(, $arg)*);
        $self.key_images.$m(tags::KEY_IMAGE $(, $arg)*);
        $self.holdings.$m(tags::HOLDING $(, $arg)*);
    }};
}

impl Partial for Fundraise {
    fn load(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), StoreError> {
        let (tag, k) = key.split_first().ok_or(StoreError::Malformed)?;
        match *tag {
            tags::SALE => self.sales.load_stored(k, value),
            tags::CONTRIBUTION => self.contributions.load_stored(k, value),
            tags::KEY_IMAGE => self.key_images.load_stored(k, value),
            tags::HOLDING => self.holdings.load_stored(k, value),
            _ => Err(StoreError::UnknownTag),
        }
    }

    fn misses(&self, out: &mut Misses) {
        each_table!(self, stored_misses, out);
    }

    fn make_strict(&mut self) {
        each_table!(self, make_strict);
    }

    fn changes(&self, out: &mut Vec<StoredChange>) {
        each_table!(self, stored_changes, out);
    }
}

impl Fundraise {
    /// No sales yet, on a clock of `second` units per second.
    pub fn new(second: Time) -> Self {
        Self::with_globals(Globals { next_sale: 1, program_id: [0; 32], second: second.max(1) }, false)
    }

    /// A state holding only `globals`, its records to be loaded.
    pub fn partial(globals: Globals) -> Self {
        Self::with_globals(globals, true)
    }

    fn with_globals(globals: Globals, partial: bool) -> Self {
        Fundraise {
            sales: table(partial),
            contributions: table(partial),
            key_images: table(partial),
            holdings: table(partial),
            globals,
            clock: None,
            consulted: Cell::new(None),
        }
    }

    /// The small state.
    pub fn globals(&self) -> &Globals {
        &self.globals
    }

    /// Name the program every sale's domain commits to: on LEZ, its account.
    /// Set once, before the first sale.
    pub fn set_program_id(&mut self, id: Hash) {
        self.globals.program_id = id;
    }

    /// Every record, as stored keys and values.
    pub fn records(&self, out: &mut Vec<StoredChange>) {
        each_table!(self, stored_records, out);
    }

    /// Forget which records changed: the next run's changes start here.
    pub fn settle(&mut self) {
        self.sales.settle();
        self.contributions.settle();
        self.key_images.settle();
        self.holdings.settle();
    }

    /// What an instruction may read of its sale's attestation besides
    /// evidence: its tip and stalls. Deadlines that wait for Monero evidence
    /// are refused without it.
    pub fn set_clock(&mut self, clock: Option<Clock>) {
        self.clock = clock;
    }

    /// The attestation program this run relied on, if any: the one whose
    /// state the program must check.
    pub fn consulted(&self) -> Option<AccountId> {
        self.consulted.get()
    }

    /// A sale.
    pub fn sale(&self, id: SaleId) -> Option<&Sale> {
        self.sales.get(&id)
    }

    /// The contribution of the output `one_time_key`, counted under the
    /// attestation program `attestation`.
    pub fn contribution(&self, attestation: &AccountId, one_time_key: &Hash) -> Option<&Contribution> {
        self.contributions.get(&(*attestation, *one_time_key))
    }

    /// The one-time key of the output whose key image is `key_image`, if a
    /// sale on the attestation program `attestation` registered it.
    pub fn registered_key_image(&self, attestation: &AccountId, key_image: &Hash) -> Option<&Hash> {
        self.key_images.get(&(*attestation, *key_image))
    }

    /// `account`'s holding in sale `sale`.
    pub fn holding(&self, sale: SaleId, account: &AccountId) -> Option<&Holding> {
        self.holdings.get(&(sale, *account))
    }

    /// The tokens `account` gets from sale `sale` once it closes, at the
    /// total registered so far: `pool × amount / total`, rounded down.
    pub fn share(&self, sale: SaleId, account: &AccountId) -> Option<Amount> {
        let s = self.sale(sale)?;
        let h = self.holding(sale, account)?;
        mul_div(s.terms.pool, h.amount, s.total, false)
    }

    // ---------------------------------------------------------------- open

    /// Open a sale with `terms`, reading Monero from the attestation `choice`
    /// names, whose state is `chain`. The caller is the seller: it locks the
    /// pool and the bond.
    ///
    /// The attestation's tip must still be below the window's start; the
    /// registration deadline must leave time for the window to be mined and
    /// confirmed at the target block time; and every deadline, plus about two
    /// days, must fall within the attestation's memory of blocks, so that a
    /// payment or an early spend can still be proven until the bond goes back.
    pub fn open_sale(
        &mut self,
        ctx: &Context,
        chain: &impl ChainView,
        choice: AttestationChoice,
        terms: Terms,
    ) -> Result<Outcome<SaleId>, Error> {
        let source = ChainSource::of(&choice, chain, self.globals.second)?;
        if source.pow == PowMode::Unchecked && !cfg!(feature = "devnet") {
            return Err(Error::UncheckedPow);
        }
        terms.address.decode().map_err(|_| Error::InvalidAddress)?;
        let t = &terms;
        if t.start_height > t.end_height
            || t.min_confirmations == 0
            || t.min_contribution == 0
            || t.pool == 0
            || t.bond == 0
            || t.reporter_reward_bps > 10_000
            || t.key_image_period == 0
            || t.report_period == 0
            || t.max_chain_lag == 0
        {
            return Err(Error::InvalidTerms);
        }
        if t.min_confirmations >= source.max_fork_depth {
            return Err(Error::ConfirmationsPastForkDepth);
        }
        let clock = self.clock_for(&source)?;
        if clock.tip_height >= t.start_height {
            return Err(Error::WindowStarted);
        }
        let blocks = t.end_height - clock.tip_height + t.min_confirmations;
        let mined = ctx.now.saturating_add(blocks.saturating_mul(source.block_time));
        if t.registration_deadline <= mined {
            return Err(Error::RegistrationTooEarly);
        }
        let release = t
            .registration_deadline
            .saturating_add(t.key_image_period)
            .saturating_add(t.report_period)
            .saturating_add(EVIDENCE_MARGIN_BLOCKS.saturating_mul(source.block_time));
        if release - ctx.now > source.retention_time() {
            return Err(Error::PeriodsOutlastEvidence);
        }

        let id = self.globals.next_sale;
        let next = id.checked_add(1).ok_or(Error::Overflow)?;
        let domain = sale_domain(&self.globals.program_id, &source, id);
        self.globals.next_sale = next;
        self.sales.insert(
            id,
            Sale {
                id,
                seller: ctx.caller,
                terms,
                source,
                domain,
                opened_at: ctx.now,
                total: 0,
                contributions: 0,
                awaiting_key_images: 0,
                last_key_image_deadline: 0,
                closed: false,
                paid_out: 0,
                bond: BondStatus::Locked,
            },
        );
        let effects = vec![
            Effect::Lock { sale: id, token: terms.token, from: ctx.caller, amount: terms.pool },
            Effect::Lock { sale: id, token: terms.bond_token, from: ctx.caller, amount: terms.bond },
        ];
        Ok(Outcome { value: id, effects })
    }

    // ---------------------------------------------------------- contribute

    /// Register a payment to the sale address, crediting `account` (anyone
    /// may send it; only the payer can make the proof, which names the
    /// account: [`contribution_message`]).
    ///
    /// The transaction must be in a main-chain block between the window's
    /// heights with the confirmations the terms ask; the output must pay the
    /// sale address at least the minimum and must not have been counted
    /// before, by this sale or another on the same attestation. Registration
    /// closes at the deadline `R`, pushed back while the attestation stalls.
    /// The seller then owes the output's key image within the key image
    /// period.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        ctx: &Context,
        sale: SaleId,
        chain: &impl ChainView,
        account: AccountId,
        tx: &TxEvidence,
        inclusion: &InclusionProof,
        output: &OutputProof,
    ) -> Result<Outcome<Piconero>, Error> {
        let s = self.sale_ref(sale)?;
        self.check_registration_open(ctx, s)?;
        let (parsed, at) = self.confirmed_tx(chain, s, tx, inclusion)?;
        if at.height < s.terms.start_height || at.height > s.terms.end_height {
            return Err(Error::OutsideWindow);
        }
        let message = contribution_message(&s.domain, &account);
        let paid = verify_payment_to_checked(&parsed, output, &s.terms.address, &message)?;
        if paid.amount < s.terms.min_contribution {
            return Err(Error::BelowMinimum);
        }
        let key = (s.source.program, paid.one_time_key);
        if self.contributions.contains_key(&key) {
            return Err(Error::AlreadyRegistered);
        }
        let deadline = ctx.now.saturating_add(s.terms.key_image_period);
        let total = s.total.checked_add(u128::from(paid.amount)).ok_or(Error::Overflow)?;
        let mut holding = self.holdings.get(&(sale, account)).copied().unwrap_or_default();
        holding.amount = holding.amount.checked_add(u128::from(paid.amount)).ok_or(Error::Overflow)?;

        let s = self.sales.get_mut(&sale).expect("checked");
        s.total = total;
        s.contributions += 1;
        s.awaiting_key_images += 1;
        s.last_key_image_deadline = s.last_key_image_deadline.max(deadline);
        self.holdings.insert((sale, account), holding);
        self.contributions.insert(
            key,
            Contribution {
                sale,
                account,
                tx_hash: parsed.hash,
                index: paid.index,
                height: at.height,
                amount: paid.amount,
                registered_at: ctx.now,
                key_image_deadline: deadline,
                key_image: None,
            },
        );
        Ok(done(paid.amount))
    }

    /// Register the key image of a registered output, before its deadline
    /// (anyone may send it; only the seller can make the proof). From then
    /// on, a spend of the output in a block up to the window's end can be
    /// proven ([`Fundraise::report_spend`]), whenever it happened.
    pub fn register_key_image(
        &mut self,
        ctx: &Context,
        sale: SaleId,
        one_time_key: &Hash,
        key_image: &Hash,
        proof: &KeyImageProof,
    ) -> Result<Outcome<()>, Error> {
        let s = self.sale_ref(sale)?;
        let program = s.source.program;
        let c = self.contribution_of(s, one_time_key)?;
        if c.key_image.is_some() {
            return Err(Error::KeyImageAlreadyRegistered);
        }
        if ctx.now > c.key_image_deadline {
            return Err(Error::KeyImageLate);
        }
        if self.key_images.contains_key(&(program, *key_image)) {
            return Err(Error::KeyImageAlreadyRegistered);
        }
        proof.verify(one_time_key, key_image)?;

        self.sales.get_mut(&sale).expect("checked").awaiting_key_images -= 1;
        self.contributions.get_mut(&(program, *one_time_key)).expect("checked").key_image = Some(*key_image);
        self.key_images.insert((program, *key_image), *one_time_key);
        Ok(done(()))
    }

    // --------------------------------------------------------- violations

    /// Report a confirmed transaction, in a block at or below the window's
    /// end, that spends an output whose key image the sale registered
    /// (anyone may). The bond is burned, less the reporter's reward, which
    /// goes to the caller. Returns the reward.
    pub fn report_spend(
        &mut self,
        ctx: &Context,
        sale: SaleId,
        chain: &impl ChainView,
        tx: &TxEvidence,
        inclusion: &InclusionProof,
    ) -> Result<Outcome<Amount>, Error> {
        let s = self.sale_ref(sale)?;
        check_bond_locked(s)?;
        let (parsed, at) = self.confirmed_tx(chain, s, tx, inclusion)?;
        if at.height > s.terms.end_height {
            return Err(Error::SpentAfterWindow);
        }
        let program = s.source.program;
        let key_image = parsed
            .key_images
            .iter()
            .find(|ki| {
                self.key_images
                    .get(&(program, **ki))
                    .and_then(|otk| self.contributions.get(&(program, *otk)))
                    .is_some_and(|c| c.sale == sale)
            })
            .copied()
            .ok_or(Error::NoRegisteredInputs)?;
        Ok(self.burn(ctx, sale, Violation::EarlySpend { tx_hash: parsed.hash, key_image }))
    }

    /// The key image of the registered output `one_time_key` was not
    /// registered by its deadline (anyone may call): the bond is burned, less
    /// the reporter's reward, which goes to the caller. Returns the reward.
    pub fn missed_key_image(
        &mut self,
        ctx: &Context,
        sale: SaleId,
        one_time_key: &Hash,
    ) -> Result<Outcome<Amount>, Error> {
        let s = self.sale_ref(sale)?;
        check_bond_locked(s)?;
        let c = self.contribution_of(s, one_time_key)?;
        if c.key_image.is_some() {
            return Err(Error::KeyImageRegistered);
        }
        if ctx.now <= c.key_image_deadline {
            return Err(Error::DeadlineNotPassed);
        }
        Ok(self.burn(ctx, sale, Violation::MissedKeyImage { one_time_key: *one_time_key }))
    }

    /// Burn the bond of `sale`, checked to be locked, for `violation`
    /// reported by the caller.
    fn burn(&mut self, ctx: &Context, sale: SaleId, violation: Violation) -> Outcome<Amount> {
        let s = self.sales.get_mut(&sale).expect("checked");
        let (bond, token) = (s.terms.bond, s.terms.bond_token);
        let reward = mul_div(bond, u128::from(s.terms.reporter_reward_bps), 10_000, false).expect("bps at most 10000");
        s.bond = BondStatus::Burned { violation, reporter: ctx.caller, reward };
        let mut effects = Vec::new();
        if reward > 0 {
            effects.push(Effect::Pay { sale, token, to: ctx.caller, amount: reward });
        }
        if bond > reward {
            effects.push(Effect::Burn { sale, token, amount: bond - reward });
        }
        Outcome { value: reward, effects }
    }

    // -------------------------------------------------------------- close

    /// Close registration once `R` has passed (anyone may), fixing the
    /// total. Claims and the bond's release close it too. Returns the total.
    pub fn close(&mut self, ctx: &Context, sale: SaleId) -> Result<Outcome<u128>, Error> {
        let s = self.sale_ref(sale)?;
        if s.closed {
            return Err(Error::RegistrationClosed);
        }
        self.check_deadline(ctx, s, s.terms.registration_deadline)?;
        let s = self.sales.get_mut(&sale).expect("checked");
        s.closed = true;
        Ok(done(s.total))
    }

    /// Claim the caller's share of the pool: `pool × amount / total`,
    /// rounded down. Closes registration if it is still open and `R` has
    /// passed. Returns the tokens paid.
    pub fn claim(&mut self, ctx: &Context, sale: SaleId) -> Result<Outcome<Amount>, Error> {
        let s = self.sale_ref(sale)?;
        let h = self.holdings.get(&(sale, ctx.caller)).copied().ok_or(Error::NothingToClaim)?;
        if h.amount == 0 {
            return Err(Error::NothingToClaim);
        }
        if h.claimed.is_some() {
            return Err(Error::AlreadyClaimed);
        }
        self.check_closing(ctx, s)?;
        let share = mul_div(s.terms.pool, h.amount, s.total, false).ok_or(Error::Overflow)?;
        let paid_out = s.paid_out.checked_add(share).ok_or(Error::Overflow)?;
        let token = s.terms.token;

        let s = self.sales.get_mut(&sale).expect("checked");
        s.closed = true;
        s.paid_out = paid_out;
        self.holdings.insert((sale, ctx.caller), Holding { claimed: Some(share), ..h });
        let effects = if share > 0 { vec![Effect::Pay { sale, token, to: ctx.caller, amount: share }] } else { vec![] };
        Ok(Outcome { value: share, effects })
    }

    /// Return the bond to the seller (anyone may call) once registration has
    /// closed, every registered output's key image is registered, and the
    /// report period has passed since the last key image deadline (pushed
    /// back while the attestation stalls, as watchers need it to report).
    /// Returns the bond.
    pub fn release_bond(&mut self, ctx: &Context, sale: SaleId) -> Result<Outcome<Amount>, Error> {
        let s = self.sale_ref(sale)?;
        check_bond_locked(s)?;
        self.check_closing(ctx, s)?;
        if s.awaiting_key_images > 0 {
            return Err(Error::KeyImagesPending);
        }
        self.check_deadline(ctx, s, s.release_time())?;
        let (seller, token, bond) = (s.seller, s.terms.bond_token, s.terms.bond);
        let s = self.sales.get_mut(&sale).expect("checked");
        s.closed = true;
        s.bond = BondStatus::Released;
        Ok(Outcome { value: bond, effects: vec![Effect::Pay { sale, token, to: seller, amount: bond }] })
    }

    /// Return the pool to the seller (anyone may call) if registration closed
    /// with no contribution. Returns the pool.
    pub fn reclaim_pool(&mut self, ctx: &Context, sale: SaleId) -> Result<Outcome<Amount>, Error> {
        let s = self.sale_ref(sale)?;
        if s.total > 0 {
            return Err(Error::PoolSold);
        }
        if s.paid_out > 0 {
            return Err(Error::PoolReclaimed);
        }
        self.check_closing(ctx, s)?;
        let (seller, token, pool) = (s.seller, s.terms.token, s.terms.pool);
        let s = self.sales.get_mut(&sale).expect("checked");
        s.closed = true;
        s.paid_out = pool;
        Ok(Outcome { value: pool, effects: vec![Effect::Pay { sale, token, to: seller, amount: pool }] })
    }

    // ------------------------------------------------------------ helpers

    pub(crate) fn sale_ref(&self, id: SaleId) -> Result<&Sale, Error> {
        self.sales.get(&id).ok_or(Error::UnknownSale)
    }

    fn contribution_of(&self, s: &Sale, one_time_key: &Hash) -> Result<&Contribution, Error> {
        self.contributions
            .get(&(s.source.program, *one_time_key))
            .filter(|c| c.sale == s.id)
            .ok_or(Error::UnknownContribution)
    }

    /// Note that this run relies on the attestation program `program`: one only.
    fn consult(&self, program: AccountId) -> Result<(), Error> {
        match self.consulted.get() {
            Some(p) if p != program => Err(Error::WrongAttestation),
            _ => {
                self.consulted.set(Some(program));
                Ok(())
            }
        }
    }

    /// The clock of `source`'s attestation, which must be at hand.
    fn clock_for(&self, source: &ChainSource) -> Result<&Clock, Error> {
        let clock = self.clock.as_ref().ok_or(Error::AttestationMissing)?;
        if clock.config != source.config {
            return Err(Error::WrongAttestation);
        }
        self.consult(source.program)?;
        Ok(clock)
    }

    /// Check `chain` is the attestation `s` reads.
    fn check_source(&self, s: &Sale, chain: &impl ChainView) -> Result<(), Error> {
        if chain.attestation() != s.source.config {
            return Err(Error::WrongAttestation);
        }
        if chain.network() != s.source.network {
            return Err(Error::WrongNetwork);
        }
        self.consult(s.source.program)
    }

    /// Parse `tx` and check it is in the main chain of `s`'s attestation with
    /// the confirmations its terms ask.
    fn confirmed_tx(
        &self,
        chain: &impl ChainView,
        s: &Sale,
        tx: &TxEvidence,
        inclusion: &InclusionProof,
    ) -> Result<(Tx, Inclusion), Error> {
        self.check_source(s, chain)?;
        let parsed = tx.parse()?;
        let at = chain.verify_inclusion(&parsed.hash, inclusion)?;
        if at.confirmations < s.terms.min_confirmations {
            return Err(Error::NotEnoughConfirmations);
        }
        Ok((parsed, at))
    }

    /// Refuse unless `deadline`, one that waits for Monero evidence about
    /// `s`, has passed. While the attestation trails the clock by more than
    /// `max_chain_lag`, nobody could show that evidence, so no such deadline
    /// is enforced; once it catches up, each is pushed back to at least
    /// `stall_grace` after that moment.
    pub(crate) fn check_deadline(&self, ctx: &Context, s: &Sale, deadline: Time) -> Result<(), Error> {
        let clock = self.clock_for(&s.source)?;
        if ctx.now.saturating_sub(clock.tip) > s.terms.max_chain_lag {
            return Err(Error::ChainBehind);
        }
        let resumed = clock.stalls.caught_up_since(s.terms.max_chain_lag);
        let deadline = deadline.max(resumed.saturating_add(s.terms.stall_grace));
        if ctx.now <= deadline {
            return Err(Error::DeadlineNotPassed);
        }
        Ok(())
    }

    /// Refuse unless `s` takes registrations: it has not closed, and `R`, as
    /// stalls push it back, has not passed.
    fn check_registration_open(&self, ctx: &Context, s: &Sale) -> Result<(), Error> {
        if s.closed {
            return Err(Error::RegistrationClosed);
        }
        if ctx.now <= s.terms.registration_deadline {
            return Ok(());
        }
        match self.check_deadline(ctx, s, s.terms.registration_deadline) {
            Ok(()) => Err(Error::RegistrationClosed),
            Err(Error::DeadlineNotPassed | Error::ChainBehind) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Refuse unless `s` has closed or may close now.
    fn check_closing(&self, ctx: &Context, s: &Sale) -> Result<(), Error> {
        if s.closed {
            return Ok(());
        }
        match self.check_deadline(ctx, s, s.terms.registration_deadline) {
            Err(Error::DeadlineNotPassed) => Err(Error::NotClosed),
            r => r,
        }
    }
}

fn check_bond_locked(s: &Sale) -> Result<(), Error> {
    match s.bond {
        BondStatus::Locked => Ok(()),
        BondStatus::Burned { .. } => Err(Error::BondBurned),
        BondStatus::Released => Err(Error::BondReleased),
    }
}

fn table<K: Ord + Clone + core::fmt::Debug, V: Clone + PartialEq>(partial: bool) -> Table<K, V> {
    if partial {
        Table::partial()
    } else {
        Table::new()
    }
}

fn done<T>(value: T) -> Outcome<T> {
    Outcome { value, effects: Vec::new() }
}
