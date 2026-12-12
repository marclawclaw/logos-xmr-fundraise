#![allow(dead_code)]

use fundraise_core::{
    contribution_message, AccountId, Amount, AttestationChoice, Context, Effect, Error, Instruction, Outcome, Piconero,
    Program, Returned, Sale, SaleId, Terms, Time,
};
use monero_lightclient::{
    attestation::{Attestation, AttestationConfig, PowMode, StallHistory},
    chain::ChainView,
    keys::Address,
    sim::{random_key_image, SimChain, SimTx, SimTxBuilder, SimWallet, SIM_BLOCK_TIME},
    Hash,
};
use rand::{rngs::StdRng, SeedableRng};

pub const XMR: Piconero = 1_000_000_000_000;
pub const POOL: Amount = 1_000_000;
pub const BOND: Amount = 500_000;
/// The reporter gets 5% of a burned bond.
pub const REWARD_BPS: u32 = 500;
pub const HOUR: Time = 3600;

pub const SELLER: u8 = 1;
pub const ALICE: u8 = 10;
pub const BOB: u8 = 11;
pub const CAROL: u8 = 12;
pub const WATCHER: u8 = 20;
pub const TOKEN: u8 = 30;
pub const USD: u8 = 31;

pub fn acct(n: u8) -> AccountId {
    [n; 32]
}

/// A sale on a synthetic chain, read through an attestation of it, with the
/// program on a clock of seconds that follows the chain's tip.
pub struct World {
    pub program: Program,
    pub chain: SimChain,
    pub config: AttestationConfig,
    /// The attestation's stalls, as the program is told them.
    pub stalls: StallHistory,
    pub rng: StdRng,
    pub now: Time,
    /// The seller's wallet: the sale address is its standard address.
    pub seller: SimWallet,
    pub sale: SaleId,
}

impl World {
    /// The chain and the program, no sale yet.
    pub fn bare() -> Self {
        let mut rng = StdRng::seed_from_u64(7);
        let mut chain = SimChain::new();
        let config = *Attestation::from_chain(chain.chain.clone(), PowMode::Unchecked, 1, 0).config();
        chain.chain = chain.chain.clone().with_attestation(config.hash());
        let now = chain.chain.tip().timestamp + 1;
        let mut program = Program::new(1);
        program.set_program_id([0xEE; 32]);
        let seller = SimWallet::random(&mut rng);
        World { program, chain, config, stalls: StallHistory::starting(0), rng, now, seller, sale: 0 }
    }

    /// A sale opened by `SELLER` with [`World::terms`].
    pub fn new() -> Self {
        let mut w = Self::bare();
        let terms = w.terms();
        w.sale = w.open(terms).expect("opens");
        w
    }

    pub fn tip_height(&self) -> u64 {
        self.chain.chain.tip().height
    }

    /// Terms for a sale whose window starts 10 blocks above the tip and
    /// lasts 31 blocks, with 10 confirmations, registration closing an hour
    /// after the window's last block is confirmed.
    pub fn terms(&self) -> Terms {
        let start = self.tip_height() + 10;
        let end = start + 30;
        let confirmations = 10;
        let blocks = end - self.tip_height() + confirmations;
        Terms {
            address: self.seller.address(),
            start_height: start,
            end_height: end,
            min_confirmations: confirmations,
            min_contribution: XMR / 100,
            registration_deadline: self.now + blocks * SIM_BLOCK_TIME + HOUR,
            key_image_period: 2 * HOUR,
            report_period: 6 * HOUR,
            max_chain_lag: 2 * HOUR,
            stall_grace: HOUR,
            token: acct(TOKEN),
            pool: POOL,
            bond_token: acct(USD),
            bond: BOND,
            reporter_reward_bps: REWARD_BPS,
        }
    }

    pub fn choice(&self) -> AttestationChoice {
        AttestationChoice { program: self.chain.chain.attestation(), config: self.config.hash(), image_id: [0; 32] }
    }

    pub fn attestation(&self) -> Attestation {
        Attestation::from_parts(self.config, self.stalls.clone(), self.chain.chain.clone())
    }

    /// Run `ix` as `who`, with the attestation.
    pub fn exec(&mut self, who: u8, ix: Instruction) -> Result<Outcome<Returned>, Error> {
        let a = self.attestation();
        self.program.execute(&Context { caller: acct(who), now: self.now }, ix, Some(&a))
    }

    pub fn open(&mut self, terms: Terms) -> Result<SaleId, Error> {
        let attestation = self.choice();
        match self.exec(SELLER, Instruction::OpenSale { attestation, terms })?.value {
            Returned::Sale(id) => Ok(id),
            other => panic!("open returned {other:?}"),
        }
    }

    pub fn sale(&self) -> Sale {
        *self.program.fundraise.sale(self.sale).expect("the sale")
    }

    /// Mine `n` empty blocks; the clock follows.
    pub fn mine(&mut self, n: u64) {
        self.chain.mine_empty(n);
        self.now += n * SIM_BLOCK_TIME;
    }

