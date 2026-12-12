//! Records the messages of sales run on a synthetic Monero chain, as a
//! client's dry run builds them, then runs the cycle guest on them in the
//! RISC Zero executor and prints what each costs against LEZ's cap of 10M
//! cycles per transaction.

use std::collections::BTreeMap;

use fundraise_core::{
    contribution_message, sale_domain, AttestationChoice, ChainSource, Instruction, Piconero, Returned, SaleId, Terms,
};
use fundraise_methods::CYCLES_ELF;
use fundraise_program_types::{
    applies, dry_run, is_chain_key, AccountId, Message, Root, State, TokenPrograms, Write, CLOCK_UNITS_PER_SECOND,
};
use rand::{rngs::StdRng, SeedableRng};
use risc0_zkvm::{default_executor, ExecutorEnv};
use zxmr_monero::{
    attestation::{Attestation, PowMode},
    sim::{random_key_image, SimChain, SimTx, SimTxBuilder, SimWallet, SIM_BLOCK_TIME},
};

include!("../../step.rs");

const XMR: Piconero = 1_000_000_000_000;
const MS: u64 = CLOCK_UNITS_PER_SECOND;
const PROGRAM: AccountId = [0xEE; 32];
const SELLER: AccountId = [1; 32];
const ALICE: AccountId = [10; 32];
const BOB: AccountId = [11; 32];
const WATCHER: AccountId = [20; 32];

/// LEZ as the programs see it, recording each message it runs.
struct Lez {
    root: Root,
    records: BTreeMap<Vec<u8>, Vec<u8>>,
    chain: SimChain,
    attestation: Attestation,
    now: u64,
    rng: StdRng,
    seller: SimWallet,
    choice: AttestationChoice,
    steps: Vec<Step>,
}

impl Lez {
    fn new() -> Self {
        let mut rng = StdRng::seed_from_u64(5);
        let mut chain = SimChain::new();
        let now = (chain.chain.tip().timestamp + 1) * MS;
        let attestation = Attestation::from_chain(chain.chain.clone(), PowMode::Unchecked, MS, 0);
        chain.chain = chain.chain.clone().with_attestation(attestation.config_hash());
        let mut state = State::new();
        state.program.set_program_id(PROGRAM);
        let root = Root {
            head: state.program.head(),
            deployer: SELLER,
            tokens: TokenPrograms { token: [2; 32], ata: [3; 32] },
        };
        let choice = AttestationChoice { program: [9; 32], config: attestation.config_hash(), image_id: [0; 32] };
        let seller = SimWallet::random(&mut rng);
        let mut lez = Lez {
            root,
            records: BTreeMap::new(),
            chain,
            attestation,
            now,
            rng,
            seller,
            choice,
            steps: Vec::new(),
        };
        lez.sync();
        lez
    }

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

    fn mine_past(&mut self, t: u64) {
        while self.now <= t {
            self.mine(&[]);
        }
    }

