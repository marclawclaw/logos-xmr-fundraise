use alloc::vec::Vec;

use borsh::{BorshDeserialize, BorshSerialize};
use monero_lightclient::{
    attestation::{PowMode, StallHistory},
    chain::ChainView,
    keys::{Address, Network},
    Hash,
};
use serde::{Deserialize, Serialize};

/// A LEZ account: 32 bytes, encoded as LEZ's `AccountId` is.
pub type AccountId = [u8; 32];
/// A sale's identifier, allocated in order from 1.
pub type SaleId = u64;
/// An amount of XMR, in piconero.
pub type Piconero = u64;
/// An amount of a LEZ token.
pub type Amount = u128;
/// A time on the program's clock (LEZ milliseconds in the program; any unit
/// in tests, as long as [`crate::Program::new`] is told how many make a
/// second).
pub type Time = u64;

/// The caller and the time of an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    /// The calling account.
    pub caller: AccountId,
    /// The current time.
    pub now: Time,
}

/// A token movement the surrounding program must perform, in the same
/// transaction, for the sale `sale`. Each sale's tokens are held apart.
#[allow(missing_docs)] // The variants say what their fields are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub enum Effect {
    /// Take `amount` of `token` from `from` (the caller) into the sale's holding.
    Lock {
        sale: SaleId,
        token: AccountId,
        from: AccountId,
        #[serde(with = "crate::amount")]
        amount: Amount,
    },
    /// Pay `amount` of `token` from the sale's holding to `to`.
    Pay {
        sale: SaleId,
        token: AccountId,
        to: AccountId,
        #[serde(with = "crate::amount")]
        amount: Amount,
    },
    /// Destroy `amount` of `token` from the sale's holding: nobody gets it.
    Burn {
        sale: SaleId,
        token: AccountId,
        #[serde(with = "crate::amount")]
        amount: Amount,
    },
}

/// What an operation returned, and the token effects to carry out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome<T> {
    /// The operation's result.
    pub value: T,
    /// The token movements, in order.
    pub effects: Vec<Effect>,
}

/// The attestation program a sale reads Monero from, as the seller names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct AttestationChoice {
    /// The attestation program's account: on LEZ, where its state is read.
    pub program: AccountId,
    /// The hash of the config the seller checked
    /// ([`monero_lightclient::attestation::AttestationConfig::hash`]): the sale opens
    /// only if the program's config has this hash.
    pub config: Hash,
    /// The image id of the attestation program's code, as the seller checked
    /// it. Recorded for buyers to check: a program cannot read another's
    /// image id.
    pub image_id: Hash,
}

/// The source of Monero chain state a sale trusts, fixed when it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct ChainSource {
    /// The attestation program's account.
    pub program: AccountId,
    /// Its config's hash ([`ChainView::attestation`]).
    pub config: Hash,
    /// Its code's image id, as declared.
    pub image_id: Hash,
    /// The Monero network it follows: the sale address's.
    pub network: Network,
    /// How deep a reorganisation it follows.
    pub max_fork_depth: u64,
    /// Main-chain blocks below its tip whose transactions it can still place.
    pub retention: u64,
    /// One Monero block's target time (two minutes), in clock units.
    pub block_time: Time,
    /// How it checks proofs of work.
    pub pow: PowMode,
}

impl ChainSource {
    /// The source `choice` names, whose state is `chain`, on a clock of
    /// `second` units per second. The config must be the one chosen.
    pub fn of(choice: &AttestationChoice, chain: &impl ChainView, second: Time) -> Result<Self, crate::Error> {
        if chain.attestation() != choice.config {
            return Err(crate::Error::WrongAttestation);
        }
        Ok(ChainSource {
            program: choice.program,
            config: choice.config,
            image_id: choice.image_id,
            network: chain.network(),
            max_fork_depth: chain.max_fork_depth(),
            retention: chain.retention(),
            block_time: (monero_lightclient::difficulty::TARGET_SECONDS as Time).saturating_mul(second),
            pow: chain.pow(),
        })
    }

    /// How long the source keeps evidence placeable, at the target block time.
    pub fn retention_time(&self) -> Time {
        self.retention.saturating_mul(self.block_time)
    }
}

/// What a sale reads of its attestation besides evidence: how far its chain
/// has come, and its stalls. [`crate::Program`] takes it from the
/// attestation's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clock {
    /// The attestation's config hash.
    pub config: Hash,
    /// Its tip's height.
    pub tip_height: u64,
    /// Its tip's timestamp, in clock units.
    pub tip: Time,
    /// Its stalls, in clock units.
    pub stalls: StallHistory,
}