    /// Mine empty blocks until the next one is at `height`.
    pub fn mine_to(&mut self, height: u64) {
        let tip = self.tip_height();
        assert!(height > tip, "the chain is already past {height}");
        self.mine(height - tip - 1);
    }

    /// Mine `tx` in the next block; the clock follows.
    pub fn mine_tx(&mut self, tx: &SimTx) {
        self.chain.mine(&[tx.hash]);
        self.now += SIM_BLOCK_TIME;
    }

    /// A payment of `amount` to `to`, from a buyer's random input.
    pub fn payment_to(&mut self, to: Address, amount: Piconero) -> SimTx {
        let ki = random_key_image(&mut self.rng);
        SimTxBuilder::new().spend(ki).pay(to, amount).build(&mut self.rng)
    }

    /// A payment of `amount` to the sale address, mined in the next block.
    pub fn pay(&mut self, amount: Piconero) -> SimTx {
        let tx = self.payment_to(self.seller.address(), amount);
        self.mine_tx(&tx);
        tx
    }

    /// The domain of the world's sale.
    pub fn domain(&self) -> Hash {
        self.sale().domain
    }

    /// The `Register` of output 0 of `tx` for `account`, with a proof naming it.
    pub fn register_ix(&mut self, tx: &SimTx, account: u8) -> Instruction {
        let message = contribution_message(&self.domain(), &acct(account));
        let output = tx.prove_output(0, &message, &mut self.rng);
        Instruction::Register {
            sale: self.sale,
            account: acct(account),
            tx: tx.evidence.clone(),
            inclusion: self.chain.prove(&tx.hash),
            output,
        }
    }

    /// Register output 0 of `tx` for `account`, sent by `account`.
    pub fn register(&mut self, tx: &SimTx, account: u8) -> Result<u128, Error> {
        let ix = self.register_ix(tx, account);
        amount(self.exec(account, ix)?)
    }

    /// The seller's key image of output 0 of `tx`, with its proof.
    pub fn key_image_ix(&mut self, tx: &SimTx) -> Instruction {
        let (key_image, proof) = self.seller.key_image_proof(tx, 0, &mut self.rng);
        Instruction::RegisterKeyImage { sale: self.sale, one_time_key: tx.one_time_keys[0], key_image, proof }
    }

    pub fn register_key_image(&mut self, tx: &SimTx) -> Result<(), Error> {
        let ix = self.key_image_ix(tx);
        self.exec(SELLER, ix).map(|_| ())
    }

    /// The key image of output 0 of `tx`, received by the seller.
    pub fn key_image_of(&mut self, tx: &SimTx) -> Hash {
        self.seller.key_image_proof(tx, 0, &mut self.rng).0
    }

    /// A transaction of the seller's spending output 0 of `tx` back to itself.
    pub fn respend(&mut self, tx: &SimTx, amount: Piconero) -> SimTx {
        let ki = self.key_image_of(tx);
        let me = self.seller.address();
        SimTxBuilder::new().spend(ki).pay(me, amount).build(&mut self.rng)
    }

    pub fn report_spend(&mut self, who: u8, spend: &SimTx) -> Result<Outcome<Returned>, Error> {
        let ix = Instruction::ReportSpend {
            sale: self.sale,
            tx: spend.evidence.clone(),
            inclusion: self.chain.prove(&spend.hash),
        };
        self.exec(who, ix)
    }

    pub fn call(&mut self, who: u8, ix: impl FnOnce(SaleId) -> Instruction) -> Result<Outcome<Returned>, Error> {
        let ix = ix(self.sale);
        self.exec(who, ix)
    }

    pub fn claim(&mut self, who: u8) -> Result<Outcome<Returned>, Error> {
        self.call(who, |sale| Instruction::Claim { sale })
    }

    /// Mine past the window and its confirmations, then let the clock pass
    /// `R` with the chain current.
    pub fn finish_window(&mut self) {
        let end = self.sale().terms.end_height;
        let confirmations = self.sale().terms.min_confirmations;
        if self.tip_height() < end + confirmations {
            self.mine(end + confirmations - self.tip_height());
        }
        let r = self.sale().terms.registration_deadline;
        while self.now <= r {
            self.mine(1);
        }
    }

    /// Mine until the clock is past `t`.
    pub fn mine_past(&mut self, t: Time) {
        while self.now <= t {
            self.mine(1);
        }
    }
}

pub fn amount(o: Outcome<Returned>) -> Result<u128, Error> {
    match o.value {
        Returned::Amount(a) => Ok(a),
        other => panic!("expected an amount, got {other:?}"),
    }
}

/// The tokens `o` pays `to`.
pub fn paid(o: &Outcome<Returned>, to: u8) -> Amount {
    o.effects
        .iter()
        .map(|e| {
            if let Effect::Pay { to: t, amount, .. } = e {
                if *t == acct(to) {
                    *amount
                } else {
                    0
                }
            } else {
                0
            }
        })
        .sum()
}

/// The tokens `o` burns.
pub fn burned(o: &Outcome<Returned>) -> Amount {
    o.effects.iter().map(|e| if let Effect::Burn { amount, .. } = e { *amount } else { 0 }).sum()
}
