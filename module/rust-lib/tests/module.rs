//! The module against an in-memory LEZ that runs the sale program as its
//! guest would ([`common`]): every call, and the ways each is refused.

mod common;

use std::{cell::Cell, collections::BTreeSet};

use common::*;
use fundraise_core::{BondStatus, Error, Instruction, Returned, SaleId, Violation};
use monero_lightclient::{
    keys::Network,
    sim::{SimWallet, SIM_BLOCK_TIME},
};
use rand::{rngs::StdRng, SeedableRng};
use serde_json::Value;
use xmr_fundraise_module::{from_json, view, Fundraise, Lez, Result};

/// `r` failed as the program refuses `e`, and nothing reached LEZ.
#[track_caller]
fn refused<T: std::fmt::Debug>(w: &World, r: Result<T>, e: Error) {
    let sent = w.borrow().sent;
    assert_eq!(r.unwrap_err(), format!("refused: {e:?}"));
    assert_eq!(w.borrow().sent, sent);
}

#[track_caller]
fn fails_with<T: std::fmt::Debug>(r: Result<T>, part: &str) {
    let e = r.unwrap_err();
    assert!(e.contains(part), "{e:?} does not say {part:?}");
}

fn amount(r: Returned) -> u128 {
    match r {
        Returned::Amount(a) => a,
        other => panic!("{other:?}"),
    }
}

/// Into the window.
fn to_window(w: &World, sale: SaleId) {
    let start = buyer(w, ALICE).sale(sale).unwrap().terms.start_height;
    w.borrow_mut().mine_to(start);
}

/// A payment of `amount` to the sale, mined in the window and confirmed.
fn paid(w: &World, sale: SaleId, amount: u64) -> monero_lightclient::sim::SimTx {
    let s = buyer(w, ALICE).sale(sale).unwrap();
    if w.borrow().tip_height() + 1 < s.terms.start_height {
        to_window(w, sale);
    }
    let tx = w.borrow_mut().pay(amount);
    w.borrow_mut().mine(s.terms.min_confirmations);
    tx
}

/// Register `tx` for `who`, sent by `who`.
fn register(w: &World, sale: SaleId, tx: &monero_lightclient::sim::SimTx, who: [u8; 32]) -> u128 {
    let b = buyer(w, who);
    let ixs = b.register(sale, &txid(tx), None, None).unwrap();
    b.submit_all(&ixs).unwrap().into_iter().map(amount).sum()
}

/// Past `R`, the chain current.
fn past_registration(w: &World, sale: SaleId) {
    let s = buyer(w, ALICE).sale(sale).unwrap();
    let mut sim = w.borrow_mut();
    let target = s.terms.end_height + s.terms.min_confirmations;
    while sim.tip_height() < target {
        sim.mine(1);
    }
    sim.mine_past(s.terms.registration_deadline);
}

// ------------------------------------------------------------------ reads

#[test]
fn reads_need_an_initialized_program_and_a_known_sale() {
    let w = Sim::new();
    let b = buyer(&w, ALICE);
    assert_eq!(b.root().unwrap().deployer, SELLER);
    assert_eq!(b.root().unwrap().tokens, TOKENS);
    fails_with(b.sale(1), "unknown sale 1");
    fails_with(b.status(1, None), "unknown sale 1");

    let other = Fundraise { config: config_with(ALICE, [0xB0; 32]), ..buyer(&w, ALICE) };
    fails_with(other.root(), "not initialized");
    fails_with(b.attestation_head(&[0xB1; 32]), "is not initialized");
    let bad = Fundraise { config: xmr_fundraise_module::Config { program_id: "zz".into(), ..config(ALICE) }, ..b };
    fails_with(bad.root(), "program id");
}

