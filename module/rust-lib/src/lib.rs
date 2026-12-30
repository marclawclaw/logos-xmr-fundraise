//! `xmr_fundraise_module`: the Logos core module for the XMR fundraise.
//!
//! It turns what a Monero wallet and node know into the evidence the sale
//! program checks, and submits instructions to the program on LEZ:
//!
//! * from Monero ([`Monero`]: `monero_node_module` through [`NodeMonero`]):
//!   transactions and their inclusion proofs;
//! * from the wallet ([`Wallet`]: `phi_monero_wallet_core_module`,
//!   marclawclaw's fork): a buyer's transaction keys for payment
//!   proofs, and the seller's received outputs and signed key images. A
//!   payment's transaction key may also be given, for a payment from another
//!   wallet;
//! * to LEZ ([`Lez`]: the `lez_core` module): [`Instruction`]s for the program,
//!   sent with the records they claim, the attestation state they read and the
//!   token accounts they reach ([`Fundraise::submit`]), and reads of the
//!   program's root and records.
//!
//! [`Fundraise`] holds the three and the [`Config`]. It is pure: the Logos glue
//! (behind the default `logos_module` feature) implements the traits with the
//! generated module clients, and the tests implement them with a synthetic
//! chain, or a regtest node and `monero-wallet-rpc`, and the programs held in
//! memory.
//!
//! The structure is zXMR's `zxmr_module`'s.

use fundraise_core::{
    contribution_message,
    monero::{
        block::InclusionProof,
        key_image::KeyImageProof,
        keys::{Address, Network},
        payment::OutputProof,
        tx::{Tx, TxEvidence},
        Hash,
    },
    AccountId, AttestationChoice, Contribution, Holding, Instruction, Program, Returned, Sale, SaleId, Terms,
};
use fundraise_program_types::{
    attestation::AttestationHead, dry_run, is_chain_key, record_account, state_account, DryRun, Message, Root, State,
};
use rand::rngs::OsRng;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

pub mod view;
pub mod wallet;

#[cfg(feature = "logos_module")]
mod glue;

pub use wallet::{ReceivedOutput, Wallet};

/// Errors cross the module boundary as text.
pub type Result<T> = std::result::Result<T, String>;

/// A monerod, through `monero_node_module`'s escape hatches.
pub trait Node {
    /// A `/json_rpc` method; returns its `result`.
    fn json_rpc(&self, method: &str, params: Value) -> Result<Value>;
    /// Another endpoint (`/get_transactions`, say); returns the reply.
    fn endpoint(&self, path: &str, body: Value) -> Result<Value>;
}

/// A transaction and the proof that it is in a block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// The pruned transaction.
    pub tx: TxEvidence,
    /// Its place in the block.
    pub inclusion: InclusionProof,
    /// The block's height.
    pub height: u64,
}

/// What the module reads of Monero.
pub trait Monero {
    /// A transaction in a block, with its inclusion proof.
    fn evidence(&self, txid: &str) -> Result<Evidence>;
    /// The hashes of the transactions in the block at `height`, the miner's
    /// left out, as hex.
    fn block_txids(&self, height: u64) -> Result<Vec<String>>;
}

/// [`Monero`] read from a monerod ([`Node`]).
pub struct NodeMonero<N>(pub N);

impl<N: Node> Monero for NodeMonero<N> {
    fn block_txids(&self, height: u64) -> Result<Vec<String>> {
        let r = self.0.json_rpc("get_block", serde_json::json!({ "height": height }))?;
        Ok(r["tx_hashes"]
            .as_array()
            .map(|a| a.iter().filter_map(|h| h.as_str().map(str::to_owned)).collect())
            .unwrap_or_default())
    }

