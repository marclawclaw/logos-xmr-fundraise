//! A LEZ token sale that takes XMR directly, as a deterministic state machine.
//!
//! Buyers pay XMR to the seller's Monero address in a window of Monero heights
//! `A..=B`, register each payment with a payment proof built from the
//! transaction key (whose message names the sale and the LEZ account to
//! credit), and after the registration deadline `R` claim
//! `pool × amount / total` of the token pool. There is no cap and no refund.
//!
//! The seller could buy from itself and recycle the same XMR many times over
//! in the window. So it locks a bond in a stable LEZ asset, must register the
//! key image of every registered output before a deadline, and must not spend
//! a registered output in a block up to `B`. A proven early spend
//! ([`Fundraise::report_spend`]) or a missed key image
//! ([`Fundraise::missed_key_image`]) burns the bond, less a reward to the
//! reporter; otherwise the bond goes back after the report period
//! ([`Fundraise::release_bond`]). The design is in the repository's README.
//!
//! [`Fundraise`] holds every sale. Each operation takes a [`Context`] (caller
//! and time), checks everything before changing anything, and returns the
//! token [`Effect`]s (lock, pay, burn) the surrounding program must carry
//! out in the same transaction. Monero evidence is checked with
//! [`monero_lightclient`] against the sale's attestation. [`Program`] runs an
//! [`Instruction`] on it, the program's ABI.
//!
//! The flow:
//!
//! * [`Fundraise::open_sale`]: the seller fixes the terms and locks the pool
//!   and the bond, before the attestation reaches `A`.
//! * [`Fundraise::register`]: anyone registers a payment, crediting the
//!   account its proof names.
//! * [`Fundraise::register_key_image`]: the seller's proof of each registered
//!   output's key image, before its deadline.
//! * [`Fundraise::report_spend`], [`Fundraise::missed_key_image`]: anyone
//!   reports a violation, burning the bond for a reward.
//! * [`Fundraise::close`], [`Fundraise::claim`]: after `R` (pushed back while
//!   the attestation stalls), the total is fixed and each account claims.
//! * [`Fundraise::release_bond`], [`Fundraise::reclaim_pool`]: the seller
//!   gets the bond back, and the pool if nobody contributed.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(missing_docs)]

extern crate alloc;

mod amount;
mod error;
pub mod instruction;
mod sale;
mod types;

pub use error::Error;
pub use instruction::{Instruction, Program, ProgramHead, Returned};
pub use monero_lightclient as monero;
pub use monero_lightclient::keys::Address;
pub use sale::{tags, Fundraise, Globals, EVIDENCE_MARGIN_BLOCKS};
pub use types::*;
