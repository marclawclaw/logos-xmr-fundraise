//! The sale's flows and the attacks on it.

mod common;

use common::*;
use fundraise_core::{
    contribution_message, BondStatus, Effect, Error, Instruction, Returned, Violation, EVIDENCE_MARGIN_BLOCKS,
};
use monero_lightclient::{attestation::StallHistory, sim::SIM_BLOCK_TIME};

// ------------------------------------------------------------------ open

#[test]
fn opening_locks_the_pool_and_the_bond() {
    let mut w = World::bare();
    let terms = w.terms();
    let attestation = w.choice();
    let o = w.exec(SELLER, Instruction::OpenSale { attestation, terms }).unwrap();
    assert_eq!(o.value, Returned::Sale(1));
    assert_eq!(
        o.effects,
        vec![
            Effect::Lock { sale: 1, token: acct(TOKEN), from: acct(SELLER), amount: POOL },
            Effect::Lock { sale: 1, token: acct(USD), from: acct(SELLER), amount: BOND },
        ]
    );
    let s = *w.program.fundraise.sale(1).unwrap();
    assert_eq!(s.seller, acct(SELLER));
    assert_eq!(s.bond, BondStatus::Locked);
    assert!(!s.closed);
    // Sales get their own ids and domains.
    let terms = w.terms();
    assert_eq!(w.open(terms), Ok(2));
    assert_ne!(w.program.fundraise.sale(2).unwrap().domain, s.domain);
}

#[test]
fn a_sale_opens_before_its_window() {
    let mut w = World::bare();
    let mut terms = w.terms();
    terms.start_height = w.tip_height();
    assert_eq!(w.open(terms), Err(Error::WindowStarted));
    terms.start_height = w.tip_height() + 1;
    assert!(w.open(terms).is_ok());
}

#[test]
fn opening_checks_the_terms() {
    let mut w = World::bare();
    let good = w.terms();
    type Change = fn(&mut fundraise_core::Terms);
    let cases: Vec<(Change, Error)> = vec![
        (|t| t.end_height = t.start_height - 1, Error::InvalidTerms),
        (|t| t.pool = 0, Error::InvalidTerms),
        (|t| t.bond = 0, Error::InvalidTerms),
        (|t| t.min_contribution = 0, Error::InvalidTerms),
        (|t| t.min_confirmations = 0, Error::InvalidTerms),
        (|t| t.reporter_reward_bps = 10_001, Error::InvalidTerms),
        (|t| t.key_image_period = 0, Error::InvalidTerms),
        (|t| t.report_period = 0, Error::InvalidTerms),
        (|t| t.min_confirmations = 50, Error::ConfirmationsPastForkDepth),
        (|t| t.registration_deadline -= 2 * HOUR, Error::RegistrationTooEarly),
        (|t| t.report_period = 40 * 24 * HOUR, Error::PeriodsOutlastEvidence),
        (|t| t.address.spend = [0; 32], Error::InvalidAddress),
    ];
    for (change, error) in cases {
        let mut t = good;
        change(&mut t);
        assert_eq!(w.open(t), Err(error));
    }
    // The longest report period that fits the attestation's retention.
    let mut t = good;
    let retention = w.config.retention * SIM_BLOCK_TIME;
    t.report_period =
        retention - EVIDENCE_MARGIN_BLOCKS * SIM_BLOCK_TIME - (t.registration_deadline - w.now) - t.key_image_period;
    assert!(w.open(t).is_ok());
    t.report_period += 1;
    assert_eq!(w.open(t), Err(Error::PeriodsOutlastEvidence));
}

#[test]
fn opening_needs_the_named_attestation() {
    let mut w = World::bare();
    let terms = w.terms();
    let mut attestation = w.choice();
    attestation.config[0] ^= 1;
    assert_eq!(w.exec(SELLER, Instruction::OpenSale { attestation, terms }), Err(Error::WrongAttestation));
    let attestation = w.choice();
    let ctx = fundraise_core::Context { caller: acct(SELLER), now: w.now };
    let r = w.program.execute(&ctx, Instruction::OpenSale { attestation, terms }, None);
    assert_eq!(r, Err(Error::AttestationMissing));
}

// -------------------------------------------------------------- happy path