    fn evidence(&self, txid: &str) -> Result<Evidence> {
        let tx_hash = hash(txid)?;
        let r = self.0.endpoint("/get_transactions", serde_json::json!({ "txs_hashes": [txid] }))?;
        let t = r["txs"].get(0).ok_or_else(|| format!("transaction {txid} not found"))?;
        if t["in_pool"].as_bool() == Some(true) {
            return Err(format!("transaction {txid} is not in a block yet"));
        }
        let blob = hex::decode(str_field(t, "as_hex")?).map_err(|e| e.to_string())?;
        let tx = TxEvidence::from_full_tx(&blob).map_err(|e| format!("{e:?}"))?;
        if parse(&tx)?.hash != tx_hash {
            return Err("the node returned another transaction".into());
        }
        let height = u64_field(t, "block_height")?;
        let r = self.0.json_rpc("get_block", serde_json::json!({ "height": height }))?;
        let blob = hex::decode(str_field(&r, "blob")?).map_err(|e| e.to_string())?;
        let block = monero_oxide::block::Block::read(&mut blob.as_slice()).map_err(|e| e.to_string())?;
        let mut leaves = vec![block.miner_transaction().hash()];
        leaves.extend_from_slice(&block.transactions);
        let inclusion = InclusionProof::from_leaves(block.header.serialize(), &leaves, &tx_hash)
            .ok_or("the transaction is not in its block")?;
        Ok(Evidence { tx, inclusion, height })
    }
}

/// LEZ, through the `lez_core` module.
pub trait Lez {
    /// Send a public transaction: `message` delivered to the actor at
    /// `accounts[root]`, each account acting under the program in
    /// `actor_programs` at the same index.
    fn send(
        &self,
        accounts: Vec<String>,
        root: u64,
        signers: Vec<bool>,
        message: Vec<u8>,
        actor_programs: Vec<String>,
    ) -> Result<Value>;
    /// A public account as `get_account_public` returns it:
    /// `{ nonce, actor_states: [{ program, data }] }`, hex. A missing account
    /// is `Ok(Value::Null)`.
    fn account(&self, id: &str) -> Result<Value>;
    /// The time to date a message with, in milliseconds: the wall clock
    /// [`CLOCK_MARGIN_MS`] back, so the block that includes it is stamped
    /// after it.
    fn now_ms(&self) -> Result<u64> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?;
        Ok(u64::try_from(now.as_millis()).map_err(|e| e.to_string())?.saturating_sub(CLOCK_MARGIN_MS))
    }
}

/// How far behind the wall clock the module dates a message. The program
/// accepts it in blocks stamped within two minutes after that time.
pub const CLOCK_MARGIN_MS: u64 = 5_000;

/// What the module is pointed at. Persisted by the glue.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// `mainnet`, `stagenet`, `testnet` or `regtest`: the node's network and
    /// the addresses expected.
    pub network: String,
    /// The sale program, as hex.
    pub program_id: String,
    /// The program's root account, as hex; empty to derive it from
    /// `program_id` ([`state_account`]).
    pub state_account: String,
    /// The LEZ account this module acts as: it signs and pays, and it is the
    /// caller the program sees. Hex.
    pub account: String,
}

impl Config {
    /// The address network: regtest uses mainnet addresses.
    pub fn network(&self) -> Result<Network> {
        match self.network.as_str() {
            "mainnet" | "regtest" => Ok(Network::Mainnet),
            "stagenet" => Ok(Network::Stagenet),
            "testnet" => Ok(Network::Testnet),
            other => Err(format!("unknown network {other:?}")),
        }
    }

    /// The caller's account id.
    pub fn account_id(&self) -> Result<AccountId> {
        hash(&self.account).map_err(|e| format!("account: {e}"))
    }

    /// The program's account.
    pub fn program(&self) -> Result<AccountId> {
        hash(&self.program_id).map_err(|e| format!("program id: {e}"))
    }

    /// The program's state account.
    pub fn state_account(&self) -> Result<AccountId> {
        if !self.state_account.is_empty() {
            return hash(&self.state_account).map_err(|e| format!("state account: {e}"));
        }
        Ok(state_account(&self.program()?))
    }

    /// Check the config is usable: a known network, the program and the
    /// account as 32-byte hex.
    pub fn check(&self) -> Result<()> {
        self.network()?;
        self.program()?;
        self.state_account()?;
        self.account_id()?;
        Ok(())
    }
}

