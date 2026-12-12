//! An in-memory LEZ running the sale program and an attestation program as
//! the guests would, a synthetic Monero chain, and wallets: the module runs
//! against them unchanged.
//!
//! LEZ keeps each program's root and records as actor states. A message the
//! module sends is decoded and run as the sale program's guest runs it: the
//! caller must sign and declare its actor, every claimed record must hold
//! what the claim says and be declared, the attestation's root and records
//! read must be those stored and declared, the run must change only claimed
//! records, and every actor the token calls reach must be declared, signing
//! where a grant is lent. The token calls then move balances in a ledger.

#![allow(dead_code)]

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use fundraise_core::{
    monero::{
        attestation::{Attestation, AttestationConfig, PowMode, StallHistory},
        chain::HeaderChain,
        keys::Address,
        store::Partial,
        Hash,
    },
    AccountId, Effect, Piconero, SaleId, Terms,
};
use fundraise_program_types::{
    applies, record_account, state_account, Message, Root, State, TokenPrograms, Write, CLOCK_UNITS_PER_SECOND,
};
use monero_lightclient::sim::{random_key_image, SimChain, SimTx, SimTxBuilder, SimWallet, SIM_BLOCK_TIME};
use rand::{rngs::StdRng, SeedableRng};
use serde_json::{json, Value};
use xmr_fundraise_module::{Config, Evidence, Fundraise, Lez, Monero, ReceivedOutput, Result, Wallet};

pub const XMR: Piconero = 1_000_000_000_000;
pub const MS: u64 = CLOCK_UNITS_PER_SECOND;
pub const PROGRAM: AccountId = [0xA1; 32];
pub const ATTESTATION: AccountId = [0xA2; 32];
pub const TOKENS: TokenPrograms = TokenPrograms { token: [0x70; 32], ata: [0x71; 32] };
pub const TOKEN: AccountId = [0x30; 32];
pub const USD: AccountId = [0x31; 32];
pub const POOL: u128 = 1_000_000;
pub const BOND: u128 = 500_000;
/// The seller holds this many pools and bonds, to open several sales.
pub const FUNDS: u128 = 10;

pub const SELLER: AccountId = [1; 32];
pub const ALICE: AccountId = [10; 32];
pub const BOB: AccountId = [11; 32];
pub const WATCHER: AccountId = [20; 32];

/// Where tokens sit: an account's holding, a sale's escrow, or burned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holder {
    Account(AccountId),
    Escrow(SaleId),
    Burned,
}

/// Everything the module talks to.
pub struct Sim {
    pub chain: SimChain,
    pub config: AttestationConfig,
    pub stalls: StallHistory,
    pub rng: StdRng,
    /// LEZ time, milliseconds.
    pub now: Cell<u64>,
    /// `(account, program)` → actor state.
    pub accounts: BTreeMap<(AccountId, AccountId), Vec<u8>>,
    /// `(token, holder)` → balance.
    pub ledger: BTreeMap<(AccountId, Holder), u128>,
    /// Transactions mined, by hash, with their heights.
    pub txs: BTreeMap<Hash, (SimTx, u64)>,
    /// The seller's Monero wallet: the sale address is its standard address.
    pub seller: SimWallet,
    /// Messages LEZ took.
    pub sent: u64,
}

pub type World = Rc<RefCell<Sim>>;

impl Sim {
    /// LEZ with both programs initialized, the attestation following a fresh
    /// synthetic chain; the seller funded with the pool's and bond's tokens.
    pub fn new() -> World {
        Self::build(SimChain::new())
    }

    /// LEZ as [`Sim::new`] makes it, the attestation following `chain`, a
    /// light client of another chain (a regtest node's).
    pub fn following(chain: HeaderChain) -> World {
        let mut sim = SimChain::new();
        sim.chain = chain;
        Self::build(sim)
    }

