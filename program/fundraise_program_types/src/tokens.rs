//! The sale's [`Effect`]s as messages to LEZ's token program, and the
//! accounts they touch: the one place effects take hold.
//!
//! The token and ATA programs are those of `lez-programs` at
//! [`LEZ_PROGRAMS_REV`] (branch `refactor/lez-v0.4.x`, LEZ v0.4.1), as zXMR's
//! program calls them; their messages are mirrored here
//! ([`TokenMessage`], [`AtaMessage`]) so that this crate needs no LEZ
//! dependency. zXMR's `zxmr_program_core` tests that the mirrors encode as
//! `token_core` and `ata_core` do.
//!
//! # Accounts
//!
//! * Each sale keeps what it holds (its pool and its bond) in an escrow
//!   holding per token, a PDA of this program ([`escrow`], seed
//!   [`escrow_seed`]), which pays out and burns on the program's seed alone.
//!   A sale pays only from its own escrows.
//! * A user holds tokens in their associated holdings
//!   ([`TokenPrograms::ata_holding`]). To take tokens from the seller (the
//!   pool and the bond), the program asks the seller's ATA actor to
//!   transfer, lending it the grant the seller gave by signing with
//!   `(seller, ATA program)` marked as a signer. Before it credits anyone,
//!   the program creates their holding if it is missing (the ATA's `Create`
//!   is open to anyone and keeps an existing holding).
//!
//! Every account the calls reach must be declared by the transaction
//! ([`TokenPlan::actors`]); a client finds them by dry-running the message
//! for its effects.

use alloc::{collections::BTreeMap, string::String, vec::Vec};

use borsh::{BorshDeserialize, BorshSerialize};
use fundraise_core::{Effect, SaleId};
use sha2::{Digest, Sha256};

use crate::{pda, AccountId};

/// The `lez-programs` commit whose token and ATA programs this program calls.
pub const LEZ_PROGRAMS_REV: &str = "73b901efa04129614f659b60445b2a787d6b6e6a";

/// The program accounts of the token and ATA programs a deployment uses,
/// fixed at `Initialize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct TokenPrograms {
    /// The token program.
    pub token: AccountId,
    /// The associated-holding (ATA) program.
    pub ata: AccountId,
}

/// `token_core::Message`, up to the last variant this program sends: the
/// borsh tag is the variant's index.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum TokenMessage {
    /// Create a token (not sent by this program; here for the tags).
    NewDefinition {
        /// Its name.
        name: String,
        /// The supply.
        total_supply: u128,
        /// Who may mint.
        mint_authority: Option<AccountId>,
        /// The first holding.
        holding: AccountId,
    },
    /// Make the receiving (authorized) account a holding of `definition`;
    /// keeps an existing one.
    InitializeHolding {
        /// The token.
        definition: AccountId,
    },
    /// Move `amount` from the receiving (authorized) holding to `to`.
    Transfer {
        /// The recipient holding.
        to: AccountId,
        /// The amount.
        amount: u128,
    },
    /// Destroy `amount` from the receiving (authorized) holding.
    Burn {
        /// The amount.
        amount: u128,
    },
}

/// `ata_core::Message`, up to the last variant this program sends.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum AtaMessage {
    /// Create `owner`'s holding of `definition` if missing (anyone may).
    Create {
        /// The token program.
        token_program_id: AccountId,
        /// The holder.
        owner: AccountId,
        /// The token.
        definition: AccountId,
    },
    /// Move `amount` from the receiving owner's holding (the owner's ATA
    /// actor must be authorized) to the holding `to`.
    Transfer {
        /// The token program.
        token_program_id: AccountId,
        /// The token.
        definition: AccountId,
        /// The recipient holding.
        to: AccountId,
        /// The amount.
        amount: u128,
    },
}

/// An actor: an account under a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActorId {
    /// The account.
    pub account: AccountId,
    /// The program.
    pub program: AccountId,
}

/// A synchronous message from the root to another program's actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// The receiver.
    pub to: ActorId,
    /// The message, borsh.
    pub message: Vec<u8>,
    /// A seed of this program that authorizes (and admits) the receiver.
    pub seed: Option<[u8; 32]>,
    /// A grant the root holds (from a signature) and lends to the receiver.
    pub grant: Option<ActorId>,
}

/// An actor a transaction must declare, and whether it is marked as a
/// signer (its account signs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declared {
    /// The actor.
    pub actor: ActorId,
    /// Marked `Authority::Signer`.
    pub signer: bool,
}

/// The calls a message makes to the token programs, and the actors they
/// reach.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenPlan {
    /// The calls, in order.
    pub calls: Vec<Call>,
    actors: BTreeMap<ActorId, bool>,
}

impl TokenPlan {
    /// Every actor the calls reach, to declare, in a fixed order.
    pub fn actors(&self) -> Vec<Declared> {
        self.actors.iter().map(|(actor, signer)| Declared { actor: *actor, signer: *signer }).collect()
    }

    fn declare(&mut self, account: AccountId, program: AccountId, signer: bool) {
        *self.actors.entry(ActorId { account, program }).or_default() |= signer;
    }

    fn call(&mut self, to: ActorId, message: &impl BorshSerialize, seed: Option<[u8; 32]>, grant: Option<ActorId>) {
        let message = borsh::to_vec(message).expect("borsh encodes");
        self.declare(to.account, to.program, grant == Some(to));
        if let Some(g) = grant {
            self.declare(g.account, g.program, true);
        }
        self.calls.push(Call { to, message, seed, grant });
    }
}

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// The seed of `sale`'s escrow of `token`: `SHA-256("xmr-fundraise/escrow" ‖
/// sale as u64 LE ‖ token)`.
pub fn escrow_seed(sale: SaleId, token: &AccountId) -> [u8; 32] {
    hash(&[b"xmr-fundraise/escrow", &sale.to_le_bytes(), token])
}

