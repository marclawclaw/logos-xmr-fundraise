//! Logos module glue for `xmr_fundraise_module` (Rust-first authoring).
//!
//! The builder derives the `.lidl` contract from the [`XmrFundraiseModule`]
//! trait. Every method returns a JSON string, `{ "ok": true, "result": … }` or
//! `{ "ok": false, "error": … }`, the result as [`crate::view`] writes it:
//! 128-bit amounts as decimal strings, hashes and accounts as hex, Monero
//! addresses as their strings.
//!
//! The adapters below implement [`Node`], [`Wallet`] and [`Lez`] with the
//! generated clients of `monero_node_module`, `phi_monero_wallet_core_module`
//! (marclawclaw's fork, which adds the transaction key, received outputs and
//! signed key images) and `lez_core`, as zXMR's `zxmr_module` does. The
//! wallet's sensitive calls take its password, which a method passes as
//! `wallet_password`.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::{from_json, hash, wallet, Config, Fundraise, Lez, Node, NodeMonero, ReceivedOutput, Result, Wallet};
use fundraise_core::{monero::Hash, Instruction, Terms};

pub trait XmrFundraiseModule: Send + 'static {
    /// Store the module's config: `{ network, programId, stateAccount,
    /// account }` (network `mainnet`|`stagenet`|`testnet`|`regtest`; the rest
    /// hex; `stateAccount` may be empty).
    fn configure(&mut self, config_json: String) -> String;
    /// The stored config.
    fn get_config(&mut self) -> String;
    /// Which wallet calls the wallet module offers (all, from marclawclaw's
    /// fork 0.0.1).
    fn wallet_support(&mut self) -> String;

    /// A confirmed transaction with its inclusion proof and height.
    fn evidence(&mut self, txid: String) -> String;
    /// How `open_sale` names attestation program `program` (hex): the
    /// program, the hash of its published config, and `image_id` (hex, as
    /// its deployer published it: verify it).
    fn attestation_choice(&mut self, program: String, image_id: String) -> String;
    /// The program's root: the sales' globals, its deployer and token programs.
    fn state(&mut self) -> String;
    /// Where sale `sale` stands, and `account`'s part in it (hex; empty for
    /// the configured account): the sale, its phase, its attestation's tip,
    /// the account's holding and share of the pool.
    fn sale(&mut self, sale: u64, account: String) -> String;
    /// Up to `limit` sales (at most 100) from number `from` (sales are
    /// numbered from 1): `{ sales, next }`, `next` the number the next sale
    /// will get.
    fn sales(&mut self, from: u64, limit: u64) -> String;
    /// A watcher's scan of Monero blocks `from` to `to` (at most 1000, only
    /// those in the sale's window) for transactions spending an output whose
    /// key image the sale registered: `[{ txid, height, key_image,
    /// one_time_key }]`, each for `report_spend` once confirmed.
    fn scan_spends(&mut self, sale: u64, from: u64, to: u64) -> String;
    /// The contribution of the output with one-time key `one_time_key` (hex)
    /// to `sale`, or null.
    fn contribution(&mut self, sale: u64, one_time_key: String) -> String;

    /// Open a sale reading the attestation program `attestation` (hex), whose
    /// image id its deployer published as `image_id` (hex), with `terms_json`
    /// (`fundraise_core::Terms`: the address as its string, accounts as hex,
    /// amounts as decimal strings). The configured account is the seller: it
    /// locks the pool and the bond.
    fn open_sale(&mut self, attestation: String, image_id: String, terms_json: String) -> String;
    /// Register the outputs of `txid` that pay the sale's address, crediting
    /// `account` (hex; empty for the configured account), with payment proofs
    /// built from the transaction key: `tx_key` (hex, as `get_tx_key` prints
    /// it) for a payment from another wallet, or empty to ask the wallet
    /// module, unlocked with `wallet_password`.
    fn register(&mut self, sale: u64, txid: String, account: String, tx_key: String, wallet_password: String)
        -> String;
    /// The seller's duty: register the key image of every registered output
    /// of the sale the wallet module (the sale address's wallet, unlocked
    /// with `wallet_password`) holds. `{ sent, awaiting }`: `awaiting` above
    /// `sent` means the wallet does not know some outputs yet.
    fn register_key_images(&mut self, sale: u64, wallet_password: String) -> String;
    /// Report `txid`, a spend of a registered output of the sale in a block
    /// at or below the window's end: the bond burns, and the caller gets the
    /// reporter's reward.
    fn report_spend(&mut self, sale: u64, txid: String) -> String;
    /// Report the key image of the output `one_time_key` (hex) not
    /// registered by its deadline: the bond burns, and the caller gets the
    /// reporter's reward.
    fn missed_key_image(&mut self, sale: u64, one_time_key: String) -> String;
    /// Close registration once `R` has passed.
    fn close(&mut self, sale: u64) -> String;
    /// Claim the configured account's share of the pool.
    fn claim(&mut self, sale: u64) -> String;
    /// Return the bond to the seller, once it may.
    fn release_bond(&mut self, sale: u64) -> String;
    /// Return the pool to the seller if nobody contributed.
    fn reclaim_pool(&mut self, sale: u64) -> String;

    /// Submit any instruction, as JSON (`{ "op": "close", "sale": 1 }`);
    /// returns what the program returns.
    fn submit(&mut self, instruction_json: String) -> String;
    /// An instruction's borsh encoding, as hex.
    fn encode(&mut self, instruction_json: String) -> String;

    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