/// A sale's terms, fixed when it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct Terms {
    /// The seller's Monero address: contributions are payments to it. A
    /// standard address or a subaddress, on the attestation's network.
    pub address: Address,
    /// `A`: the first Monero height whose payments count.
    pub start_height: u64,
    /// `B`: the last Monero height whose payments count, and the last at which
    /// a registered output may not be spent.
    pub end_height: u64,
    /// How deep a payment's block must be before it can be registered, and a
    /// spend's before it can be reported (the block itself counts as one).
    pub min_confirmations: u64,
    /// The smallest payment that can be registered. Every registered output
    /// is a key image the seller must register, so this keeps that work worth
    /// something to it.
    pub min_contribution: Piconero,
    /// `R`: no registration after this time, pushed back while the
    /// attestation stalls.
    pub registration_deadline: Time,
    /// How long the seller has, after a contribution is registered, to
    /// register its output's key image.
    pub key_image_period: Time,
    /// How long after the last key image deadline watchers have to report an
    /// early spend before the bond can go back to the seller.
    pub report_period: Time,
    /// How far the attestation's tip may trail the clock before deadlines
    /// that wait for Monero evidence are held.
    pub max_chain_lag: Time,
    /// After a stall longer than `max_chain_lag`, those deadlines are pushed
    /// back to at least this long after the attestation caught up.
    pub stall_grace: Time,
    /// The token on sale.
    pub token: AccountId,
    /// `P`: the tokens on sale, locked when the sale opens.
    #[serde(with = "crate::amount")]
    pub pool: Amount,
    /// The stable LEZ token the bond is in.
    pub bond_token: AccountId,
    /// The bond, locked when the sale opens.
    #[serde(with = "crate::amount")]
    pub bond: Amount,
    /// The share of a burned bond that goes to whoever reported the
    /// violation, in basis points.
    pub reporter_reward_bps: u32,
}

/// What became of a sale's bond.
#[allow(missing_docs)] // The variants say what their fields are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub enum BondStatus {
    /// Locked in the program.
    Locked,
    /// Burned for `violation`; `reward` of it went to `reporter`.
    Burned {
        violation: Violation,
        reporter: AccountId,
        #[serde(with = "crate::amount")]
        reward: Amount,
    },
    /// Back with the seller.
    Released,
}

/// A breach of the seller's duties that burns the bond.
#[allow(missing_docs)] // The variants say what their fields are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub enum Violation {
    /// Transaction `tx_hash` spent the registered output with `key_image` in a
    /// block at or below the window's end.
    EarlySpend { tx_hash: Hash, key_image: Hash },
    /// The key image of the output `one_time_key` was not registered in time.
    MissedKeyImage { one_time_key: Hash },
}

/// A sale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct Sale {
    /// Its identifier.
    pub id: SaleId,
    /// Who opened it: it locked the pool and the bond, and gets the bond back.
    pub seller: AccountId,
    /// Its terms.
    pub terms: Terms,
    /// Where it reads Monero from.
    pub source: ChainSource,
    /// What every contribution's payment proof commits to ([`sale_domain`]).
    pub domain: Hash,
    /// When it opened.
    pub opened_at: Time,
    /// `T`: the piconero registered so far.
    #[serde(with = "crate::amount")]
    pub total: u128,
    /// How many contributions were registered.
    pub contributions: u64,
    /// How many registered contributions still await their key image.
    pub awaiting_key_images: u64,
    /// The latest key image deadline of any contribution.
    pub last_key_image_deadline: Time,
    /// Registration has closed and `total` is final.
    pub closed: bool,
    /// The tokens of the pool paid out (claims, or the pool reclaimed).
    #[serde(with = "crate::amount")]
    pub paid_out: Amount,
    /// The bond.
    pub bond: BondStatus,
}

impl Sale {
    /// When the bond may go back to the seller, if nothing burned it: the
    /// report period after the later of `R` and the last key image deadline
    /// (pushed back by stalls, as `R` is).
    pub fn release_time(&self) -> Time {
        self.terms.registration_deadline.max(self.last_key_image_deadline).saturating_add(self.terms.report_period)
    }
}

/// A registered contribution: an output paid to the sale address. Keyed by
/// the attestation program and the output's one-time key, so no output
/// counts twice, in one sale or across sales reading the same attestation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct Contribution {
    /// The sale.
    pub sale: SaleId,
    /// The LEZ account credited.
    pub account: AccountId,
    /// The paying transaction.
    pub tx_hash: Hash,
    /// The output's index in it.
    pub index: u32,
    /// The height of its block.
    pub height: u64,
    /// The amount paid.
    pub amount: Piconero,
    /// When it was registered.
    pub registered_at: Time,
    /// When its key image is due.
    pub key_image_deadline: Time,
    /// Its key image, once the seller registered it.
    pub key_image: Option<Hash>,
}

/// An account's stake in a sale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct Holding {
    /// The piconero registered for it.
    #[serde(with = "crate::amount")]
    pub amount: u128,
    /// The tokens it claimed, once it has.
    #[serde(with = "crate::amount::option")]
    pub claimed: Option<Amount>,
}

/// What every payment proof for sale `sale` of the program `program` (on LEZ,
/// its account) reading `source` commits to: its network, attestation
/// program and config. A proof made for one sale, deployment, network or
/// attestation is good for no other.
pub fn sale_domain(program: &Hash, source: &ChainSource, sale: SaleId) -> Hash {
    let mut data = [0u8; 105];
    data[..32].copy_from_slice(program);
    data[32] = source.network as u8;
    data[33..65].copy_from_slice(&source.program);
    data[65..97].copy_from_slice(&source.config);
    data[97..].copy_from_slice(&sale.to_le_bytes());
    monero_lightclient::payment::message(b"logos-xmr-fundraise sale", &data)
}

/// What the payment proof of a contribution to the sale with domain `domain`,
/// credited to `account`, commits to. Only the payer can make the proof, and
/// it names the account, so whoever sees it cannot credit the payment to
/// anyone else.
pub fn contribution_message(domain: &Hash, account: &AccountId) -> Hash {
    let mut data = [0u8; 64];
    data[..32].copy_from_slice(domain);
    data[32..].copy_from_slice(account);
    monero_lightclient::payment::message(b"logos-xmr-fundraise contribution", &data)
}