/// Where a sale stands, as the module reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The sale's record.
    pub sale: Sale,
    /// Its phase: `upcoming` (its attestation's tip is below `A`), `window`
    /// (from `A` to `B`), `registration` (past `B`, registration open),
    /// `closed` (the total is final; claims).
    pub phase: &'static str,
    /// The tip height of the sale's attestation.
    pub tip_height: u64,
    /// The tip's timestamp, in seconds.
    pub tip_timestamp: u64,
    /// The account asked about, its holding, and the tokens it gets at the
    /// total registered so far (final once closed).
    pub account: AccountId,
    /// Its holding, if it has one.
    pub holding: Option<Holding>,
    /// Its share of the pool at the current total.
    pub share: Option<u128>,
}

/// The program's root as JSON can carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RootView {
    /// The sales' globals.
    pub head: fundraise_core::ProgramHead,
    /// Who initialized the program.
    pub deployer: AccountId,
    /// The token program it calls.
    pub token_program: AccountId,
    /// The ATA program it calls.
    pub ata_program: AccountId,
}

impl From<&Root> for RootView {
    fn from(r: &Root) -> Self {
        RootView {
            head: r.head.clone(),
            deployer: r.deployer,
            token_program: r.tokens.token,
            ata_program: r.tokens.ata,
        }
    }
}

/// A call's success, `{ ok: true, result }`, as a JSON string.
pub fn ok(result: Value) -> String {
    serde_json::json!({ "ok": true, "result": result }).to_string()
}

/// A call's failure, `{ ok: false, error }`, as a JSON string.
pub fn err(msg: impl std::fmt::Display) -> String {
    serde_json::json!({ "ok": false, "error": msg.to_string() }).to_string()
}

/// A call's outcome as a JSON string, its result as [`view`] writes it
/// (addresses on `network`).
pub fn reply<T: Serialize>(r: Result<T>, network: Option<Network>) -> String {
    match r.and_then(|v| view::to_json(&v, network)) {
        Ok(v) => ok(v),
        Err(e) => err(e),
    }
}

/// A transaction spending an output registered to a sale, its key image
/// registered: [`Fundraise::report_spend`] burns the bond with it if it is at
/// or below the window's end and confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Spend {
    /// The spending transaction, as hex.
    pub txid: String,
    /// Its block's height.
    pub height: u64,
    /// The registered key image it spends.
    pub key_image: Hash,
    /// The output it spends.
    pub one_time_key: Hash,
}

/// A page of sales, and the number the next sale will get.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SalesView {
    /// The sales, in order.
    pub sales: Vec<Sale>,
    /// The number the next sale will get: sales run from 1 to `next - 1`.
    pub next: SaleId,
}

/// The most blocks [`Fundraise::scan_spends`] reads in one call.
pub const MAX_SCAN_BLOCKS: u64 = 1_000;

/// The most sales [`Fundraise::sales`] returns in one call.
pub const MAX_SALES: u64 = 100;

/// What [`Fundraise::key_images`] found for a sale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyImages {
    /// One `RegisterKeyImage` per registered output of the sale the wallet
    /// holds whose key image is not registered yet.
    pub instructions: Vec<Instruction>,
    /// How many of the sale's registered outputs await their key image, on
    /// LEZ: more than `instructions` means the wallet does not know some
    /// (refresh it).
    pub awaiting: u64,
}

/// The module's logic over Monero, a wallet and LEZ.
pub struct Fundraise<M, W, L> {
    /// Monero.
    pub monero: M,
    /// The wallet: a buyer's, for its transaction keys; the seller's, for its
    /// key images.
    pub wallet: W,
    /// LEZ.
    pub lez: L,
    /// Where things are.
    pub config: Config,
}

impl<M: Monero, W: Wallet, L: Lez> Fundraise<M, W, L> {
    // ------------------------------------------------------------- reads

    /// The program's root: the sales' globals and the token programs.
    pub fn root(&self) -> Result<Root> {
        let program = self.config.program()?;
        let data =
            self.actor_state(&self.config.state_account()?, &program)?.ok_or("the program is not initialized")?;
        borsh::from_slice(&data).map_err(|e| format!("program root: {e}"))
    }