/// `monero_node_module`, for the configured network.
struct NodeClient {
    network: String,
}

impl Node for NodeClient {
    fn json_rpc(&self, method: &str, params: Value) -> Result<Value> {
        let r = modules()
            .monero_node_module
            .raw_json_rpc(&self.network, method, &params.to_string())
            .map_err(|e| format!("monero_node_module: {e}"))?;
        unwrap_ok(&r)
    }

    fn endpoint(&self, path: &str, body: Value) -> Result<Value> {
        let r = modules()
            .monero_node_module
            .raw_endpoint(&self.network, path.trim_start_matches('/'), &body.to_string())
            .map_err(|e| format!("monero_node_module: {e}"))?;
        unwrap_ok(&r)
    }
}

/// `phi_monero_wallet_core_module` (marclawclaw's fork). The calls that reveal
/// secrets or sign take the password.
struct WalletClient {
    password: Option<String>,
}

impl WalletClient {
    fn password(&self, what: &str) -> Result<&str> {
        self.password.as_deref().ok_or_else(|| format!("the wallet password is needed for {what}"))
    }
}

/// A wallet module reply: its result, or its error.
fn wallet_reply(r: std::result::Result<Value, impl std::fmt::Display>) -> Result<Value> {
    unwrap_ok(&r.map_err(|e| format!("phi_monero_wallet_core_module: {e}"))?.to_string())
        .map_err(|e| format!("phi_monero_wallet_core_module: {e}"))
}

impl Wallet for WalletClient {
    fn tx_key(&self, txid: &str) -> Result<Vec<u8>> {
        let password = self.password("the transaction key")?;
        wallet::parse_tx_key(&wallet_reply(modules().phi_monero_wallet_core_module.reveal_tx_key(password, txid))?)
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        wallet::parse_received_outputs(&wallet_reply(modules().phi_monero_wallet_core_module.received_outputs())?)
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        let password = self.password("the signed key images")?;
        let r = modules().phi_monero_wallet_core_module.export_signed_key_images(password, true);
        wallet::parse_signed_key_images(&wallet_reply(r)?)
    }
}

/// How long `lez_core` may take to simulate and send a transaction, or to
/// see it in a block.
const LEZ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// `lez_core`.
struct LezClient;