    /// Run `ix` as `caller` as the program would, recording the message
    /// under `name`.
    fn send(&mut self, name: &str, caller: AccountId, ix: Instruction) -> Returned {
        let chain_records: BTreeMap<Vec<u8>, Vec<u8>> =
            self.attestation.records().into_iter().map(|(k, v)| (k, v.unwrap())).collect();
        let head = self.attestation.head();
        let now = self.now;
        let records = &self.records;
        let fetch = |k: &[u8]| -> Result<Option<Vec<u8>>, ()> {
            Ok(if is_chain_key(k) { chain_records.get(k).cloned() } else { records.get(k).cloned() })
        };
        let run = dry_run(&self.root, Some(&head), fetch, |s| s.execute(caller, now, ix.clone())).unwrap();
        let out = run.out.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let message = Message::Execute { caller, now, ix: borsh::to_vec(&ix).unwrap(), claims: run.claims, attestation: run.attestation };
        self.steps.push(Step {
            name: name.into(),
            program: PROGRAM,
            root: borsh::to_vec(&self.root).unwrap(),
            message: borsh::to_vec(&message).unwrap(),
        });
        let Message::Execute { claims, .. } = message else { unreachable!() };
        for (key, _, write) in applies(&claims, &run.state).unwrap() {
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
        self.root.head = run.state.program.head();
        out.value
    }

    /// A sale with its window starting at the next block.
    fn open(&mut self) -> (SaleId, Terms) {
        let tip = self.chain.chain.tip().height;
        let terms = Terms {
            address: self.seller.address(),
            start_height: tip + 1,
            end_height: tip + 20,
            min_confirmations: 10,
            min_contribution: XMR / 100,
            registration_deadline: self.now + 40 * SIM_BLOCK_TIME * MS,
            key_image_period: 2 * 3_600 * MS,
            report_period: 6 * 3_600 * MS,
            max_chain_lag: 2 * 3_600 * MS,
            stall_grace: 3_600 * MS,
            token: [7; 32],
            pool: 1_000_000,
            bond_token: [8; 32],
            bond: 500_000,
            reporter_reward_bps: 500,
        };
        let ix = Instruction::OpenSale { attestation: self.choice, terms };
        let Returned::Sale(sale) = self.send("OpenSale", SELLER, ix) else { panic!() };
        (sale, terms)
    }

    /// A payment of `amounts` to the sale address, mined, then confirmed.
    fn pay(&mut self, amounts: &[Piconero]) -> SimTx {
        let mut b = SimTxBuilder::new().spend(random_key_image(&mut self.rng));
        for a in amounts {
            b = b.pay(self.seller.address(), *a);
        }
        let tx = b.build(&mut self.rng);
        self.mine(&[tx.hash]);
        tx
    }

    fn confirm(&mut self) {
        for _ in 0..10 {
            self.mine(&[]);
        }
    }

    fn register(&mut self, name: &str, sale: SaleId, tx: &SimTx, index: u32, account: AccountId) {
        let source = ChainSource::of(&self.choice, &self.attestation, MS).unwrap();
        let domain = sale_domain(&PROGRAM, &source, sale);
        let output = tx.prove_output(index, &contribution_message(&domain, &account), &mut self.rng);
        let ix = Instruction::Register {
            sale,
            account,
            tx: tx.evidence.clone(),
            inclusion: self.chain.prove(&tx.hash),
            output,
        };
        self.send(name, account, ix);
    }

    fn key_image(&mut self, name: &str, sale: SaleId, tx: &SimTx, index: u32) {
        let (key_image, proof) = self.seller.key_image_proof(tx, index, &mut self.rng);
        let ix = Instruction::RegisterKeyImage { sale, one_time_key: tx.one_time_keys[index as usize], key_image, proof };
        self.send(name, SELLER, ix);
    }
}

/// Every instruction, over four sales.
fn steps() -> Vec<Step> {
    let mut lez = Lez::new();

    // A sale that runs to the end.
    let (sale, terms) = lez.open();
    let a = lez.pay(&[XMR]);
    let b = lez.pay(&[2 * XMR, 3 * XMR]);
    lez.confirm();
    lez.register("Register (first of a sale)", sale, &a, 0, ALICE);
    lez.register("Register", sale, &b, 0, BOB);
    lez.register("Register (second output of a tx)", sale, &b, 1, BOB);
    lez.key_image("RegisterKeyImage", sale, &a, 0);
    lez.key_image("RegisterKeyImage (2)", sale, &b, 0);
    lez.key_image("RegisterKeyImage (3)", sale, &b, 1);
    lez.mine_past(terms.registration_deadline);
    lez.send("Close", WATCHER, Instruction::Close { sale });
    lez.send("Claim", ALICE, Instruction::Claim { sale });
    lez.send("Claim (2)", BOB, Instruction::Claim { sale });
    lez.mine_past(terms.registration_deadline + terms.key_image_period + terms.report_period);
    lez.send("ReleaseBond", WATCHER, Instruction::ReleaseBond { sale });

    // A sale whose seller spends early.
    let (sale, _) = lez.open();
    let c = lez.pay(&[XMR]);
    lez.confirm();
    lez.register("Register (another sale)", sale, &c, 0, ALICE);
    lez.key_image("RegisterKeyImage (another sale)", sale, &c, 0);
    let (ki, _) = lez.seller.key_image_proof(&c, 0, &mut lez.rng);
    let me = lez.seller.address();
    let spend = SimTxBuilder::new().spend(ki).pay(me, XMR / 2).build(&mut lez.rng);
    lez.mine(&[spend.hash]);
    lez.confirm();
    let ix = Instruction::ReportSpend { sale, tx: spend.evidence.clone(), inclusion: lez.chain.prove(&spend.hash) };
    lez.send("ReportSpend", WATCHER, ix);

    // A sale whose seller misses a key image.
    let (sale, terms) = lez.open();
    let d = lez.pay(&[XMR]);
    lez.confirm();
    lez.register("Register (third sale)", sale, &d, 0, ALICE);
    lez.mine_past(lez.now + terms.key_image_period);
    lez.send("MissedKeyImage", WATCHER, Instruction::MissedKeyImage { sale, one_time_key: d.one_time_keys[0] });

    // A sale nobody pays.
    let (sale, terms) = lez.open();
    lez.mine_past(terms.registration_deadline);
    lez.send("ReclaimPool", WATCHER, Instruction::ReclaimPool { sale });

    lez.steps
}

fn main() {
    let steps = steps();
    let sizes: Vec<(usize, usize, usize)> = steps
        .iter()
        .map(|s| {
            let Ok(Message::Execute { claims, attestation, .. }) = borsh::from_slice(&s.message) else { panic!() };
            (claims.len(), attestation.map_or(0, |a| a.claims.len()), s.message.len())
        })
        .collect();
    let input = borsh::to_vec(&steps).unwrap();
    let env = ExecutorEnv::builder().write(&input).unwrap().build().unwrap();
    let info = default_executor().execute(env, CYCLES_ELF).unwrap();
    let out: Vec<(String, u64)> = info.journal.decode().unwrap();
    println!("| Message | Cycles | Records claimed | Attestation records read | Message bytes |");
    println!("|---|---:|---:|---:|---:|");
    for ((name, cycles), (claims, read, bytes)) in out.iter().zip(&sizes) {
        println!("| {name} | {cycles} | {claims} | {read} | {bytes} |");
    }
    println!("\nwhole run, with reading the input: {} cycles", info.cycles());
}