/// `sale`'s escrow holding of `token`: a PDA of the program at
/// `program_account`.
pub fn escrow(program_account: &AccountId, sale: SaleId, token: &AccountId) -> AccountId {
    pda(program_account, &escrow_seed(sale, token))
}

/// The ATA program's seed of `owner`'s holding of `definition`:
/// `SHA-256(token program ‖ owner ‖ definition)` (`ata_core::compute_ata_seed`).
pub fn ata_seed(token_program: &AccountId, owner: &AccountId, definition: &AccountId) -> [u8; 32] {
    hash(&[token_program, owner, definition])
}

impl TokenPrograms {
    /// `owner`'s associated holding of `definition`.
    pub fn ata_holding(&self, owner: &AccountId, definition: &AccountId) -> AccountId {
        pda(&self.ata, &ata_seed(&self.token, owner, definition))
    }

    fn token_actor(&self, account: AccountId) -> ActorId {
        ActorId { account, program: self.token }
    }

    fn ata_actor(&self, owner: AccountId) -> ActorId {
        ActorId { account: owner, program: self.ata }
    }

    /// The calls carrying out `effects`, in order, for the program at
    /// `program_account`.
    pub fn effects(&self, program_account: &AccountId, effects: &[Effect]) -> TokenPlan {
        let mut plan = TokenPlan::default();
        for e in effects {
            self.effect(program_account, e, &mut plan);
        }
        plan
    }

    fn effect(&self, program: &AccountId, effect: &Effect, plan: &mut TokenPlan) {
        let t = self.token;
        match *effect {
            Effect::Lock { sale, token, from, amount } => {
                // Pins the escrow into the transaction (and creates it the
                // first time), so the transfer's credit lands at once.
                let escrow = escrow(program, sale, &token);
                let init = TokenMessage::InitializeHolding { definition: token };
                plan.call(self.token_actor(escrow), &init, Some(escrow_seed(sale, &token)), None);
                plan.declare(token, t, false);
                let owner = self.ata_actor(from);
                let transfer = AtaMessage::Transfer { token_program_id: t, definition: token, to: escrow, amount };
                plan.call(owner, &transfer, None, Some(owner));
                plan.declare(self.ata_holding(&from, &token), t, false);
            }
            Effect::Pay { sale, token, to, amount } => {
                let holding = self.credit(plan, to, token);
                let transfer = TokenMessage::Transfer { to: holding, amount };
                let escrow = escrow(program, sale, &token);
                plan.call(self.token_actor(escrow), &transfer, Some(escrow_seed(sale, &token)), None);
            }
            Effect::Burn { sale, token, amount } => {
                let escrow = escrow(program, sale, &token);
                plan.call(
                    self.token_actor(escrow),
                    &TokenMessage::Burn { amount },
                    Some(escrow_seed(sale, &token)),
                    None,
                );
                plan.declare(token, t, false);
            }
        }
    }

    /// Create `owner`'s holding of `definition` if missing: the holding a
    /// credit goes to.
    fn credit(&self, plan: &mut TokenPlan, owner: AccountId, definition: AccountId) -> AccountId {
        let create = AtaMessage::Create { token_program_id: self.token, owner, definition };
        plan.call(self.ata_actor(owner), &create, None, None);
        let holding = self.ata_holding(&owner, &definition);
        plan.declare(holding, self.token, false);
        plan.declare(definition, self.token, false);
        holding
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const TOKENS: TokenPrograms = TokenPrograms { token: [1; 32], ata: [2; 32] };

    #[test]
    fn a_lock_lends_the_sellers_grant_and_declares_it_signing() {
        let program = [3; 32];
        let plan = TOKENS.effects(&program, &[Effect::Lock { sale: 1, token: [4; 32], from: [5; 32], amount: 7 }]);
        assert_eq!(plan.calls.len(), 2);
        let owner = ActorId { account: [5; 32], program: [2; 32] };
        assert_eq!(plan.calls[1].grant, Some(owner));
        let signers: Vec<_> = plan.actors().into_iter().filter(|d| d.signer).map(|d| d.actor).collect();
        assert_eq!(signers, vec![owner]);
    }

    #[test]
    fn payouts_and_burns_leave_the_sales_own_escrow_on_its_seed() {
        let program = [3; 32];
        let token = [4; 32];
        let plan = TOKENS.effects(
            &program,
            &[Effect::Pay { sale: 2, token, to: [6; 32], amount: 5 }, Effect::Burn { sale: 2, token, amount: 9 }],
        );
        let from_escrow: Vec<_> = plan.calls.iter().filter(|c| c.seed.is_some()).collect();
        assert_eq!(from_escrow.len(), 2);
        for c in from_escrow {
            assert_eq!(c.to.account, escrow(&program, 2, &token));
            assert_eq!(c.seed, Some(escrow_seed(2, &token)));
            assert_eq!(c.grant, None);
        }
        assert_ne!(escrow(&program, 2, &token), escrow(&program, 3, &token));
        assert_eq!(plan.calls[2].message, borsh::to_vec(&TokenMessage::Burn { amount: 9 }).unwrap());
        assert!(plan.actors().iter().all(|d| !d.signer));
    }
}