#[test]
fn status_follows_the_sale_through_its_phases() {
    let w = Sim::new();
    let sale = open(&w);
    let b = buyer(&w, ALICE);
    let st = b.status(sale, None).unwrap();
    assert_eq!((st.phase, st.account, st.holding, st.share), ("upcoming", ALICE, None, None));
    assert_eq!(st.tip_height, w.borrow().tip_height());
    assert_eq!(st.sale.seller, SELLER);

    let tx = paid(&w, sale, XMR);
    assert_eq!(b.status(sale, None).unwrap().phase, "window");
    register(&w, sale, &tx, ALICE);
    let st = b.status(sale, None).unwrap();
    assert_eq!(st.holding.unwrap().amount, u128::from(XMR));
    assert_eq!(st.share, Some(POOL), "alone, so far");
    let bob = b.status(sale, Some(BOB)).unwrap();
    assert_eq!((bob.account, bob.holding, bob.share), (BOB, None, None));

    let end = b.sale(sale).unwrap().terms.end_height;
    w.borrow_mut().mine_to(end + 2);
    assert_eq!(b.status(sale, None).unwrap().phase, "registration");
    past_registration(&w, sale);
    b.submit(&Instruction::Close { sale }).unwrap();
    assert_eq!(b.status(sale, None).unwrap().phase, "closed");
}

#[test]
fn the_attestation_choice_names_its_published_config() {
    let w = Sim::new();
    let c = buyer(&w, ALICE).attestation_choice(&ATTESTATION, [5; 32]).unwrap();
    assert_eq!((c.program, c.config, c.image_id), (ATTESTATION, w.borrow().config.hash(), [5; 32]));
}

#[test]
fn contribution_is_read_by_one_time_key_and_sale() {
    let w = Sim::new();
    let sale = open(&w);
    let tx = paid(&w, sale, XMR);
    let b = buyer(&w, ALICE);
    assert_eq!(b.contribution(sale, &tx.one_time_keys[0]).unwrap(), None);
    register(&w, sale, &tx, ALICE);
    let c = b.contribution(sale, &tx.one_time_keys[0]).unwrap().unwrap();
    assert_eq!((c.sale, c.account, c.amount, c.key_image), (sale, ALICE, XMR, None));
    // Another sale on the same attestation does not see it as its own.
    let other = open(&w);
    assert_eq!(b.contribution(other, &tx.one_time_keys[0]).unwrap(), None);
    fails_with(b.contribution(99, &tx.one_time_keys[0]), "unknown sale");
}

// -------------------------------------------------------------- open_sale

#[test]
fn open_sale_locks_the_pool_and_the_bond() {
    let w = Sim::new();
    let sale = open(&w);
    assert_eq!(sale, 1);
    let sim = w.borrow();
    assert_eq!(sim.balance(TOKEN, Holder::Escrow(sale)), POOL);
    assert_eq!(sim.balance(USD, Holder::Escrow(sale)), BOND);
    assert_eq!(sim.balance(TOKEN, Holder::Account(SELLER)), (FUNDS - 1) * POOL);
    drop(sim);
    let s = buyer(&w, ALICE).sale(sale).unwrap();
    assert_eq!((s.seller, s.source.program, s.total, s.bond), (SELLER, ATTESTATION, 0, BondStatus::Locked));
}

#[test]
fn open_sale_is_refused_on_bad_terms_or_an_unknown_attestation() {
    let w = Sim::new();
    let s = seller(&w);
    let terms = w.borrow().terms();
    fails_with(s.open_sale(&[0xB1; 32], [0; 32], terms), "is not initialized");

    let mut late = terms;
    late.start_height = w.borrow().tip_height();
    let ix = s.open_sale(&ATTESTATION, [0; 32], late).unwrap();
    refused(&w, s.submit(&ix), Error::WindowStarted);

    let mut no_pool = terms;
    no_pool.pool = 0;
    let ix = s.open_sale(&ATTESTATION, [0; 32], no_pool).unwrap();
    refused(&w, s.submit(&ix), Error::InvalidTerms);

    let mut early = terms;
    early.registration_deadline = w.borrow().now.get();
    let ix = s.open_sale(&ATTESTATION, [0; 32], early).unwrap();
    refused(&w, s.submit(&ix), Error::RegistrationTooEarly);

    // LEZ refuses what the seller cannot lock; the program state is unchanged.
    let mut big = terms;
    big.bond = FUNDS * BOND + 1;
    let ix = s.open_sale(&ATTESTATION, [0; 32], big).unwrap();
    fails_with(s.submit(&ix), "insufficient balance");
    fails_with(s.sale(1), "unknown sale");
}

// --------------------------------------------------------------- register

