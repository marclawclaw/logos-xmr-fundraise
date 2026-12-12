//! A sale run as the program runs it: each message's records found by a
//! client's dry run, then loaded strictly from its claims, the attestation
//! read from its claims, and the changes applied record by record.

use std::collections::BTreeMap;

use fundraise_core::{contribution_message, AttestationChoice, Effect, Instruction, Piconero, Returned, SaleId, Terms};
use fundraise_program_types::{
    applies, dry_run, is_chain_key, AccountId, Claim, Root, State, TokenPrograms, Write, CLOCK_UNITS_PER_SECOND,
};
use monero_lightclient::{
    attestation::{Attestation, PowMode},
    chain::ChainView,
    sim::{random_key_image, SimChain, SimTx, SimTxBuilder, SimWallet, SIM_BLOCK_TIME},
    store::Partial,
};
use rand::{rngs::StdRng, SeedableRng};

const XMR: Piconero = 1_000_000_000_000;
const MS: u64 = CLOCK_UNITS_PER_SECOND;

/// LEZ as the programs see it: the sale program's root and records, and the
/// attestation's.
struct Lez {
    root: Root,
    records: BTreeMap<Vec<u8>, Vec<u8>>,
    chain: SimChain,
    attestation: Attestation,
    now: u64,
}

impl Lez {
    fn new() -> Self {
        let mut chain = SimChain::new();
        let now = (chain.chain.tip().timestamp + 1) * MS;
        let attestation = Attestation::from_chain(chain.chain.clone(), PowMode::Unchecked, MS, 0);
        chain.chain = chain.chain.clone().with_attestation(attestation.config_hash());
        let mut state = State::new();
        state.program.set_program_id([0xEE; 32]);
        let root = Root {
            head: state.program.head(),
            deployer: [1; 32],
            tokens: TokenPrograms { token: [2; 32], ata: [3; 32] },
        };
        let mut lez = Lez { root, records: BTreeMap::new(), chain, attestation, now };
        lez.sync();
        lez
    }

    /// The attestation follows the chain: relayers submitted every header.
    fn sync(&mut self) {
        self.attestation = Attestation::from_parts(
            *self.attestation.config(),
            self.attestation.stalls().clone(),
            self.chain.chain.clone(),
        );
    }

    fn mine(&mut self, txs: &[[u8; 32]]) {
        self.chain.mine(txs);
        self.now += SIM_BLOCK_TIME * MS;
        self.sync();
    }

    fn attestation_records(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.attestation.records().into_iter().map(|(k, v)| (k, v.unwrap())).collect()
    }

    /// A client's dry run, then the program's run on what the message
    /// carries; the program's writes applied. Returns what it returned and
    /// its effects, and how many records it claimed.
    fn send(&mut self, caller: AccountId, ix: Instruction) -> (Returned, Vec<Effect>, usize) {
        let chain_records = self.attestation_records();
        let head = self.attestation.head();
        let now = self.now;
        let records = &self.records;
        let fetch = |k: &[u8]| -> Result<Option<Vec<u8>>, ()> {
            Ok(if is_chain_key(k) { chain_records.get(k).cloned() } else { records.get(k).cloned() })
        };
        let run = dry_run(&self.root, Some(&head), fetch, |s| s.execute(caller, now, ix.clone())).unwrap();
        let client = run.out.clone().expect("the dry run accepts it");

        // The program: a strict state from the claims alone.
        let view = run.attestation.as_ref().map(|a| a.view().unwrap());
        assert_eq!(run.consulted.is_some(), view.is_some());
        let mut state = State::partial(self.root.head.clone(), view);
        for c in &run.claims {
            assert_eq!(self.records.get(&c.key), c.value.as_ref(), "a claim holds what the record holds");
            state.load(&c.key, c.value.as_deref()).unwrap();
        }
        if let Some(a) = &run.attestation {
            for Claim { key, value } in &a.claims {
                assert_eq!(chain_records.get(key), value.as_ref());
            }
        }
        state.make_strict();
        let out = state.execute(caller, now, ix).expect("the program accepts it");
        assert_eq!(out, client);
        for (key, expect, write) in applies(&run.claims, &state).unwrap() {
            assert_eq!(self.records.get(&key), expect.as_ref());
            match write {
                Write::Keep => {}
                Write::Put(v) => {
                    self.records.insert(key, v);
                }
                Write::Delete => {
                    self.records.remove(&key);
                }
            }
        }
        self.root.head = state.program.head();
        (out.value, out.effects, run.claims.len())
    }
}

#[test]
fn a_sale_runs_on_claimed_records() {
    let mut rng = StdRng::seed_from_u64(1);
    let mut lez = Lez::new();
    let seller = SimWallet::random(&mut rng);
    let tip = lez.chain.chain.tip().height;
    let terms = Terms {
        address: seller.address(),
        start_height: tip + 2,
        end_height: tip + 5,
        min_confirmations: 3,
        min_contribution: XMR / 100,
        registration_deadline: lez.now + 20 * SIM_BLOCK_TIME * MS,
        key_image_period: 3_600 * MS,
        report_period: 3_600 * MS,
        max_chain_lag: 7_200 * MS,
        stall_grace: 3_600 * MS,
        token: [7; 32],
        pool: 1_000,
        bond_token: [8; 32],
        bond: 500,
        reporter_reward_bps: 500,
    };
    let choice = AttestationChoice { program: [9; 32], config: lez.attestation.config_hash(), image_id: [0; 32] };
    let (sale, effects, claims) = lez.send([1; 32], Instruction::OpenSale { attestation: choice, terms });
    assert_eq!(sale, Returned::Sale(1));
    assert_eq!(effects.len(), 2);
    assert_eq!(claims, 1, "the new sale's record");
    let sale: SaleId = 1;

    lez.mine(&[]);
    let pay = |rng: &mut StdRng| -> SimTx {
        SimTxBuilder::new().spend(random_key_image(rng)).pay(seller.address(), XMR).build(rng)
    };
    let a = pay(&mut rng);
    lez.mine(&[a.hash]);
    for _ in 0..3 {
        lez.mine(&[]);
    }
    // The domain the sale's record holds.
    let source = fundraise_core::ChainSource::of(&choice, &lez.attestation, MS).unwrap();
    let domain = fundraise_core::sale_domain(&[0xEE; 32], &source, sale);
    let alice = [10; 32];
    let output = a.prove_output(0, &contribution_message(&domain, &alice), &mut rng);
    let register = Instruction::Register {
        sale,
        account: alice,
        tx: a.evidence.clone(),
        inclusion: lez.chain.prove(&a.hash),
        output,
    };
    let (registered, effects, claims) = lez.send([11; 32], register);
    assert_eq!(registered, Returned::Amount(u128::from(XMR)));
    assert!(effects.is_empty());
    assert_eq!(claims, 3, "the sale, the contribution, the holding");

    let (key_image, proof) = seller.key_image_proof(&a, 0, &mut rng);
    let ix = Instruction::RegisterKeyImage { sale, one_time_key: a.one_time_keys[0], key_image, proof };
    let (_, _, claims) = lez.send([1; 32], ix);
    assert_eq!(claims, 3, "the sale, the contribution, the key image");

    while lez.now <= terms.registration_deadline {
        lez.mine(&[]);
    }
    let (got, effects, _) = lez.send(alice, Instruction::Claim { sale });
    assert_eq!(got, Returned::Amount(1_000));
    assert_eq!(effects, vec![Effect::Pay { sale, token: [7; 32], to: alice, amount: 1_000 }]);
    assert_eq!(lez.attestation.attestation(), choice.config);
}