#[test]
fn contributions_claim_the_pool_pro_rata_and_the_bond_goes_back() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(3 * XMR);
    w.mine(5);
    let b = w.pay(XMR);
    w.mine(10);
    assert_eq!(w.register(&a, ALICE), Ok(u128::from(3 * XMR)));
    assert_eq!(w.register(&b, BOB), Ok(u128::from(XMR)));
    let s = w.sale();
    assert_eq!((s.total, s.contributions, s.awaiting_key_images), (u128::from(4 * XMR), 2, 2));
    let c = w.program.fundraise.contribution(&w.choice().program, &a.one_time_keys[0]).unwrap();
    assert_eq!((c.account, c.amount, c.key_image), (acct(ALICE), 3 * XMR, None));

    w.register_key_image(&a).unwrap();
    w.register_key_image(&b).unwrap();
    assert_eq!(w.sale().awaiting_key_images, 0);

    // Nothing to claim before R.
    assert_eq!(w.claim(ALICE), Err(Error::NotClosed));
    w.finish_window();
    let o = w.claim(ALICE).unwrap();
    assert_eq!(amount(o.clone()), Ok(750_000));
    assert_eq!(o.effects, vec![Effect::Pay { sale: w.sale, token: acct(TOKEN), to: acct(ALICE), amount: 750_000 }]);
    assert!(w.sale().closed);
    assert_eq!(w.claim(ALICE), Err(Error::AlreadyClaimed));
    assert_eq!(paid(&w.claim(BOB).unwrap(), BOB), 250_000);
    assert_eq!(w.claim(CAROL), Err(Error::NothingToClaim));
    assert_eq!(w.sale().paid_out, POOL);

    // The bond waits for the report period.
    let release = w.sale().release_time();
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }), Err(Error::DeadlineNotPassed));
    w.mine_past(release);
    let o = w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }).unwrap();
    assert_eq!(o.effects, vec![Effect::Pay { sale: w.sale, token: acct(USD), to: acct(SELLER), amount: BOND }]);
    assert_eq!(w.sale().bond, BondStatus::Released);
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }), Err(Error::BondReleased));
}

#[test]
fn anyone_may_send_a_registration_for_the_account_the_proof_names() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    let ix = w.register_ix(&a, ALICE);
    assert!(w.exec(WATCHER, ix).is_ok());
    assert_eq!(w.program.fundraise.holding(w.sale, &acct(ALICE)).unwrap().amount, u128::from(XMR));
    assert!(w.program.fundraise.holding(w.sale, &acct(WATCHER)).is_none());
}

#[test]
fn an_account_adds_up_its_contributions() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(2 * XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register(&b, ALICE).unwrap();
    assert_eq!(w.program.fundraise.holding(w.sale, &acct(ALICE)).unwrap().amount, u128::from(3 * XMR));
    assert_eq!(w.program.fundraise.share(w.sale, &acct(ALICE)), Some(POOL));
}

// ---------------------------------------------------------- registration

#[test]
fn an_output_counts_once() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    // Again, for the same account or another.
    assert_eq!(w.register(&a, ALICE), Err(Error::AlreadyRegistered));
    assert_eq!(w.register(&a, BOB), Err(Error::AlreadyRegistered));
    // Nor in another sale to the same address on the same attestation.
    let mut w2 = World::new();
    let mut terms = w2.terms();
    terms.start_height = w2.tip_height() + 1;
    let first = w2.sale;
    w2.sale = w2.open(terms).unwrap();
    w2.mine_to(w2.program.fundraise.sale(first).unwrap().terms.start_height);
    let p = w2.pay(XMR);
    w2.mine(10);
    w2.register(&p, ALICE).unwrap();
    w2.sale = first;
    assert_eq!(w2.register(&p, ALICE), Err(Error::AlreadyRegistered));
    assert_eq!(w.sale().total, u128::from(XMR));
}