#[test]
fn register_proves_the_payment_with_the_wallets_tx_key() {
    let w = Sim::new();
    let sale = open(&w);
    let tx = paid(&w, sale, 2 * XMR);
    let b = buyer(&w, ALICE);
    let ixs = b.register(sale, &txid(&tx), None, None).unwrap();
    assert_eq!(ixs.len(), 1);
    assert!(matches!(&ixs[0], Instruction::Register { account, .. } if *account == ALICE));
    assert_eq!(b.submit_all(&ixs).unwrap(), vec![Returned::Amount(2 * u128::from(XMR))]);
    assert_eq!(b.sale(sale).unwrap().total, 2 * u128::from(XMR));
    assert_eq!(b.sale(sale).unwrap().awaiting_key_images, 1);
}

#[test]
fn register_takes_a_supplied_tx_key_and_another_account() {
    let w = Sim::new();
    let sale = open(&w);
    let tx = paid(&w, sale, XMR);
    // A watcher's module, whose wallet did not pay: the buyer gave the key.
    let s = seller(&w);
    fails_with(s.register(sale, &txid(&tx), Some(BOB), None), "sent no payment");
    let key = hex::encode(&tx.tx_key);
    let ixs = s.register(sale, &txid(&tx), Some(BOB), Some(&key)).unwrap();
    s.submit_all(&ixs).unwrap();
    assert_eq!(s.holding(sale, &BOB).unwrap().unwrap().amount, u128::from(XMR));
    assert_eq!(s.holding(sale, &SELLER).unwrap(), None);
    fails_with(s.register(sale, &txid(&tx), None, Some("zz")), "tx key");
}

#[test]
fn register_sends_one_message_per_output_paying_the_sale() {
    let w = Sim::new();
    let sale = open(&w);
    to_window(&w, sale);
    let other = SimWallet::random(&mut w.borrow_mut().rng).address();
    let me = w.borrow().seller.address();
    let tx = {
        let mut sim = w.borrow_mut();
        let mut b =
            monero_lightclient::sim::SimTxBuilder::new().spend(monero_lightclient::sim::random_key_image(&mut sim.rng));
        for (to, a) in [(me, XMR), (other, 5 * XMR), (me, 3 * XMR)] {
            b = b.pay(to, a);
        }
        let tx = b.build(&mut sim.rng);
        sim.mine_txs(&[&tx]);
        sim.mine(3);
        tx
    };
    assert_eq!(register(&w, sale, &tx, ALICE), 4 * u128::from(XMR));
    assert_eq!(buyer(&w, ALICE).sale(sale).unwrap().awaiting_key_images, 2);
}

#[test]
fn register_refuses_what_does_not_count() {
    let w = Sim::new();
    let sale = open(&w);
    let b = buyer(&w, ALICE);
    fails_with(b.register(sale, &"00".repeat(32), None, None), "not found");
    fails_with(b.register(sale, "00", None, None), "expected 32 bytes");
    fails_with(b.register(7, &"00".repeat(32), None, None), "unknown sale 7");

    // Before the window.
    let early = w.borrow_mut().pay(XMR);
    fails_with(b.register(sale, &txid(&early), None, None), "outside the sale's window");

    // To another address.
    to_window(&w, sale);
    let other = SimWallet::random(&mut w.borrow_mut().rng).address();
    let elsewhere = w.borrow_mut().pay_to(other, &[XMR]);
    fails_with(b.register(sale, &txid(&elsewhere), None, None), "no output of the transaction pays");

    // Not confirmed yet.
    let fresh = w.borrow_mut().pay(XMR);
    let ixs = b.register(sale, &txid(&fresh), None, None).unwrap();
    refused(&w, b.submit(&ixs[0]), Error::NotEnoughConfirmations);

    // Below the minimum.
    let small = paid(&w, sale, XMR / 1000);
    let ixs = b.register(sale, &txid(&small), None, None).unwrap();
    refused(&w, b.submit(&ixs[0]), Error::BelowMinimum);

    // Twice.
    let tx = paid(&w, sale, XMR);
    let ixs = b.register(sale, &txid(&tx), None, None).unwrap();
    b.submit_all(&ixs).unwrap();
    fails_with(b.register(sale, &txid(&tx), None, None), "registered already");
    refused(&w, b.submit(&ixs[0]), Error::AlreadyRegistered);
    // Nor for another account: the proof names Alice.
    let mut stolen = ixs[0].clone();
    if let Instruction::Register { account, .. } = &mut stolen {
        *account = BOB;
    }
    assert!(b.submit(&stolen).unwrap_err().starts_with("refused: "));

    // After the window.
    let end = b.sale(sale).unwrap().terms.end_height;
    w.borrow_mut().mine_to(end + 1);
    let late = paid(&w, sale, XMR);
    fails_with(b.register(sale, &txid(&late), None, None), "outside the sale's window");

    // After registration closes.
    past_registration(&w, sale);
    b.submit(&Instruction::Close { sale }).unwrap();
    let inclusion = w.borrow().chain.prove(&tx.hash);
    let output = tx.prove_output(0, &[0; 32], &mut w.borrow_mut().rng);
    let ix = Instruction::Register { sale, account: ALICE, tx: tx.evidence.clone(), inclusion, output };
    refused(&w, b.submit(&ix), Error::RegistrationClosed);
}