    /// The root of the attestation program `attestation`: its chain's tip,
    /// its published config and its stall history.
    pub fn attestation_head(&self, attestation: &AccountId) -> Result<AttestationHead> {
        let data = self
            .actor_state(&state_account(attestation), attestation)?
            .ok_or_else(|| format!("attestation {} is not initialized", hex::encode(attestation)))?;
        borsh::from_slice(&data).map_err(|e| format!("attestation root: {e}"))
    }

    /// How `OpenSale` names the attestation program `attestation`: the
    /// program, the hash of the config it publishes, and `image_id` as its
    /// deployer published it (no program can check that: verify it).
    pub fn attestation_choice(&self, attestation: &AccountId, image_id: Hash) -> Result<AttestationChoice> {
        let head = self.attestation_head(attestation)?;
        Ok(AttestationChoice { program: *attestation, config: head.config.hash(), image_id })
    }

    /// The stored value of `program`'s record at `key`, if any.
    fn record_of(&self, program: &AccountId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.actor_state(&record_account(program, key), program)
    }

    /// `program`'s state on `account`, if it has any.
    fn actor_state(&self, account: &AccountId, program: &AccountId) -> Result<Option<Vec<u8>>> {
        let program = hex::encode(program);
        let a = self.lez.account(&hex::encode(account))?;
        let Some(states) = a["actor_states"].as_array() else { return Ok(None) };
        let Some(state) =
            states.iter().find(|s| s["program"].as_str().is_some_and(|p| p.eq_ignore_ascii_case(&program)))
        else {
            return Ok(None);
        };
        let data = hex::decode(str_field(state, "data")?).map_err(|e| e.to_string())?;
        Ok((!data.is_empty()).then_some(data))
    }

    /// Run `f` on the program's state as it is on LEZ, reading the
    /// attestation `attestation` (its program and root) if given, fetching
    /// each record the run needs from the program that keeps it.
    pub fn run<T>(
        &self,
        root: &Root,
        attestation: Option<(&AccountId, &AttestationHead)>,
        f: impl FnMut(&mut State) -> T,
    ) -> Result<DryRun<T>> {
        let program = self.config.program()?;
        let fetch = |key: &[u8]| {
            if is_chain_key(key) {
                let (a, _) = attestation.ok_or("the run reads an attestation it was not given")?;
                self.record_of(a, key)
            } else {
                self.record_of(&program, key)
            }
        };
        dry_run(root, attestation.map(|(_, h)| h), fetch, f).map_err(|e| format!("dry run: {e:?}"))
    }

    /// Read the program's state with `f`, fetching only the records it needs.
    pub fn read<T>(&self, mut f: impl FnMut(&Program) -> T) -> Result<T> {
        let root = self.root()?;
        Ok(self.run(&root, None, |s| f(&s.program))?.out)
    }

    /// A sale's record.
    pub fn sale(&self, sale: SaleId) -> Result<Sale> {
        self.read(|p| p.fundraise.sale(sale).copied())?.ok_or_else(|| format!("unknown sale {sale}"))
    }

    /// `account`'s holding in `sale`, if any.
    pub fn holding(&self, sale: SaleId, account: &AccountId) -> Result<Option<Holding>> {
        self.read(|p| p.fundraise.holding(sale, account).copied())
    }

    /// The contribution of the output `one_time_key` to `sale`, if registered.
    pub fn contribution(&self, sale: SaleId, one_time_key: &Hash) -> Result<Option<Contribution>> {
        let s = self.sale(sale)?;
        let c = self.read(|p| p.fundraise.contribution(&s.source.program, one_time_key).copied())?;
        Ok(c.filter(|c| c.sale == sale))
    }