#[test]
fn a_proof_names_its_account() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    // Alice's proof, credited to Bob by someone who saw it.
    let Instruction::Register { sale, tx, inclusion, output, .. } = w.register_ix(&a, ALICE) else { unreachable!() };
    let stolen = Instruction::Register { sale, account: acct(BOB), tx, inclusion, output };
    assert!(matches!(w.exec(BOB, stolen), Err(Error::Monero(_))));
    // A proof made for another sale.
    let mut other = w.domain();
    other[0] ^= 1;
    let output = a.prove_output(0, &contribution_message(&other, &acct(ALICE)), &mut w.rng);
    let ix = Instruction::Register {
        sale: w.sale,
        account: acct(ALICE),
        tx: a.evidence.clone(),
        inclusion: w.chain.prove(&a.hash),
        output,
    };
    assert!(matches!(w.exec(ALICE, ix), Err(Error::Monero(_))));
    assert_eq!(w.sale().total, 0);
}

#[test]
fn only_payments_to_the_sale_address_count() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let elsewhere = monero_lightclient::sim::SimWallet::random(&mut w.rng).address();
    let a = w.payment_to(elsewhere, XMR);
    w.mine_tx(&a);
    w.mine(10);
    // The proof is for the address it paid, not the sale's.
    let message = contribution_message(&w.domain(), &acct(ALICE));
    let output = a.prove_output(0, &message, &mut w.rng);
    let ix = Instruction::Register {
        sale: w.sale,
        account: acct(ALICE),
        tx: a.evidence.clone(),
        inclusion: w.chain.prove(&a.hash),
        output,
    };
    assert!(matches!(w.exec(ALICE, ix), Err(Error::Monero(_))));
}

#[test]
fn payments_outside_the_window_do_not_count() {
    let mut w = World::new();
    let terms = w.sale().terms;
    let early = w.pay(XMR);
    assert!(w.tip_height() < terms.start_height);
    w.mine_to(terms.start_height);
    let first = w.pay(XMR);
    w.mine_to(terms.end_height);
    let last = w.pay(XMR);
    assert_eq!(w.tip_height(), terms.end_height);
    let late = w.pay(XMR);
    w.mine(10);
    assert_eq!(w.register(&early, ALICE), Err(Error::OutsideWindow));
    assert_eq!(w.register(&late, ALICE), Err(Error::OutsideWindow));
    // The window's ends are in it.
    assert!(w.register(&first, ALICE).is_ok());
    assert!(w.register(&last, ALICE).is_ok());
}

#[test]
fn a_payment_needs_its_confirmations() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(8);
    assert_eq!(w.register(&a, ALICE), Err(Error::NotEnoughConfirmations));
    w.mine(1);
    assert!(w.register(&a, ALICE).is_ok());
}

#[test]
fn a_payment_below_the_minimum_does_not_count() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR / 100 - 1);
    let b = w.pay(XMR / 100);
    w.mine(10);
    assert_eq!(w.register(&a, ALICE), Err(Error::BelowMinimum));
    assert!(w.register(&b, ALICE).is_ok());
}

#[test]
fn registration_closes_after_r() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.finish_window();
    // Past R, with the chain current: closed, even before anyone closes it.
    assert_eq!(w.register(&a, ALICE), Err(Error::RegistrationClosed));
    assert_eq!(amount(w.call(WATCHER, |sale| Instruction::Close { sale }).unwrap()), Ok(0));
    assert_eq!(w.register(&b, ALICE), Err(Error::RegistrationClosed));
    assert_eq!(w.call(WATCHER, |sale| Instruction::Close { sale }), Err(Error::RegistrationClosed));
}

#[test]
fn a_stalled_attestation_pushes_r_back() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.mine(10);
    let r = w.sale().terms.registration_deadline;
    let lag = w.sale().terms.max_chain_lag;
    // Headers stop arriving: the clock runs past R while the tip stays.
    let stalled_from = w.chain.chain.tip().timestamp;
    w.now = r + lag + 1;
    assert!(w.now - stalled_from > lag);
    // Registration stays open, and nothing closes.
    assert!(w.register(&a, ALICE).is_ok());
    assert_eq!(w.call(WATCHER, |sale| Instruction::Close { sale }), Err(Error::ChainBehind));
    assert_eq!(w.claim(ALICE), Err(Error::ChainBehind));
    // The relayers catch up: R is now at least `stall_grace` after that.
    let caught_up = w.now;
    while w.chain.chain.tip().timestamp + SIM_BLOCK_TIME <= caught_up {
        w.chain.mine_empty(1);
    }
    w.stalls = StallHistory { advanced_at: caught_up, stalls: vec![(caught_up, caught_up - stalled_from)] };
    assert!(w.register(&b, BOB).is_ok());
    assert_eq!(w.call(WATCHER, |sale| Instruction::Close { sale }), Err(Error::DeadlineNotPassed));
    w.now = caught_up + w.sale().terms.stall_grace + 1;
    while w.chain.chain.tip().timestamp + SIM_BLOCK_TIME <= w.now {
        w.chain.mine_empty(1);
    }
    assert_eq!(amount(w.call(WATCHER, |sale| Instruction::Close { sale }).unwrap()), Ok(u128::from(2 * XMR)));
}