    fn build(mut chain: SimChain) -> World {
        let mut rng = StdRng::seed_from_u64(3);
        let config = *Attestation::from_chain(chain.chain.clone(), PowMode::Unchecked, MS, 0).config();
        chain.chain = chain.chain.clone().with_attestation(config.hash());
        let now = (chain.chain.tip().timestamp + 1) * MS;
        let seller = SimWallet::random(&mut rng);
        let mut sim = Sim {
            chain,
            config,
            stalls: StallHistory::starting(0),
            rng,
            now: Cell::new(now),
            accounts: BTreeMap::new(),
            ledger: BTreeMap::new(),
            txs: BTreeMap::new(),
            seller,
            sent: 0,
        };
        let mut state = State::new();
        state.program.set_program_id(PROGRAM);
        let root = Root { head: state.program.head(), deployer: SELLER, tokens: TOKENS };
        sim.accounts.insert((state_account(&PROGRAM), PROGRAM), borsh::to_vec(&root).unwrap());
        sim.ledger.insert((TOKEN, Holder::Account(SELLER)), FUNDS * POOL);
        sim.ledger.insert((USD, Holder::Account(SELLER)), FUNDS * BOND);
        sim.sync();
        Rc::new(RefCell::new(sim))
    }

    /// The attestation program's state follows the chain: relayers submitted
    /// every header.
    pub fn sync(&mut self) {
        let a = self.attestation();
        self.accounts.retain(|(_, program), _| *program != ATTESTATION);
        self.accounts.insert((state_account(&ATTESTATION), ATTESTATION), borsh::to_vec(&a.head()).unwrap());
        for (key, value) in a.records() {
            self.accounts.insert((record_account(&ATTESTATION, &key), ATTESTATION), value.unwrap());
        }
    }

    pub fn attestation(&self) -> Attestation {
        Attestation::from_parts(self.config, self.stalls.clone(), self.chain.chain.clone())
    }

    pub fn tip_height(&self) -> u64 {
        self.chain.chain.tip().height
    }

    /// Mine `txs` in the next block; LEZ's clock follows.
    pub fn mine_txs(&mut self, txs: &[&SimTx]) {
        let hashes: Vec<Hash> = txs.iter().map(|t| t.hash).collect();
        self.chain.mine(&hashes);
        let height = self.tip_height();
        for t in txs {
            self.txs.insert(t.hash, ((*t).clone(), height));
        }
        self.now.set(self.now.get() + SIM_BLOCK_TIME * MS);
        self.sync();
    }

    pub fn mine(&mut self, n: u64) {
        for _ in 0..n {
            self.mine_txs(&[]);
        }
    }

    /// Mine empty blocks until the next is at `height`.
    pub fn mine_to(&mut self, height: u64) {
        while self.tip_height() + 1 < height {
            self.mine(1);
        }
    }

    /// Mine until LEZ's clock is past `t` (milliseconds).
    pub fn mine_past(&mut self, t: u64) {
        while self.now.get() <= t {
            self.mine(1);
        }
    }

    /// A buyer's payment of `amounts` to `to`, one output each, mined.
    pub fn pay_to(&mut self, to: Address, amounts: &[Piconero]) -> SimTx {
        let mut b = SimTxBuilder::new().spend(random_key_image(&mut self.rng));
        for a in amounts {
            b = b.pay(to, *a);
        }
        let tx = b.build(&mut self.rng);
        self.mine_txs(&[&tx]);
        tx
    }

    /// A buyer's payment of `amount` to the sale address, mined.
    pub fn pay(&mut self, amount: Piconero) -> SimTx {
        let to = self.seller.address();
        self.pay_to(to, &[amount])
    }

    /// The seller spending output 0 of `tx` back to itself, mined.
    pub fn respend(&mut self, tx: &SimTx) -> SimTx {
        let (ki, _) = self.seller.key_image_proof(tx, 0, &mut self.rng);
        let me = self.seller.address();
        let spend = SimTxBuilder::new().spend(ki).pay(me, XMR / 1000).build(&mut self.rng);
        self.mine_txs(&[&spend]);
        spend
    }