// ------------------------------------------------------------- key images

#[test]
fn key_images_registers_each_pending_output_once() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    let b = paid(&w, sale, 2 * XMR);
    let unregistered = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    register(&w, sale, &b, BOB);
    let s = seller(&w);
    let k = s.key_images(sale).unwrap();
    assert_eq!((k.instructions.len(), k.awaiting), (2, 2), "not the unregistered output");
    s.submit_all(&k.instructions).unwrap();
    let k = s.key_images(sale).unwrap();
    assert_eq!((k.instructions.len(), k.awaiting), (0, 0));
    assert!(s.contribution(sale, &a.one_time_keys[0]).unwrap().unwrap().key_image.is_some());
    assert_eq!(s.contribution(sale, &unregistered.one_time_keys[0]).unwrap(), None);
    // A buyer's wallet holds none of the sale's outputs.
    assert!(buyer(&w, ALICE).key_images(sale).unwrap().instructions.is_empty());
}

#[test]
fn key_images_says_when_the_wallet_lacks_some() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    let b = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    register(&w, sale, &b, ALICE);

    let forgetful = seller_with(&w, BTreeSet::from([b.one_time_keys[0]]), BTreeSet::new());
    let k = forgetful.key_images(sale).unwrap();
    assert_eq!((k.instructions.len(), k.awaiting), (1, 2));

    let ki = w.borrow_mut().seller.key_image_proof(&b, 0, &mut StdRng::seed_from_u64(0)).0;
    let unsigned = seller_with(&w, BTreeSet::new(), BTreeSet::from([ki]));
    fails_with(unsigned.key_images(sale), "did not export the key image");
}

#[test]
fn key_images_are_refused_late_or_for_another_sale() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    let k = s.key_images(sale).unwrap();

    // Under another sale's number.
    let other = open(&w);
    let mut wrong = k.instructions[0].clone();
    if let Instruction::RegisterKeyImage { sale, .. } = &mut wrong {
        *sale = other;
    }
    assert!(s.submit(&wrong).unwrap_err().starts_with("refused: "));

    let deadline = s.contribution(sale, &a.one_time_keys[0]).unwrap().unwrap().key_image_deadline;
    w.borrow_mut().mine_past(deadline);
    refused(&w, s.submit(&k.instructions[0]), Error::KeyImageLate);
    fails_with(s.key_images(99), "unknown sale");
}

// ---------------------------------------------- report_spend, missed_key_image

#[test]
fn a_reported_early_spend_burns_the_bond() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    let spend = w.borrow_mut().respend(&a);
    w.borrow_mut().mine(3);

    let watcher = buyer(&w, WATCHER);
    let ix = watcher.report_spend(sale, &txid(&spend)).unwrap();
    watcher.submit(&ix).unwrap();
    let reward = BOND * 500 / 10_000;
    let sim = w.borrow();
    assert_eq!(sim.balance(USD, Holder::Account(WATCHER)), reward);
    assert_eq!(sim.balance(USD, Holder::Burned), BOND - reward);
    assert_eq!(sim.balance(USD, Holder::Escrow(sale)), 0);
    drop(sim);
    let bond = watcher.sale(sale).unwrap().bond;
    assert!(matches!(bond, BondStatus::Burned { violation: Violation::EarlySpend { .. }, reporter, reward: r }
        if reporter == WATCHER && r == reward));
    // Once.
    refused(&w, watcher.submit(&ix), Error::BondBurned);
    refused(&w, s.submit(&Instruction::ReleaseBond { sale }), Error::BondBurned);
}