    /// Up to `limit` sales (at most [`MAX_SALES`]) from number `from` up, in
    /// order, and the number the next sale will get. Sales are numbered from
    /// 1 and never removed, so a UI pages through them with these.
    pub fn sales(&self, from: SaleId, limit: u64) -> Result<(Vec<Sale>, SaleId)> {
        let next = self.root()?.head.globals.next_sale;
        let from = from.max(1);
        let end = from.saturating_add(limit.min(MAX_SALES)).min(next);
        let sales = self.read(|p| (from..end).filter_map(|id| p.fundraise.sale(id).copied()).collect())?;
        Ok((sales, next))
    }

    /// A watcher's scan: the transactions in Monero blocks `from` to `to`
    /// (at most [`MAX_SCAN_BLOCKS`], and only those in `sale`'s window, where
    /// a spend breaks the terms) that spend an output whose key image `sale`
    /// registered. Each can go to [`Fundraise::report_spend`] once confirmed.
    /// Spends of outputs whose key images are not registered yet are not
    /// found: their key image deadline catches them.
    pub fn scan_spends(&self, sale: SaleId, from: u64, to: u64) -> Result<Vec<Spend>> {
        let s = self.sale(sale)?;
        if to.saturating_sub(from) >= MAX_SCAN_BLOCKS {
            return Err(format!("scan at most {MAX_SCAN_BLOCKS} blocks at once"));
        }
        let (from, to) = (from.max(s.terms.start_height), to.min(s.terms.end_height));
        let program = s.source.program;
        let mut found = Vec::new();
        for height in from..=to {
            for txid in self.monero.block_txids(height)? {
                let e = self.monero.evidence(&txid)?;
                let tx = parse(&e.tx)?;
                if tx.key_images.is_empty() {
                    continue;
                }
                let spent = self.read(|p| {
                    let f = &p.fundraise;
                    tx.key_images
                        .iter()
                        .filter_map(|ki| {
                            let otk = f.registered_key_image(&program, ki)?;
                            f.contribution(&program, otk).filter(|c| c.sale == sale).map(|_| (*ki, *otk))
                        })
                        .collect::<Vec<_>>()
                })?;
                found.extend(spent.into_iter().map(|(key_image, one_time_key)| Spend {
                    txid: txid.clone(),
                    height: e.height,
                    key_image,
                    one_time_key,
                }));
            }
        }
        Ok(found)
    }

    /// Where `sale` stands, and `account`'s part in it (the configured
    /// account's if `None`).
    pub fn status(&self, sale: SaleId, account: Option<AccountId>) -> Result<Status> {
        let account = match account {
            Some(a) => a,
            None => self.config.account_id()?,
        };
        let (s, holding, share) = self
            .read(|p| {
                let f = &p.fundraise;
                f.sale(sale).map(|s| (*s, f.holding(sale, &account).copied(), f.share(sale, &account)))
            })?
            .ok_or_else(|| format!("unknown sale {sale}"))?;
        let head = self.attestation_head(&s.source.program)?;
        let tip = head.chain.tip;
        let phase = if s.closed {
            "closed"
        } else if tip.height < s.terms.start_height {
            "upcoming"
        } else if tip.height <= s.terms.end_height {
            "window"
        } else {
            "registration"
        };
        Ok(Status { sale: s, phase, tip_height: tip.height, tip_timestamp: tip.timestamp, account, holding, share })
    }

    // ------------------------------------------------------ instructions

    /// Open a sale with `terms`, reading Monero from the attestation program
    /// `attestation`, whose image id its deployer published as `image_id`.
    /// The configured account is the seller: it locks the pool and the bond.
    pub fn open_sale(&self, attestation: &AccountId, image_id: Hash, terms: Terms) -> Result<Instruction> {
        let attestation = self.attestation_choice(attestation, image_id)?;
        Ok(Instruction::OpenSale { attestation, terms })
    }