    /// Terms for a sale whose window starts 3 blocks above the tip and lasts
    /// 10, with 3 confirmations.
    pub fn terms(&self) -> Terms {
        let tip = self.tip_height();
        let (start, end, confirmations) = (tip + 3, tip + 12, 3);
        let blocks = end - tip + confirmations;
        Terms {
            address: self.seller.address(),
            start_height: start,
            end_height: end,
            min_confirmations: confirmations,
            min_contribution: XMR / 100,
            registration_deadline: self.now.get() + (blocks * SIM_BLOCK_TIME + 600) * MS,
            key_image_period: 3_600 * MS,
            report_period: 3_600 * MS,
            max_chain_lag: 7_200 * MS,
            stall_grace: 600 * MS,
            token: TOKEN,
            pool: POOL,
            bond_token: USD,
            bond: BOND,
            reporter_reward_bps: 500,
        }
    }

    pub fn balance(&self, token: AccountId, holder: Holder) -> u128 {
        self.ledger.get(&(token, holder)).copied().unwrap_or(0)
    }

    /// Run a message as the sale program's guest would.
    fn execute(&mut self, declared: &BTreeMap<(AccountId, AccountId), bool>, message: Message) -> Result<()> {
        let Message::Execute { caller, now, ix, claims, attestation } = message else {
            return Err("the module sends only Execute".into());
        };
        let declared_as = |account: AccountId, program: AccountId| declared.get(&(account, program)).copied();
        if declared_as(caller, PROGRAM) != Some(true) {
            return Err("the caller must sign and declare its actor under the program".into());
        }
        if now != self.now.get() {
            return Err("the message is dated off the clock".into());
        }
        let root_key = (state_account(&PROGRAM), PROGRAM);
        let mut root: Root = borsh::from_slice(&self.accounts[&root_key]).unwrap();
        let view = match &attestation {
            Some(a) => Some(a.view().map_err(|e| e.to_string())?),
            None => None,
        };
        let mut state = State::partial(root.head.clone(), view);
        for (i, c) in claims.iter().enumerate() {
            if i > 0 && claims[i - 1].key >= c.key {
                return Err("claims out of order".into());
            }
            let account = record_account(&PROGRAM, &c.key);
            if declared_as(account, PROGRAM).is_none() {
                return Err(format!("claimed record {:02x?} not declared", c.key));
            }
            if self.accounts.get(&(account, PROGRAM)) != c.value.as_ref() {
                return Err(format!("record {:02x?} does not hold what was claimed", c.key));
            }
            state.load(&c.key, c.value.as_deref()).map_err(|e| format!("{e:?}"))?;
        }
        state.make_strict();
        let ix = borsh::from_slice(&ix).map_err(|e| e.to_string())?;
        let out = state.execute(caller, now, ix).map_err(|e| format!("reverted: {e:?}"))?;
        // The attestation read: the sale's own, as stored, and declared.
        if let Some(consulted) = state.program.consulted() {
            if consulted != ATTESTATION {
                return Err("the run consulted another attestation".into());
            }
            let a = attestation.ok_or("the run consulted an attestation it was not given")?;
            if declared_as(state_account(&ATTESTATION), ATTESTATION).is_none()
                || self.accounts.get(&(state_account(&ATTESTATION), ATTESTATION)) != Some(&a.root)
            {
                return Err("the attestation's root is not what was claimed, or not declared".into());
            }
            for c in &a.claims {
                let account = record_account(&ATTESTATION, &c.key);
                if declared_as(account, ATTESTATION).is_none()
                    || self.accounts.get(&(account, ATTESTATION)) != c.value.as_ref()
                {
                    return Err("an attestation record is not what was claimed, or not declared".into());
                }
            }
        }
        // The token calls: every actor declared, signing where the plan says.
        let plan = root.tokens.effects(&PROGRAM, &out.effects);
        for d in plan.actors() {
            match declared_as(d.actor.account, d.actor.program) {
                Some(signs) if signs || !d.signer => {}
                _ => return Err(format!("token actor {:?} not declared as the plan needs", d.actor)),
            }
        }
        let mut ledger = self.ledger.clone();
        for e in &out.effects {
            let mut take = |token, from: Holder, amount: u128| -> Result<()> {
                let b = ledger.entry((token, from)).or_default();
                *b = b.checked_sub(amount).ok_or("insufficient balance")?;
                Ok(())
            };
            let (token, to, amount) = match *e {
                Effect::Lock { sale, token, from, amount } => {
                    take(token, Holder::Account(from), amount)?;
                    (token, Holder::Escrow(sale), amount)
                }
                Effect::Pay { sale, token, to, amount } => {
                    take(token, Holder::Escrow(sale), amount)?;
                    (token, Holder::Account(to), amount)
                }
                Effect::Burn { sale, token, amount } => {
                    take(token, Holder::Escrow(sale), amount)?;
                    (token, Holder::Burned, amount)
                }
            };
            *ledger.entry((token, to)).or_default() += amount;
        }
        // The writes, each to a claimed record.
        let writes = applies(&claims, &state).map_err(|k| format!("changed record {k:02x?} not claimed"))?;
        for (key, _, write) in writes {
            let account = (record_account(&PROGRAM, &key), PROGRAM);
            match write {
                Write::Keep => {}
                Write::Put(v) => {
                    self.accounts.insert(account, v);
                }
                Write::Delete => {
                    self.accounts.remove(&account);
                }
            }
        }
        root.head = state.program.head();
        self.accounts.insert(root_key, borsh::to_vec(&root).unwrap());
        self.ledger = ledger;
        self.sent += 1;
        Ok(())
    }
}