#[test]
fn report_spend_refuses_what_proves_nothing() {
    let w = Sim::new();
    // A longer window, for spends in it.
    let mut terms = w.borrow().terms();
    terms.end_height += 20;
    terms.registration_deadline += 20 * SIM_BLOCK_TIME * MS;
    let sale = open_with(&w, terms);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let watcher = buyer(&w, WATCHER);
    fails_with(watcher.report_spend(sale, &"00".repeat(32)), "not found");
    fails_with(watcher.report_spend(9, &txid(&a)), "unknown sale");

    // A spend before its key image is registered proves nothing yet.
    let spend = w.borrow_mut().respend(&a);
    w.borrow_mut().mine(3);
    let ix = watcher.report_spend(sale, &txid(&spend)).unwrap();
    refused(&w, watcher.submit(&ix), Error::NoRegisteredInputs);

    // Unconfirmed.
    let s = seller(&w);
    let b = paid(&w, sale, XMR);
    register(&w, sale, &b, ALICE);
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    let spend_b = w.borrow_mut().respend(&b);
    let ix = watcher.report_spend(sale, &txid(&spend_b)).unwrap();
    refused(&w, watcher.submit(&ix), Error::NotEnoughConfirmations);

    // After the window: the seller may spend.
    let end = s.sale(sale).unwrap().terms.end_height;
    w.borrow_mut().mine_to(end + 1);
    assert_eq!(s.sale(sale).unwrap().bond, BondStatus::Locked);
    let late = w.borrow_mut().respend(&b);
    w.borrow_mut().mine(3);
    fails_with(watcher.report_spend(sale, &txid(&late)), "after the window's end");
}

#[test]
fn a_missed_key_image_burns_the_bond_after_its_deadline() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let watcher = buyer(&w, WATCHER);
    let ix = Instruction::MissedKeyImage { sale, one_time_key: a.one_time_keys[0] };
    refused(&w, watcher.submit(&ix), Error::DeadlineNotPassed);
    let unknown = Instruction::MissedKeyImage { sale, one_time_key: [3; 32] };
    refused(&w, watcher.submit(&unknown), Error::UnknownContribution);

    let deadline = watcher.contribution(sale, &a.one_time_keys[0]).unwrap().unwrap().key_image_deadline;
    w.borrow_mut().mine_past(deadline);
    watcher.submit(&ix).unwrap();
    assert!(matches!(watcher.sale(sale).unwrap().bond,
        BondStatus::Burned { violation: Violation::MissedKeyImage { one_time_key }, .. } if one_time_key == a.one_time_keys[0]));
    assert_eq!(w.borrow().balance(USD, Holder::Account(WATCHER)), BOND * 500 / 10_000);
}

#[test]
fn a_registered_key_image_cannot_be_reported_missed() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    let deadline = s.contribution(sale, &a.one_time_keys[0]).unwrap().unwrap().key_image_deadline;
    w.borrow_mut().mine_past(deadline);
    let ix = Instruction::MissedKeyImage { sale, one_time_key: a.one_time_keys[0] };
    refused(&w, buyer(&w, WATCHER).submit(&ix), Error::KeyImageRegistered);
}

// ------------------------------------------------------- close and claim

#[test]
fn claims_pay_the_pool_pro_rata_after_r() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    let b = paid(&w, sale, 3 * XMR);
    register(&w, sale, &a, ALICE);
    register(&w, sale, &b, BOB);
    let alice = buyer(&w, ALICE);
    refused(&w, alice.submit(&Instruction::Claim { sale }), Error::NotClosed);
    refused(&w, alice.submit(&Instruction::Close { sale }), Error::DeadlineNotPassed);

    past_registration(&w, sale);
    // Claim closes the sale itself.
    assert_eq!(amount(alice.submit(&Instruction::Claim { sale }).unwrap()), POOL / 4);
    assert!(alice.sale(sale).unwrap().closed);
    refused(&w, alice.submit(&Instruction::Claim { sale }), Error::AlreadyClaimed);
    let bob = buyer(&w, BOB);
    assert_eq!(amount(bob.submit(&Instruction::Claim { sale }).unwrap()), 3 * POOL / 4);
    refused(&w, buyer(&w, WATCHER).submit(&Instruction::Claim { sale }), Error::NothingToClaim);
    let sim = w.borrow();
    assert_eq!(sim.balance(TOKEN, Holder::Account(ALICE)), POOL / 4);
    assert_eq!(sim.balance(TOKEN, Holder::Account(BOB)), 3 * POOL / 4);
    assert_eq!(sim.balance(TOKEN, Holder::Escrow(sale)), 0);
    drop(sim);
    assert_eq!(alice.status(sale, None).unwrap().holding.unwrap().claimed, Some(POOL / 4));
}