    /// Register the outputs of transaction `txid` that pay `sale`'s address,
    /// crediting `account` (the configured account's if `None`): one
    /// `Register` per output not registered yet. The payment proofs are built
    /// with the transaction key, `tx_key` (hex, as `get_tx_key` prints it) or
    /// else the wallet's.
    pub fn register(
        &self,
        sale: SaleId,
        txid: &str,
        account: Option<AccountId>,
        tx_key: Option<&str>,
    ) -> Result<Vec<Instruction>> {
        let account = match account {
            Some(a) => a,
            None => self.config.account_id()?,
        };
        let s = self.sale(sale)?;
        let evidence = self.monero.evidence(txid)?;
        if evidence.height < s.terms.start_height || evidence.height > s.terms.end_height {
            return Err(format!(
                "the payment is at height {}, outside the sale's window {} to {}",
                evidence.height, s.terms.start_height, s.terms.end_height
            ));
        }
        let key = match tx_key {
            Some(k) => hex::decode(k).map_err(|e| format!("tx key: {e}"))?,
            None => self.wallet.tx_key(txid)?,
        };
        let tx = parse(&evidence.tx)?;
        let message = contribution_message(&s.domain, &account);
        let proofs = prove_paid(&tx, &key, &s.terms.address, &message);
        if proofs.is_empty() {
            return Err("no output of the transaction pays the sale address with that transaction key".into());
        }
        let mut out = Vec::new();
        for output in proofs {
            let one_time_key = tx.outputs[output.index as usize].key;
            if self.read(|p| p.fundraise.contribution(&s.source.program, &one_time_key).is_some())? {
                continue;
            }
            out.push(Instruction::Register {
                sale,
                account,
                tx: evidence.tx.clone(),
                inclusion: evidence.inclusion.clone(),
                output,
            });
        }
        if out.is_empty() {
            return Err("every output of the transaction that pays the sale is registered already".into());
        }
        Ok(out)
    }

    /// The seller's duty: a `RegisterKeyImage` for every output of `sale`'s
    /// address the wallet received that is registered and awaits its key
    /// image, with the wallet's signed key image.
    pub fn key_images(&self, sale: SaleId) -> Result<KeyImages> {
        let s = self.sale(sale)?;
        let outputs = self.wallet.received_outputs()?;
        let mut pending = Vec::new();
        for o in &outputs {
            let c = self.read(|p| p.fundraise.contribution(&s.source.program, &o.one_time_key).copied())?;
            if c.is_some_and(|c| c.sale == sale && c.key_image.is_none()) {
                pending.push(*o);
            }
        }
        let mut instructions = Vec::new();
        if !pending.is_empty() {
            let signed = self.wallet.signed_key_images()?;
            for o in pending {
                let (_, sig) = signed
                    .iter()
                    .find(|(ki, _)| *ki == o.key_image)
                    .ok_or_else(|| format!("the wallet did not export the key image {}", hex::encode(o.key_image)))?;
                let proof = KeyImageProof::from_bytes(sig);
                proof.verify(&o.one_time_key, &o.key_image).map_err(|e| format!("key image: {e:?}"))?;
                instructions.push(Instruction::RegisterKeyImage {
                    sale,
                    one_time_key: o.one_time_key,
                    key_image: o.key_image,
                    proof,
                });
            }
        }
        Ok(KeyImages { instructions, awaiting: s.awaiting_key_images })
    }

    /// Report transaction `txid`, which spends an output whose key image
    /// `sale` registered, in a block at or below the window's end.
    pub fn report_spend(&self, sale: SaleId, txid: &str) -> Result<Instruction> {
        let s = self.sale(sale)?;
        let e = self.monero.evidence(txid)?;
        if e.height > s.terms.end_height {
            return Err(format!("the spend is at height {}, after the window's end {}", e.height, s.terms.end_height));
        }
        Ok(Instruction::ReportSpend { sale, tx: e.tx, inclusion: e.inclusion })
    }

