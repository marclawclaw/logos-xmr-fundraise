//! The module end to end on a Monero regtest node: real `monerod` and
//! `monero-wallet-rpc` stand in for `monero_node_module` and the wallet
//! module, and the in-memory LEZ of [`common`] runs the sale program, its
//! attestation following the node's chain.
//!
//! A buyer pays the sale address twice in one transaction and registers both
//! outputs from the wallet's transaction key; another payment is registered
//! with a key given by hand; the seller registers the key images its wallet
//! exports, then spends a registered output inside the window; a watcher
//! finds the spend by scanning blocks and reports it, burning the bond.
//!
//! Needs `monerod` and `monero-wallet-rpc` on `PATH`:
//! `cargo test --no-default-features --test regtest -- --ignored`.

mod common;
mod node;

use std::rc::Rc;

use common::*;
use fundraise_core::{BondStatus, Instruction, Returned, Violation};
use monero_lightclient::{
    keys::{Address, Network},
    Hash,
};
use node::{Regtest, Wallet as RpcWallet};
use serde_json::{json, Value};
use xmr_fundraise_module::{Fundraise, Node, NodeMonero, ReceivedOutput, Result, Wallet};

/// monerod over RPC, as `monero_node_module` reaches it.
struct RpcNode(Rc<Regtest>);

impl Node for RpcNode {
    fn json_rpc(&self, method: &str, params: Value) -> Result<Value> {
        Ok(self.0.rpc(method, params))
    }

    fn endpoint(&self, path: &str, body: Value) -> Result<Value> {
        self.0.endpoint(path, body)
    }
}

/// `monero-wallet-rpc` doing what the wallet module does.
struct RpcWalletCalls(Rc<RpcWallet>);

impl Wallet for RpcWalletCalls {
    fn tx_key(&self, txid: &str) -> Result<Vec<u8>> {
        let key = self.0.rpc("get_tx_key", json!({ "txid": txid }))["tx_key"].as_str().unwrap().to_owned();
        hex::decode(key).map_err(|e| e.to_string())
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        Ok(self
            .0
            .outputs()
            .into_iter()
            .map(|(one_time_key, key_image, amount, spent)| ReceivedOutput { one_time_key, key_image, amount, spent })
            .collect())
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        Ok(self.0.signed_key_images())
    }
}

/// No wallet: a watcher's module.
struct NoWallet;

impl Wallet for NoWallet {
    fn tx_key(&self, _: &str) -> Result<Vec<u8>> {
        Err("no wallet".into())
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        Err("no wallet".into())
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        Err("no wallet".into())
    }
}

fn module<W: Wallet>(
    node: &Rc<Regtest>,
    w: &World,
    wallet: W,
    account: [u8; 32],
) -> Fundraise<NodeMonero<RpcNode>, W, MemLez> {
    Fundraise { monero: NodeMonero(RpcNode(node.clone())), wallet, lez: MemLez(w.clone()), config: config(account) }
}

/// The attestation takes the node's new blocks (relayers), and LEZ's clock
/// keeps up with the chain's.
fn follow(node: &Regtest, w: &World) {
    let mut sim = w.borrow_mut();
    node.sync(&mut sim.chain.chain);
    sim.sync();
    let tip = (sim.chain.chain.tip().timestamp + 1) * MS;
    if sim.now.get() < tip {
        sim.now.set(tip);
    }
}