#[test]
fn close_is_once_and_waits_for_a_current_chain() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    past_registration(&w, sale);
    // The attestation stops following Monero: LEZ time runs on.
    let lag = buyer(&w, ALICE).sale(sale).unwrap().terms.max_chain_lag;
    {
        let sim = w.borrow();
        sim.now.set(sim.now.get() + lag + 1);
    }
    let anyone = buyer(&w, WATCHER);
    refused(&w, buyer(&w, ALICE).submit(&Instruction::Claim { sale }), Error::ChainBehind);
    refused(&w, anyone.submit(&Instruction::Close { sale }), Error::ChainBehind);
    // The attestation catches up.
    {
        let mut sim = w.borrow_mut();
        let now = sim.now.get();
        while (sim.chain.chain.tip().timestamp + SIM_BLOCK_TIME) * MS <= now {
            sim.chain.mine(&[]);
        }
        sim.sync();
    }
    anyone.submit(&Instruction::Close { sale }).unwrap();
    refused(&w, anyone.submit(&Instruction::Close { sale }), Error::RegistrationClosed);
}

// --------------------------------------------- release_bond, reclaim_pool

#[test]
fn the_bond_goes_back_after_the_report_period() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    past_registration(&w, sale);
    refused(&w, s.submit(&Instruction::ReleaseBond { sale }), Error::KeyImagesPending);

    // A fresh sale: key images in time, then the report period.
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    past_registration(&w, sale);
    refused(&w, s.submit(&Instruction::ReleaseBond { sale }), Error::DeadlineNotPassed);
    let release = s.sale(sale).unwrap().release_time();
    w.borrow_mut().mine_past(release);
    // Anyone may send it; the bond goes to the seller.
    buyer(&w, WATCHER).submit(&Instruction::ReleaseBond { sale }).unwrap();
    assert_eq!(w.borrow().balance(USD, Holder::Account(SELLER)), FUNDS * BOND);
    assert_eq!(s.sale(sale).unwrap().bond, BondStatus::Released);
    refused(&w, s.submit(&Instruction::ReleaseBond { sale }), Error::BondReleased);
}

#[test]
fn the_pool_goes_back_only_if_nobody_contributed() {
    let w = Sim::new();
    let sale = open(&w);
    let s = seller(&w);
    past_registration(&w, sale);
    s.submit(&Instruction::ReclaimPool { sale }).unwrap();
    assert_eq!(w.borrow().balance(TOKEN, Holder::Account(SELLER)), FUNDS * POOL);
    refused(&w, s.submit(&Instruction::ReclaimPool { sale }), Error::PoolReclaimed);

    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    past_registration(&w, sale);
    let s = seller(&w);
    refused(&w, s.submit(&Instruction::ReclaimPool { sale }), Error::PoolSold);
}

// -------------------------------------------------------- sales, scan

#[test]
fn sales_pages_through_every_sale() {
    let w = Sim::new();
    let b = buyer(&w, ALICE);
    assert_eq!(b.sales(1, 10).unwrap(), (vec![], 1));
    let ids: Vec<SaleId> = (0..3).map(|_| open(&w)).collect();
    assert_eq!(ids, vec![1, 2, 3]);
    let (all, next) = b.sales(0, 10).unwrap();
    assert_eq!((all.iter().map(|s| s.id).collect::<Vec<_>>(), next), (vec![1, 2, 3], 4));
    let (page, _) = b.sales(2, 1).unwrap();
    assert_eq!(page.iter().map(|s| s.id).collect::<Vec<_>>(), vec![2]);
    assert_eq!(b.sales(4, 10).unwrap(), (vec![], 4));
    assert_eq!(b.sales(1, u64::MAX).unwrap().0.len(), 3, "capped, not overflowing");
}