    /// Send `instruction` to the program, as the configured account, and
    /// return what the dry run says it returns.
    ///
    /// The module first runs the instruction on records fetched from LEZ, as
    /// the program will. That gives the records the message must claim, the
    /// state of the sale's attestation it reads, if any, and its token
    /// effects. The message goes to the program's root; the caller signs,
    /// acting under the program; the claimed records act under the program;
    /// the attestation's root and the records read under the attestation
    /// program; the token actors under theirs.
    pub fn submit(&self, instruction: &Instruction) -> Result<Returned> {
        let program = self.config.program()?;
        let caller = self.config.account_id()?;
        let now = self.lez.now_ms()?;
        let root = self.root()?;
        // Which attestation the instruction may read, then its state.
        let attestation = self.run(&root, None, |s| s.program.attestation_for(instruction))?.out;
        let head = attestation.map(|a| self.attestation_head(&a)).transpose()?;
        let given = attestation.as_ref().zip(head.as_ref());
        let run = self.run(&root, given, |s| s.execute(caller, now, instruction.clone()))?;
        let out = run.out.map_err(|e| format!("refused: {e:?}"))?;
        let plan = root.tokens.effects(&program, &out.effects);
        let mut actors: Vec<(AccountId, AccountId, bool)> =
            vec![(self.config.state_account()?, program, false), (caller, program, true)];
        actors.extend(run.claims.iter().map(|cl| (record_account(&program, &cl.key), program, false)));
        if let (Some(consulted), Some(read)) = (run.consulted, &run.attestation) {
            if Some(consulted) != attestation {
                return Err("the instruction read another attestation than its sale's".into());
            }
            actors.push((state_account(&consulted), consulted, false));
            actors.extend(read.claims.iter().map(|cl| (record_account(&consulted, &cl.key), consulted, false)));
        }
        actors.extend(plan.actors().into_iter().map(|d| (d.actor.account, d.actor.program, d.signer)));
        let message = Message::Execute {
            caller,
            now,
            ix: borsh::to_vec(instruction).map_err(|e| e.to_string())?,
            claims: run.claims,
            attestation: run.attestation,
        };
        self.send(actors, &message)?;
        Ok(out.value)
    }

    /// Send each instruction in turn, stopping at the first refusal.
    pub fn submit_all(&self, instructions: &[Instruction]) -> Result<Vec<Returned>> {
        instructions.iter().enumerate().map(|(i, ix)| self.submit(ix).map_err(|e| format!("step {i}: {e}"))).collect()
    }

    /// Send `message` to the actor `actors[0]`, declaring each actor as
    /// `(account, program, signs)`.
    fn send(&self, actors: Vec<(AccountId, AccountId, bool)>, message: &impl borsh::BorshSerialize) -> Result<Value> {
        self.lez.send(
            actors.iter().map(|a| hex::encode(a.0)).collect(),
            0,
            actors.iter().map(|a| a.2).collect(),
            borsh::to_vec(message).map_err(|e| e.to_string())?,
            actors.iter().map(|a| hex::encode(a.1)).collect(),
        )
    }
}

/// Proofs for every output of `tx` that pays `to` with the transaction key
/// `tx_key`, each made for `message`.
pub fn prove_paid(tx: &Tx, tx_key: &[u8], to: &Address, message: &Hash) -> Vec<OutputProof> {
    (0..tx.outputs.len() as u32)
        .filter_map(|i| OutputProof::prove_from_tx_key(tx, i, tx_key, to, message, &mut OsRng).ok())
        .collect()
}

/// A value from JSON as clients write it: serde's JSON of `T`, where bytes
/// (accounts, hashes; any string of 64 or more hex digits) may also be hex, a
/// Monero address its string on `network`, and any whole number a decimal
/// string, as [`view`] writes them (amounts above 2^53 should be).
pub fn from_json<T: DeserializeOwned>(json: &str, network: Network) -> Result<T> {
    let mut v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    unview(&mut v, network);
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// Turn hex back into bytes, address strings into addresses and decimal
/// strings that fit 64 bits into numbers (a `u128` amount takes either).
fn unview(v: &mut Value, network: Network) {
    match v {
        Value::String(s) => {
            if s.len() >= 64 && s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(bytes) = hex::decode(&*s) {
                    *v = Value::Array(bytes.into_iter().map(Value::from).collect());
                }
            } else if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = s.parse::<u64>() {
                    *v = Value::from(n);
                }
            } else if s.len() >= 95 {
                if let Ok(a) = Address::parse(network, s) {
                    *v = serde_json::to_value(a).unwrap_or(Value::Null);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| unview(x, network)),
        Value::Object(m) => m.values_mut().for_each(|x| unview(x, network)),
        _ => {}
    }
}

fn parse(tx: &TxEvidence) -> Result<Tx> {
    tx.parse().map_err(|e| format!("{e:?}"))
}

/// A 32-byte value from hex.
pub fn hash(s: &str) -> Result<Hash> {
    let bytes = hex::decode(s).map_err(|e| e.to_string())?;
    bytes.try_into().map_err(|_| "expected 32 bytes".into())
}

fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().ok_or_else(|| format!("missing {key}"))
}