#[test]
#[ignore = "needs monerod and monero-wallet-rpc on PATH"]
fn a_sale_on_regtest() {
    let mut regtest = Regtest::start("sale");
    let buyer_wallet = Rc::new(regtest.wallet("buyer"));
    let seller_wallet = Rc::new(regtest.wallet("seller"));
    // Enough blocks for the light client's checkpoint, and coinbase to spend.
    regtest.mine(800, &buyer_wallet.address);
    let node = Rc::new(regtest);
    let w = Sim::following(node.light_client());
    follow(&node, &w);

    // The seller opens a sale: the window two blocks up, for 40 blocks.
    let tip = w.borrow().tip_height();
    let mut terms = w.borrow().terms();
    terms.address = Address::parse(Network::Mainnet, &seller_wallet.address).unwrap();
    terms.start_height = tip + 2;
    terms.end_height = tip + 41;
    terms.registration_deadline = w.borrow().now.get() + (43 * 120 + 3_600) * MS;
    let seller = module(&node, &w, RpcWalletCalls(seller_wallet.clone()), SELLER);
    let open = seller.open_sale(&ATTESTATION, [0; 32], terms).unwrap();
    assert_eq!(seller.submit(&open).unwrap(), Returned::Sale(1));
    let sale = 1;
    let mine = |n| {
        node.mine(n, &buyer_wallet.address);
        follow(&node, &w);
    };

    // A buyer pays twice in one transaction, then once more.
    mine(1);
    let (two, _) = buyer_wallet.transfer(&[(&seller_wallet.address, XMR), (&seller_wallet.address, 2 * XMR)]);
    let (one, one_key) = buyer_wallet.transfer(&[(&seller_wallet.address, XMR / 2)]);
    mine(1 + 3);
    let buyer = module(&node, &w, RpcWalletCalls(buyer_wallet.clone()), ALICE);
    let ixs = buyer.register(sale, &two, None, None).unwrap();
    assert_eq!(ixs.len(), 2, "one per output paying the sale");
    // The wallet shuffles a transaction's outputs, as Monero wallets do.
    let mut got: Vec<u128> = buyer
        .submit_all(&ixs)
        .unwrap()
        .into_iter()
        .map(|r| match r {
            Returned::Amount(a) => a,
            other => panic!("{other:?}"),
        })
        .collect();
    got.sort();
    assert_eq!(got, vec![XMR.into(), (2 * XMR).into()]);
    // The third, registered by someone holding no wallet, with the key given.
    let watcher = module(&node, &w, NoWallet, WATCHER);
    let ixs = watcher.register(sale, &one, Some(BOB), Some(&hex::encode(one_key))).unwrap();
    watcher.submit_all(&ixs).unwrap();
    assert_eq!(buyer.holding(sale, &ALICE).unwrap().unwrap().amount, (3 * XMR).into());
    assert_eq!(buyer.holding(sale, &BOB).unwrap().unwrap().amount, (XMR / 2).into());
    let st = buyer.status(sale, None).unwrap();
    assert_eq!((st.phase, st.sale.total, st.share), ("window", (7 * XMR / 2).into(), Some(POOL * 6 / 7)));
    // Again: nothing left to register.
    assert!(buyer.register(sale, &two, None, None).unwrap_err().contains("registered already"));

    // The seller registers its key images.
    let k = seller.key_images(sale).unwrap();
    assert_eq!((k.instructions.len(), k.awaiting), (3, 3));
    seller.submit_all(&k.instructions).unwrap();
    assert_eq!(seller.sale(sale).unwrap().awaiting_key_images, 0);

    // Once its outputs unlock, the seller spends inside the window.
    mine(10);
    let from = w.borrow().tip_height() + 1;
    let (spend, _) = seller_wallet.transfer(&[(&buyer_wallet.address, XMR / 4)]);
    mine(1 + 3);
    let end = buyer.sale(sale).unwrap().terms.end_height;
    assert!(w.borrow().tip_height() < end, "still in the window");

    // A watcher finds it and reports it.
    let to = w.borrow().tip_height();
    let found = watcher.scan_spends(sale, from, to).unwrap();
    assert!(!found.is_empty());
    assert!(found.iter().all(|s| s.txid == spend && s.height == from));
    let report = watcher.report_spend(sale, &spend).unwrap();
    assert!(matches!(report, Instruction::ReportSpend { .. }));
    watcher.submit(&report).unwrap();
    let reward = BOND * 500 / 10_000;
    let bond = buyer.sale(sale).unwrap().bond;
    assert!(
        matches!(bond, BondStatus::Burned { violation: Violation::EarlySpend { .. }, reporter: WATCHER, reward: r } if r == reward)
    );
    assert_eq!(w.borrow().balance(USD, Holder::Account(WATCHER)), reward);
    assert_eq!(w.borrow().balance(USD, Holder::Burned), BOND - reward);
}