#[test]
fn a_watcher_finds_registered_spends_in_the_window() {
    let w = Sim::new();
    let mut terms = w.borrow().terms();
    terms.end_height += 20;
    terms.registration_deadline += 20 * SIM_BLOCK_TIME * MS;
    let sale = open_with(&w, terms);
    let a = paid(&w, sale, XMR);
    let b = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    register(&w, sale, &b, BOB);
    // b's key image is not registered: its spend is not found (its deadline
    // catches it instead).
    let s = seller_with(&w, BTreeSet::from([b.one_time_keys[0]]), BTreeSet::new());
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    let start = w.borrow().tip_height() + 1;
    let spend_a = w.borrow_mut().respend(&a);
    let spend_b = w.borrow_mut().respend(&b);
    let noise = w.borrow_mut().pay(XMR);
    let _ = (spend_b, noise);
    w.borrow_mut().mine(3);

    let watcher = buyer(&w, WATCHER);
    let tip = w.borrow().tip_height();
    let found = watcher.scan_spends(sale, start, tip).unwrap();
    assert_eq!(found.len(), 1);
    let ki = w.borrow_mut().seller.key_image_proof(&a, 0, &mut StdRng::seed_from_u64(0)).0;
    assert_eq!(found[0].txid, txid(&spend_a));
    assert_eq!((found[0].height, found[0].key_image, found[0].one_time_key), (start, ki, a.one_time_keys[0]));
    // Blocks before the spend find nothing; another sale finds nothing.
    assert!(watcher.scan_spends(sale, start - 10, start - 1).unwrap().is_empty());
    let other = open(&w);
    assert!(watcher.scan_spends(other, start, tip).unwrap().is_empty());
    // What it found is reported.
    let ix = watcher.report_spend(sale, &found[0].txid).unwrap();
    watcher.submit(&ix).unwrap();
    assert!(matches!(watcher.sale(sale).unwrap().bond, BondStatus::Burned { .. }));

    fails_with(watcher.scan_spends(sale, start, start + 1_000), "at most 1000 blocks");
    fails_with(watcher.scan_spends(99, 0, 1), "unknown sale");
}

#[test]
fn a_scan_stops_at_the_windows_end() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    register(&w, sale, &a, ALICE);
    let s = seller(&w);
    s.submit_all(&s.key_images(sale).unwrap().instructions).unwrap();
    let end = s.sale(sale).unwrap().terms.end_height;
    w.borrow_mut().mine_to(end + 1);
    w.borrow_mut().respend(&a);
    let tip = w.borrow().tip_height();
    assert!(buyer(&w, WATCHER).scan_spends(sale, end - 5, tip).unwrap().is_empty());
}

// ----------------------------------------------------------------- submit

/// LEZ, minus one declared actor.
struct Dropping {
    lez: MemLez,
    drop: Cell<usize>,
    dropped: Cell<bool>,
}

impl Lez for Dropping {
    fn send(
        &self,
        mut accounts: Vec<String>,
        root: u64,
        mut signers: Vec<bool>,
        message: Vec<u8>,
        mut programs: Vec<String>,
    ) -> Result<Value> {
        let i = self.drop.get();
        if i < accounts.len() {
            accounts.remove(i);
            signers.remove(i);
            programs.remove(i);
            self.dropped.set(true);
        }
        self.lez.send(accounts, root, signers, message, programs)
    }

    fn account(&self, id: &str) -> Result<Value> {
        self.lez.account(id)
    }

    fn now_ms(&self) -> Result<u64> {
        self.lez.now_ms()
    }
}