impl Lez for LezClient {
    fn send(
        &self,
        accounts: Vec<String>,
        root: u64,
        signers: Vec<bool>,
        message: Vec<u8>,
        actor_programs: Vec<String>,
    ) -> Result<Value> {
        // The first funded signer pays, with the wallet's default fees. The
        // wallet simulates the transaction first and refuses one that would
        // revert; it answers `{ success, tx_hash, error, … }` once the
        // sequencer took it.
        let modules = modules();
        let lez = &modules.lez_core;
        let r = lez
            .send_generic_public_transaction_with_timeout(
                &accounts,
                root,
                &signers,
                &message,
                "",
                &actor_programs,
                "",
                false,
                LEZ_TIMEOUT,
            )
            .map_err(|e| format!("lez_core: {e}"))?;
        let sent: Value = serde_json::from_str(&r).map_err(|e| format!("lez_core: bad reply {r:?}: {e}"))?;
        let hash = match (sent["success"].as_bool(), sent["tx_hash"].as_str()) {
            (Some(true), Some(hash)) if !hash.is_empty() => hash.to_owned(),
            _ => return Err(format!("lez_core: not sent: {}", sent["error"].as_str().unwrap_or(&r))),
        };
        // Wait for its block: the next message's dry run must see what this
        // one wrote, and its nonce.
        if !lez.poll_transaction_status_with_timeout(&hash, LEZ_TIMEOUT).map_err(|e| format!("lez_core: {e}"))? {
            return Err(format!("lez_core: transaction {hash} not included"));
        }
        let tx = lez.get_transaction(&hash).map_err(|e| format!("lez_core: {e}"))?;
        let tx: Value = serde_json::from_str(&tx).unwrap_or(Value::Null);
        if tx["receipt"]["success"].as_bool() == Some(false) {
            return Err(format!("lez_core: transaction {hash} reverted: {}", tx["receipt"]));
        }
        Ok(sent)
    }

    fn account(&self, id: &str) -> Result<Value> {
        let r = modules().lez_core.get_account_public(id).map_err(|e| format!("lez_core: {e}"))?;
        if r.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&r).map_err(|e| e.to_string())
    }
}

/// A module's answer: `{ ok, result }` or `{ ok: false, error }` (the Rust
/// modules' JSON strings), `{ success, value, error }` (a C++ module's
/// `LogosResult`, as the SDK hands it over), or anything else as it is.
fn unwrap_ok(s: &str) -> Result<Value> {
    let v: Value = serde_json::from_str(s).map_err(|e| format!("bad reply: {e}"))?;
    let error = |v: &Value| v["error"].as_str().map(str::to_owned).unwrap_or_else(|| v["error"].to_string());
    match (v["ok"].as_bool(), v["success"].as_bool()) {
        (Some(true), _) => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
        (None, Some(true)) => Ok(v.get("value").cloned().unwrap_or(Value::Null)),
        (Some(false), _) | (None, Some(false)) => Err(error(&v)),
        (None, None) => Ok(v),
    }
}

type Client = Fundraise<NodeMonero<NodeClient>, WalletClient, LezClient>;

#[derive(Default)]
struct XmrFundraiseModuleImpl {
    config: Config,
    path: Option<PathBuf>,
}

impl XmrFundraiseModuleImpl {
    fn client(&self, wallet_password: &str) -> Client {
        Fundraise {
            monero: NodeMonero(NodeClient { network: self.config.network.clone() }),
            wallet: WalletClient { password: opt(wallet_password).map(str::to_owned) },
            lez: LezClient,
            config: self.config.clone(),
        }
    }

    /// The result as JSON for clients.
    fn reply<T: serde::Serialize>(&self, r: Result<T>) -> String {
        crate::reply(r, self.config.network().ok())
    }

    /// Build an instruction and submit it.
    fn send(&self, build: impl FnOnce(&Client) -> Result<Instruction>) -> String {
        let c = self.client("");
        self.reply(build(&c).and_then(|ix| c.submit(&ix)))
    }
}