/// LEZ, as the module sees it.
pub struct MemLez(pub World);

impl Lez for MemLez {
    fn send(
        &self,
        accounts: Vec<String>,
        root: u64,
        signers: Vec<bool>,
        message: Vec<u8>,
        actor_programs: Vec<String>,
    ) -> Result<Value> {
        assert_eq!(accounts.len(), signers.len());
        assert_eq!(accounts.len(), actor_programs.len());
        let id = |s: &String| -> AccountId { hex::decode(s).unwrap().try_into().unwrap() };
        let mut declared = BTreeMap::new();
        for ((a, p), s) in accounts.iter().zip(&actor_programs).zip(&signers) {
            *declared.entry((id(a), id(p))).or_insert(false) |= *s;
        }
        let to = (id(&accounts[root as usize]), id(&actor_programs[root as usize]));
        if to != (state_account(&PROGRAM), PROGRAM) {
            return Err("messages go to the program's root".into());
        }
        let message: Message = borsh::from_slice(&message).map_err(|e| e.to_string())?;
        self.0.borrow_mut().execute(&declared, message)?;
        Ok(json!({ "success": true, "tx_hash": "00" }))
    }

    fn account(&self, id: &str) -> Result<Value> {
        let id: AccountId = xmr_fundraise_module::hash(id)?;
        let sim = self.0.borrow();
        let states: Vec<Value> = sim
            .accounts
            .iter()
            .filter(|((a, _), _)| *a == id)
            .map(|((_, p), data)| json!({ "program": hex::encode(p), "data": hex::encode(data) }))
            .collect();
        if states.is_empty() {
            return Ok(Value::Null);
        }
        Ok(json!({ "nonce": 0, "actor_states": states }))
    }

    fn now_ms(&self) -> Result<u64> {
        Ok(self.0.borrow().now.get())
    }
}

/// Monero, as the module sees it: the synthetic chain's transactions.
pub struct SimMonero(pub World);

impl Monero for SimMonero {
    fn evidence(&self, txid: &str) -> Result<Evidence> {
        let hash = xmr_fundraise_module::hash(txid)?;
        let sim = self.0.borrow();
        let (tx, height) = sim.txs.get(&hash).ok_or_else(|| format!("transaction {txid} not found"))?;
        Ok(Evidence { tx: tx.evidence.clone(), inclusion: sim.chain.prove(&hash), height: *height })
    }

    fn block_txids(&self, height: u64) -> Result<Vec<String>> {
        let sim = self.0.borrow();
        Ok(sim.txs.iter().filter(|(_, (_, h))| *h == height).map(|(hash, _)| hex::encode(hash)).collect())
    }
}

/// A buyer's wallet: it knows the keys of the payments it made.
pub struct BuyerWallet(pub World);