// ------------------------------------------------------------- key images

#[test]
fn a_key_image_must_match_its_output() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register(&b, BOB).unwrap();
    // b's key image and proof, offered for a.
    let Instruction::RegisterKeyImage { key_image, proof, .. } = w.key_image_ix(&b) else { unreachable!() };
    let wrong = Instruction::RegisterKeyImage { sale: w.sale, one_time_key: a.one_time_keys[0], key_image, proof };
    assert!(matches!(w.exec(SELLER, wrong), Err(Error::Monero(_))));
    // Only for a registered output.
    let c = w.pay(XMR);
    let ix = w.key_image_ix(&c);
    assert_eq!(w.exec(SELLER, ix), Err(Error::UnknownContribution));
    w.register_key_image(&a).unwrap();
    assert_eq!(w.register_key_image(&a), Err(Error::KeyImageAlreadyRegistered));
}

#[test]
fn a_missed_key_image_burns_the_bond() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register(&b, BOB).unwrap();
    w.register_key_image(&a).unwrap();
    let deadline =
        w.program.fundraise.contribution(&w.choice().program, &b.one_time_keys[0]).unwrap().key_image_deadline;
    let missed = |sale, otk| Instruction::MissedKeyImage { sale, one_time_key: otk };
    let otk = b.one_time_keys[0];
    assert_eq!(w.call(WATCHER, |s| missed(s, otk)), Err(Error::DeadlineNotPassed));
    // The one registered in time can't be reported.
    let otk_a = a.one_time_keys[0];
    w.mine_past(deadline);
    assert_eq!(w.call(WATCHER, |s| missed(s, otk_a)), Err(Error::KeyImageRegistered));
    // Too late to register now.
    assert_eq!(w.register_key_image(&b), Err(Error::KeyImageLate));
    // The bond can't go back with a key image missing.
    w.finish_window();
    w.mine_past(w.sale().release_time());
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }), Err(Error::KeyImagesPending));

    let o = w.call(WATCHER, |s| missed(s, otk)).unwrap();
    let reward = BOND * u128::from(REWARD_BPS) / 10_000;
    assert_eq!(amount(o.clone()), Ok(reward));
    assert_eq!(paid(&o, WATCHER), reward);
    assert_eq!(burned(&o), BOND - reward);
    assert_eq!(
        w.sale().bond,
        BondStatus::Burned {
            violation: Violation::MissedKeyImage { one_time_key: otk },
            reporter: acct(WATCHER),
            reward
        }
    );
    assert_eq!(w.call(WATCHER, |s| missed(s, otk)), Err(Error::BondBurned));
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }), Err(Error::BondBurned));
    // Buyers still claim.
    assert_eq!(paid(&w.claim(ALICE).unwrap(), ALICE), POOL / 2);
    assert_eq!(paid(&w.claim(BOB).unwrap(), BOB), POOL / 2);
}

// ---------------------------------------------------------------- spends

#[test]
fn a_spend_before_the_window_ends_burns_the_bond() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(10 * XMR);
    w.mine(10);
    w.register(&a, SELLER).unwrap();
    w.register_key_image(&a).unwrap();
    // The seller recycles the output: pays itself again within the window.
    let again = w.respend(&a, 10 * XMR - 1);
    w.mine_tx(&again);
    assert!(w.tip_height() <= w.sale().terms.end_height);
    // Not before it is confirmed.
    assert_eq!(w.report_spend(WATCHER, &again), Err(Error::NotEnoughConfirmations));
    w.mine(9);
    let ki = w.key_image_of(&a);
    let o = w.report_spend(WATCHER, &again).unwrap();
    let reward = BOND * u128::from(REWARD_BPS) / 10_000;
    assert_eq!(paid(&o, WATCHER), reward);
    assert_eq!(burned(&o), BOND - reward);
    assert_eq!(
        w.sale().bond,
        BondStatus::Burned {
            violation: Violation::EarlySpend { tx_hash: again.hash, key_image: ki },
            reporter: acct(WATCHER),
            reward
        }
    );
    assert_eq!(w.report_spend(WATCHER, &again), Err(Error::BondBurned));
    // The recycled payment still registers (it's a payment in the window), and
    // the sale goes on.
    assert!(w.register(&again, SELLER).is_ok());
}