fn opt(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

fn account_arg(s: &str) -> Result<Option<[u8; 32]>> {
    opt(s).map(|a| hash(a).map_err(|e| format!("account: {e}"))).transpose()
}

impl XmrFundraiseModule for XmrFundraiseModuleImpl {
    fn on_context_ready(&mut self, ctx: &RustModuleContext) {
        let path = PathBuf::from(&ctx.instance_persistence_path).join("xmr_fundraise.json");
        if let Some(c) = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            self.config = c;
        }
        self.path = Some(path);
    }

    fn configure(&mut self, config_json: String) -> String {
        let config: Config = match serde_json::from_str(&config_json) {
            Ok(c) => c,
            Err(e) => return crate::err(format!("bad config: {e}")),
        };
        if let Err(e) = config.check() {
            return crate::err(e);
        }
        if let Some(path) = &self.path {
            if let Err(e) = std::fs::write(path, serde_json::to_string_pretty(&config).expect("serializable")) {
                return crate::err(format!("cannot save the config: {e}"));
            }
        }
        self.config = config;
        crate::ok(Value::Null)
    }

    fn get_config(&mut self) -> String {
        self.reply(Ok(&self.config))
    }

    fn wallet_support(&mut self) -> String {
        crate::ok(json!({ "txKey": true, "receivedOutputs": true, "signedKeyImages": true }))
    }

    fn evidence(&mut self, txid: String) -> String {
        self.reply(crate::Monero::evidence(&self.client("").monero, &txid))
    }

    fn attestation_choice(&mut self, program: String, image_id: String) -> String {
        let run = || {
            let program = hash(&program).map_err(|e| format!("program: {e}"))?;
            let image_id = hash(&image_id).map_err(|e| format!("image id: {e}"))?;
            self.client("").attestation_choice(&program, image_id)
        };
        self.reply(run())
    }

    fn state(&mut self) -> String {
        self.reply(self.client("").root().map(|r| crate::RootView::from(&r)))
    }

    fn sale(&mut self, sale: u64, account: String) -> String {
        self.reply(account_arg(&account).and_then(|a| self.client("").status(sale, a)))
    }

    fn sales(&mut self, from: u64, limit: u64) -> String {
        self.reply(self.client("").sales(from, limit).map(|(sales, next)| crate::SalesView { sales, next }))
    }

    fn scan_spends(&mut self, sale: u64, from: u64, to: u64) -> String {
        self.reply(self.client("").scan_spends(sale, from, to))
    }

    fn contribution(&mut self, sale: u64, one_time_key: String) -> String {
        let run = || {
            let otk = hash(&one_time_key).map_err(|e| format!("one-time key: {e}"))?;
            self.client("").contribution(sale, &otk)
        };
        self.reply(run())
    }

    fn open_sale(&mut self, attestation: String, image_id: String, terms_json: String) -> String {
        self.send(|c| {
            let attestation = hash(&attestation).map_err(|e| format!("attestation: {e}"))?;
            let image_id = hash(&image_id).map_err(|e| format!("image id: {e}"))?;
            let terms: Terms = from_json(&terms_json, c.config.network()?).map_err(|e| format!("terms: {e}"))?;
            c.open_sale(&attestation, image_id, terms)
        })
    }

    fn register(
        &mut self,
        sale: u64,
        txid: String,
        account: String,
        tx_key: String,
        wallet_password: String,
    ) -> String {
        let c = self.client(&wallet_password);
        let run = || {
            let instructions = c.register(sale, &txid, account_arg(&account)?, opt(&tx_key))?;
            c.submit_all(&instructions)
        };
        self.reply(run())
    }

    fn register_key_images(&mut self, sale: u64, wallet_password: String) -> String {
        let c = self.client(&wallet_password);
        let run = || {
            let k = c.key_images(sale)?;
            c.submit_all(&k.instructions)?;
            Ok(json!({ "sent": k.instructions.len(), "awaiting": k.awaiting }))
        };
        self.reply(run())
    }

    fn report_spend(&mut self, sale: u64, txid: String) -> String {
        self.send(|c| c.report_spend(sale, &txid))
    }

    fn missed_key_image(&mut self, sale: u64, one_time_key: String) -> String {
        self.send(|_| {
            let one_time_key = hash(&one_time_key).map_err(|e| format!("one-time key: {e}"))?;
            Ok(Instruction::MissedKeyImage { sale, one_time_key })
        })
    }

    fn close(&mut self, sale: u64) -> String {
        self.send(|_| Ok(Instruction::Close { sale }))
    }

    fn claim(&mut self, sale: u64) -> String {
        self.send(|_| Ok(Instruction::Claim { sale }))
    }

    fn release_bond(&mut self, sale: u64) -> String {
        self.send(|_| Ok(Instruction::ReleaseBond { sale }))
    }

    fn reclaim_pool(&mut self, sale: u64) -> String {
        self.send(|_| Ok(Instruction::ReclaimPool { sale }))
    }

    fn submit(&mut self, instruction_json: String) -> String {
        self.send(|c| from_json(&instruction_json, c.config.network()?).map_err(|e| format!("instruction: {e}")))
    }

    fn encode(&mut self, instruction_json: String) -> String {
        let run = || {
            let ix: Instruction =
                from_json(&instruction_json, self.config.network()?).map_err(|e| format!("instruction: {e}"))?;
            borsh::to_vec(&ix).map(hex::encode).map_err(|e| e.to_string())
        };
        self.reply(run())
    }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<XmrFundraiseModuleImpl>();
}