fn u64_field(v: &Value, key: &str) -> Result<u64> {
    v[key].as_u64().ok_or_else(|| format!("missing {key}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_needs_a_network_and_hex_ids() {
        let good = Config {
            network: "regtest".into(),
            program_id: "11".repeat(32),
            state_account: String::new(),
            account: "22".repeat(32),
        };
        assert!(good.check().is_ok());
        assert_eq!(good.network(), Ok(Network::Mainnet));
        assert_eq!(good.state_account().unwrap(), state_account(&[0x11; 32]));
        let bad = [
            Config { network: "moon".into(), ..good.clone() },
            Config { program_id: "11".into(), ..good.clone() },
            Config { account: String::new(), ..good.clone() },
            Config { state_account: "zz".into(), ..good.clone() },
        ];
        for c in bad {
            assert!(c.check().is_err(), "{c:?}");
        }
        let stagenet = Config { network: "stagenet".into(), state_account: "33".repeat(32), ..good };
        assert_eq!(stagenet.network(), Ok(Network::Stagenet));
        assert_eq!(stagenet.state_account().unwrap(), [0x33; 32]);
    }

    #[test]
    fn json_takes_hex_decimal_strings_and_addresses() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct T {
            account: [u8; 32],
            small: u64,
            #[serde(with = "big")]
            big: u128,
            address: Address,
        }
        mod big {
            pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
                let v: serde_json::Value = serde::Deserialize::deserialize(d)?;
                match v {
                    serde_json::Value::String(s) => s.parse().map_err(serde::de::Error::custom),
                    v => v.as_u64().map(u128::from).ok_or_else(|| serde::de::Error::custom("not a number")),
                }
            }
        }
        // The basepoint as both keys: a valid mainnet address.
        let mut g = [0x66; 32];
        g[0] = 0x58;
        let address = view::address_string(&Address::standard(g, g), Network::Mainnet);
        let json = format!(
            r#"{{ "account": "{}", "small": "12", "big": "340282366920938463463374607431768211455", "address": "{address}" }}"#,
            "ab".repeat(32)
        );
        let t: T = from_json(&json, Network::Mainnet).unwrap();
        assert_eq!(t.account, [0xab; 32]);
        assert_eq!((t.small, t.big), (12, u128::MAX));
        assert_eq!(view::address_string(&t.address, Network::Mainnet), address);
        assert!(from_json::<T>(&json, Network::Stagenet).is_err(), "a mainnet address on stagenet");
        assert!(from_json::<T>("{", Network::Mainnet).is_err());
    }

    #[test]
    fn replies_are_ok_or_error_with_view_json() {
        let r: Value = serde_json::from_str(&reply(Ok(Returned::Amount(u128::MAX)), None)).unwrap();
        assert_eq!(r, serde_json::json!({ "ok": true, "result": { "amount": u128::MAX.to_string() } }));
        let r: Value = serde_json::from_str(&reply::<()>(Err("refused: BondBurned".into()), None)).unwrap();
        assert_eq!(r, serde_json::json!({ "ok": false, "error": "refused: BondBurned" }));
        let r: Value = serde_json::from_str(&reply(Ok([7u8; 32]), None)).unwrap();
        assert_eq!(r["result"], "07".repeat(32));
    }

    #[test]
    fn hashes_are_32_bytes_of_hex() {
        assert_eq!(hash(&"0f".repeat(32)), Ok([0x0f; 32]));
        assert!(hash("0f").is_err());
        assert!(hash(&"zz".repeat(32)).is_err());
    }
}