impl Wallet for BuyerWallet {
    fn tx_key(&self, txid: &str) -> Result<Vec<u8>> {
        let hash = xmr_fundraise_module::hash(txid)?;
        let sim = self.0.borrow();
        Ok(sim.txs.get(&hash).ok_or("the wallet did not send that transaction")?.0.tx_key.clone())
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        Ok(vec![])
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        Ok(vec![])
    }
}

/// The seller's wallet: the sale address's. `forgets` are outputs it has
/// not seen (not refreshed); `unsigned` key images it does not export.
pub struct SellerWallet {
    pub world: World,
    pub forgets: BTreeSet<Hash>,
    pub unsigned: BTreeSet<Hash>,
}

impl SellerWallet {
    fn outputs(&self) -> Vec<(ReceivedOutput, [u8; 64])> {
        let mut sim = self.world.borrow_mut();
        let me = sim.seller.address();
        let txs: Vec<SimTx> = sim.txs.values().map(|(t, _)| t.clone()).collect();
        let mut out = Vec::new();
        for tx in txs {
            for (i, payee) in tx.payees.iter().enumerate() {
                if *payee != me || self.forgets.contains(&tx.one_time_keys[i]) {
                    continue;
                }
                let seller = sim.seller.clone();
                let (key_image, proof) = seller.key_image_proof(&tx, i as u32, &mut sim.rng);
                let o = ReceivedOutput { one_time_key: tx.one_time_keys[i], key_image, amount: 0, spent: false };
                out.push((o, proof.to_bytes()));
            }
        }
        out
    }
}

impl Wallet for SellerWallet {
    fn tx_key(&self, _txid: &str) -> Result<Vec<u8>> {
        Err("the seller's wallet sent no payment".into())
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        Ok(self.outputs().into_iter().map(|(o, _)| o).collect())
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        Ok(self
            .outputs()
            .into_iter()
            .filter(|(o, _)| !self.unsigned.contains(&o.key_image))
            .map(|(o, sig)| (o.key_image, sig))
            .collect())
    }
}

pub fn config(account: AccountId) -> Config {
    config_with(account, PROGRAM)
}

pub fn config_with(account: AccountId, program: AccountId) -> Config {
    Config {
        network: "regtest".into(),
        program_id: hex::encode(program),
        state_account: String::new(),
        account: hex::encode(account),
    }
}

pub type Buyer = Fundraise<SimMonero, BuyerWallet, MemLez>;
pub type Seller = Fundraise<SimMonero, SellerWallet, MemLez>;

/// The module as a buyer (or anyone without a seller's wallet).
pub fn buyer(w: &World, account: AccountId) -> Buyer {
    Fundraise {
        monero: SimMonero(w.clone()),
        wallet: BuyerWallet(w.clone()),
        lez: MemLez(w.clone()),
        config: config(account),
    }
}

/// The module as the seller, with the sale address's wallet.
pub fn seller(w: &World) -> Seller {
    seller_with(w, BTreeSet::new(), BTreeSet::new())
}

pub fn seller_with(w: &World, forgets: BTreeSet<Hash>, unsigned: BTreeSet<Hash>) -> Seller {
    Fundraise {
        monero: SimMonero(w.clone()),
        wallet: SellerWallet { world: w.clone(), forgets, unsigned },
        lez: MemLez(w.clone()),
        config: config(SELLER),
    }
}

/// A sale opened by the seller through the module, with [`Sim::terms`].
pub fn open(w: &World) -> SaleId {
    let terms = w.borrow().terms();
    open_with(w, terms)
}

/// A sale opened by the seller through the module.
pub fn open_with(w: &World, terms: Terms) -> SaleId {
    let s = seller(w);
    let ix = s.open_sale(&ATTESTATION, [0; 32], terms).unwrap();
    match s.submit(&ix).unwrap() {
        fundraise_core::Returned::Sale(id) => id,
        other => panic!("{other:?}"),
    }
}

pub fn txid(tx: &SimTx) -> String {
    hex::encode(tx.hash)
}