#[test]
fn a_spend_is_proven_after_the_fact() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    // Spent before anyone registered the payment or its key image.
    let spend = w.respend(&a, XMR - 1);
    w.mine_tx(&spend);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    assert_eq!(w.report_spend(WATCHER, &spend), Err(Error::NoRegisteredInputs));
    w.register_key_image(&a).unwrap();
    assert!(w.report_spend(WATCHER, &spend).is_ok());
}

#[test]
fn a_spend_after_the_window_is_free() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register_key_image(&a).unwrap();
    w.mine_to(w.sale().terms.end_height + 1);
    let spend = w.respend(&a, XMR - 1);
    w.mine_tx(&spend);
    assert_eq!(w.tip_height(), w.sale().terms.end_height + 1);
    w.mine(10);
    assert_eq!(w.report_spend(WATCHER, &spend), Err(Error::SpentAfterWindow));
    w.finish_window();
    w.mine_past(w.sale().release_time());
    assert!(w.call(WATCHER, |sale| Instruction::ReleaseBond { sale }).is_ok());
}

#[test]
fn spending_other_outputs_is_free() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register_key_image(&a).unwrap();
    // b was never registered: the seller may spend it.
    let spend = w.respend(&b, XMR - 1);
    w.mine_tx(&spend);
    w.mine(10);
    assert_eq!(w.report_spend(WATCHER, &spend), Err(Error::NoRegisteredInputs));
    assert_eq!(w.sale().bond, BondStatus::Locked);
}

#[test]
fn a_spend_counts_only_against_the_sale_that_registered_it() {
    let mut w = World::new();
    let mut terms = w.terms();
    terms.start_height = w.tip_height() + 1;
    let first = w.sale;
    let second = w.open(terms).unwrap();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.register_key_image(&a).unwrap();
    let spend = w.respend(&a, XMR - 1);
    w.mine_tx(&spend);
    w.mine(10);
    w.sale = second;
    assert_eq!(w.report_spend(WATCHER, &spend), Err(Error::NoRegisteredInputs));
    w.sale = first;
    assert!(w.report_spend(WATCHER, &spend).is_ok());
}

// ---------------------------------------------------------------- claims

#[test]
fn shares_round_down_and_the_remainder_stays() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let buyers = [(ALICE, XMR), (BOB, XMR), (CAROL, XMR)];
    let txs: Vec<_> = buyers.iter().map(|&(_, x)| w.pay(x)).collect();
    w.mine(10);
    for (tx, &(who, _)) in txs.iter().zip(&buyers) {
        w.register(tx, who).unwrap();
        w.register_key_image(tx).unwrap();
    }
    w.finish_window();
    let mut total = 0;
    for &(who, _) in &buyers {
        let got = paid(&w.claim(who).unwrap(), who);
        assert_eq!(got, POOL / 3);
        total += got;
    }
    assert_eq!(total, POOL - 1);
    assert_eq!(w.sale().paid_out, POOL - 1);
}

#[test]
fn shares_never_exceed_the_pool() {
    // Odd amounts, one tiny next to large ones.
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let amounts = [XMR / 100, 7 * XMR + 13, 123 * XMR + 456_789, XMR / 3, 2 * XMR + 1];
    let who = [ALICE, BOB, CAROL, WATCHER, SELLER];
    let txs: Vec<_> = amounts.iter().map(|&x| w.pay(x)).collect();
    w.mine(10);
    for (tx, &a) in txs.iter().zip(&who) {
        w.register(tx, a).unwrap();
        w.register_key_image(tx).unwrap();
    }
    w.finish_window();
    let total: u128 = amounts.iter().map(|&x| u128::from(x)).sum();
    let mut sum = 0;
    for (&x, &a) in amounts.iter().zip(&who) {
        let got = paid(&w.claim(a).unwrap(), a);
        assert_eq!(got, POOL * u128::from(x) / total);
        sum += got;
    }
    assert!(sum <= POOL && POOL - sum < amounts.len() as u128);
}