/// Every account the module declares is one LEZ needs: dropping any of them
/// fails the message, for each kind of instruction.
#[test]
fn submit_declares_exactly_what_the_program_reaches() {
    for case in 0..4 {
        let mut i = 1;
        loop {
            let w = Sim::new();
            let (sale, a) = if case == 0 {
                (0, None)
            } else {
                let sale = open(&w);
                let a = paid(&w, sale, XMR);
                if case >= 2 {
                    register(&w, sale, &a, ALICE);
                }
                if case == 3 {
                    past_registration(&w, sale);
                }
                (sale, Some(a))
            };
            let who = if case == 0 { SELLER } else { ALICE };
            let base = buyer(&w, who);
            let ix = match case {
                0 => seller(&w).open_sale(&ATTESTATION, [0; 32], w.borrow().terms()).unwrap(),
                1 => base.register(sale, &txid(a.as_ref().unwrap()), None, None).unwrap().remove(0),
                2 => seller(&w).key_images(sale).unwrap().instructions.remove(0),
                _ => Instruction::Claim { sale },
            };
            let who = if case == 2 { SELLER } else { who };
            let m = Fundraise {
                monero: SimMonero(w.clone()),
                wallet: BuyerWallet(w.clone()),
                lez: Dropping { lez: MemLez(w.clone()), drop: Cell::new(i), dropped: Cell::new(false) },
                config: config(who),
            };
            let r = m.submit(&ix);
            if !m.lez.dropped.get() {
                r.unwrap();
                assert!(i > 3, "case {case}: declares the root, the caller and more");
                break;
            }
            assert!(r.is_err(), "case {case}: actor {i} is not needed");
            i += 1;
        }
    }
}

#[test]
fn submit_needs_the_callers_account() {
    let w = Sim::new();
    let bad =
        Fundraise { config: xmr_fundraise_module::Config { account: "".into(), ..config(ALICE) }, ..buyer(&w, ALICE) };
    fails_with(bad.submit(&Instruction::Close { sale: 1 }), "account");
}

#[test]
fn submit_all_stops_at_the_first_refusal() {
    let w = Sim::new();
    let sale = open(&w);
    let b = buyer(&w, ALICE);
    let r = b.submit_all(&[Instruction::Close { sale }, Instruction::Close { sale: 9 }]);
    assert_eq!(r.unwrap_err(), format!("step 0: refused: {:?}", Error::DeadlineNotPassed));
}

// ------------------------------------------------------------------- JSON

/// What a UI sends is what the module writes: every instruction survives
/// `view` and back, including the proofs and the address.
#[test]
fn instructions_round_trip_through_view_json() {
    let w = Sim::new();
    let sale = open(&w);
    let a = paid(&w, sale, XMR);
    let mut ixs = buyer(&w, ALICE).register(sale, &txid(&a), None, None).unwrap();
    buyer(&w, ALICE).submit_all(&ixs).unwrap();
    ixs.extend(seller(&w).key_images(sale).unwrap().instructions);
    let spend = w.borrow_mut().respend(&a);
    ixs.push(buyer(&w, ALICE).report_spend(sale, &txid(&spend)).unwrap());
    ixs.push(seller(&w).open_sale(&ATTESTATION, [1; 32], w.borrow().terms()).unwrap());
    ixs.extend([
        Instruction::MissedKeyImage { sale, one_time_key: [4; 32] },
        Instruction::Close { sale },
        Instruction::Claim { sale },
        Instruction::ReleaseBond { sale },
        Instruction::ReclaimPool { sale },
    ]);
    for ix in ixs {
        let json = view::to_json(&ix, Some(Network::Mainnet)).unwrap().to_string();
        let back: Instruction = from_json(&json, Network::Mainnet).unwrap();
        assert_eq!(back, ix, "{json}");
    }
    let close: Instruction = from_json(r#"{ "op": "close", "sale": "3" }"#, Network::Mainnet).unwrap();
    assert_eq!(close, Instruction::Close { sale: 3 });
}

#[test]
fn status_as_json_has_amounts_as_strings_and_hex_accounts() {
    let w = Sim::new();
    let sale = open(&w);
    let st = buyer(&w, ALICE).status(sale, None).unwrap();
    let v = view::to_json(&st, Some(Network::Mainnet)).unwrap();
    assert_eq!(v["phase"], "upcoming");
    assert_eq!(v["account"], hex::encode(ALICE));
    assert_eq!(v["sale"]["terms"]["pool"], POOL.to_string());
    assert_eq!(v["sale"]["terms"]["address"], view::address_string(&w.borrow().seller.address(), Network::Mainnet));
    assert_eq!(v["share"], Value::Null);
}