#[test]
fn an_unsold_pool_goes_back() {
    let mut w = World::new();
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReclaimPool { sale }), Err(Error::NotClosed));
    w.finish_window();
    let o = w.call(WATCHER, |sale| Instruction::ReclaimPool { sale }).unwrap();
    assert_eq!(o.effects, vec![Effect::Pay { sale: w.sale, token: acct(TOKEN), to: acct(SELLER), amount: POOL }]);
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReclaimPool { sale }), Err(Error::PoolReclaimed));

    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    w.finish_window();
    assert_eq!(w.call(WATCHER, |sale| Instruction::ReclaimPool { sale }), Err(Error::PoolSold));
}

// ------------------------------------------------------------ the program

#[test]
fn instructions_cross_as_json_and_borsh() {
    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    w.mine(10);
    let ix = w.register_ix(&a, ALICE);
    let json = serde_json::to_string(&ix).unwrap();
    assert!(json.starts_with(r#"{"op":"register""#), "{json}");
    assert_eq!(serde_json::from_str::<Instruction>(&json).unwrap(), ix);
    let bytes = borsh::to_vec(&ix).unwrap();
    assert_eq!(borsh::from_slice::<Instruction>(&bytes).unwrap(), ix);
    let terms = w.terms();
    let open = Instruction::OpenSale { attestation: w.choice(), terms };
    let json = serde_json::to_string(&open).unwrap();
    assert!(json.contains(r#""pool":"1000000""#), "{json}");
    assert_eq!(serde_json::from_str::<Instruction>(&json).unwrap(), open);
}

#[test]
fn the_program_names_the_attestation_an_instruction_reads() {
    let w = World::new();
    let program = w.choice().program;
    let p = &w.program;
    assert_eq!(p.attestation_for(&Instruction::Claim { sale: w.sale }), Some(program));
    assert_eq!(p.attestation_for(&Instruction::Close { sale: 99 }), None);
    assert_eq!(p.attestation_for(&Instruction::MissedKeyImage { sale: w.sale, one_time_key: [0; 32] }), None);
}

#[test]
fn a_partial_program_runs_on_the_records_it_loads() {
    use monero_lightclient::store::{run_loading, Partial};
    use std::collections::BTreeMap;

    let mut w = World::new();
    w.mine_to(w.sale().terms.start_height);
    let a = w.pay(XMR);
    let b = w.pay(XMR);
    w.mine(10);
    w.register(&a, ALICE).unwrap();
    let ix = w.register_ix(&b, ALICE);
    let attestation = w.attestation();
    let ctx = fundraise_core::Context { caller: acct(ALICE), now: w.now };

    // A client's dry run: the records the instruction needs, fetched as it asks.
    let stored: BTreeMap<Vec<u8>, Vec<u8>> = w.program.records().into_iter().map(|(k, v)| (k, v.unwrap())).collect();
    let head = w.program.head();
    let (out, partial, used) = run_loading(
        || fundraise_core::Program::partial(head.clone()),
        |k: &[u8]| Ok::<_, ()>(stored.get(k).cloned()),
        |p| p.execute(&ctx, ix.clone(), Some(&attestation)),
    )
    .unwrap();
    // The sale, the new contribution's slot and Alice's holding.
    assert_eq!(used.len(), 3, "{used:?}");
    let mut changes = Vec::new();
    partial.changes(&mut changes);

    // The same run on the whole state, and the same changes.
    let whole = w.exec(ALICE, ix).unwrap();
    assert_eq!(out.unwrap(), whole);
    let after: BTreeMap<Vec<u8>, Vec<u8>> = w.program.records().into_iter().map(|(k, v)| (k, v.unwrap())).collect();
    let mut applied = stored.clone();
    for (k, v) in changes {
        match v {
            Some(v) => applied.insert(k, v),
            None => applied.remove(&k),
        };
    }
    assert_eq!(applied, after);
    assert_eq!(partial.head(), w.program.head());
}
