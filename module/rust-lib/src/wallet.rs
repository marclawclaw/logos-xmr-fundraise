//! What the module needs from a Monero wallet.
//!
//! `phi_monero_wallet_core_module`, marclawclaw's fork, keeps the keys.
//! Upstream `monero_wallet_core_module` lacks the transaction key, received
//! outputs and signed key images (logos-co/logos-monero-wallet-core-module#25);
//! the fork adds them (`revealTxKey`, `receivedOutputs`, `exportSignedKeyImages`). A buyer's
//! wallet gives the transaction key of its payment; the seller's gives the key
//! images of what the sale address received. The parsers below read the
//! replies. Copied from zXMR's `zxmr_module`.

use fundraise_core::monero::Hash;
use serde_json::Value;

use crate::{hash, Result};

/// An output the wallet received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceivedOutput {
    /// Its one-time key.
    pub one_time_key: Hash,
    /// Its key image.
    pub key_image: Hash,
    /// Its amount, in piconero.
    pub amount: u64,
    /// Whether the wallet has spent it.
    pub spent: bool,
}

/// The wallet calls the module needs.
pub trait Wallet {
    /// The secret key of a transaction the wallet sent: the main key followed
    /// by any additional keys, 32 bytes each (wallet RPC `get_tx_key`).
    fn tx_key(&self, txid: &str) -> Result<Vec<u8>>;
    /// The outputs the wallet received, with their one-time keys and key
    /// images (wallet RPC `incoming_transfers`).
    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>>;
    /// Every key image with its signature, `c` then `r` (wallet RPC
    /// `export_key_images`).
    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>>;
}

impl<W: Wallet + ?Sized> Wallet for Box<W> {
    fn tx_key(&self, txid: &str) -> Result<Vec<u8>> {
        (**self).tx_key(txid)
    }

    fn received_outputs(&self) -> Result<Vec<ReceivedOutput>> {
        (**self).received_outputs()
    }

    fn signed_key_images(&self) -> Result<Vec<(Hash, [u8; 64])>> {
        (**self).signed_key_images()
    }
}

/// `revealTxKey`'s `{ txid, txKey }`: the key's bytes.
pub fn parse_tx_key(reply: &Value) -> Result<Vec<u8>> {
    let key = reply["txKey"].as_str().ok_or("no txKey in the wallet's reply")?;
    let bytes = hex::decode(key).map_err(|e| format!("tx key: {e}"))?;
    if bytes.is_empty() || bytes.len() % 32 != 0 {
        return Err(format!("tx key: {} bytes, not a multiple of 32", bytes.len()));
    }
    Ok(bytes)
}

/// `receivedOutputs`' `[{ pubKey, keyImage, amount, spent, … }]`. An output
/// whose key image the wallet does not know (empty) is left out: no key image
/// proof can be built for it.
pub fn parse_received_outputs(reply: &Value) -> Result<Vec<ReceivedOutput>> {
    let list = reply.as_array().ok_or("receivedOutputs: not a list")?;
    let mut out = Vec::with_capacity(list.len());
    for (i, o) in list.iter().enumerate() {
        let field = |k: &str| o[k].as_str().ok_or_else(|| format!("output {i}: no {k}"));
        let key_image = field("keyImage")?;
        if key_image.is_empty() {
            continue;
        }
        out.push(ReceivedOutput {
            one_time_key: hash(field("pubKey")?).map_err(|e| format!("output {i}: pubKey: {e}"))?,
            key_image: hash(key_image).map_err(|e| format!("output {i}: keyImage: {e}"))?,
            amount: field("amount")?.parse().map_err(|e| format!("output {i}: amount: {e}"))?,
            spent: o["spent"].as_bool().ok_or_else(|| format!("output {i}: no spent"))?,
        });
    }
    Ok(out)
}

/// `exportSignedKeyImages`' `{ offset, signedKeyImages: [{ keyImage, signature }] }`.
pub fn parse_signed_key_images(reply: &Value) -> Result<Vec<(Hash, [u8; 64])>> {
    let list = reply["signedKeyImages"].as_array().ok_or("no signedKeyImages in the wallet's reply")?;
    list.iter()
        .enumerate()
        .map(|(i, k)| {
            let key_image = hash(k["keyImage"].as_str().ok_or_else(|| format!("key image {i}: none"))?)
                .map_err(|e| format!("key image {i}: {e}"))?;
            let sig = hex::decode(k["signature"].as_str().ok_or_else(|| format!("key image {i}: no signature"))?)
                .map_err(|e| format!("key image {i}: signature: {e}"))?;
            let sig: [u8; 64] = sig.try_into().map_err(|_| format!("key image {i}: a signature is 64 bytes"))?;
            Ok((key_image, sig))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use fundraise_core::monero::key_image::KeyImageProof;
    use serde_json::json;

    use super::*;

    // An output's one-time key and key image, from the regtest wallet of
    // tests/data/wallet_module_export.json.
    const PUB_KEY: &str = "a2e83173d1734aa3a4e590060f78fcbdb416af7b1c6d888ba4de6fc98752bcab";
    const KEY_IMAGE: &str = "6e8a856c8960a6e9550bcc8193c732f3c122d8e184f0390d5b74ad94393d50fa";

    #[test]
    fn reads_a_tx_key_with_additional_keys() {
        let key = format!("{}{}", "11".repeat(32), "22".repeat(32));
        assert_eq!(parse_tx_key(&json!({ "txid": "00", "txKey": key })).unwrap().len(), 64);
        assert!(parse_tx_key(&json!({ "txKey": "1122" })).is_err());
        assert!(parse_tx_key(&json!({})).is_err());
    }

    #[test]
    fn reads_received_outputs_and_skips_unknown_key_images() {
        let reply = json!([
            { "index": 0, "txid": "aa", "outputIndex": 1, "pubKey": PUB_KEY, "keyImage": KEY_IMAGE,
              "amount": "35184372088832", "account": 0, "subaddrIndex": 0, "spent": true },
            { "index": 1, "pubKey": PUB_KEY, "keyImage": "", "amount": "1", "spent": false },
        ]);
        let outs = parse_received_outputs(&reply).unwrap();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].one_time_key, hash(PUB_KEY).unwrap());
        assert_eq!(outs[0].key_image, hash(KEY_IMAGE).unwrap());
        assert_eq!(outs[0].amount, 35_184_372_088_832);
        assert!(outs[0].spent);
        assert!(parse_received_outputs(&json!({})).is_err());
    }

    #[test]
    fn reads_signed_key_images() {
        let sig = "ab".repeat(64);
        let reply = json!({ "offset": 0, "signedKeyImages": [{ "keyImage": KEY_IMAGE, "signature": sig }] });
        let ski = parse_signed_key_images(&reply).unwrap();
        assert_eq!(ski, vec![(hash(KEY_IMAGE).unwrap(), [0xab; 64])]);
        let short = json!({ "signedKeyImages": [{ "keyImage": KEY_IMAGE, "signature": "ab" }] });
        assert!(parse_signed_key_images(&short).is_err());
    }

    /// The wallet module's export, from a regtest wallet, verifies as the
    /// sale's key image proof.
    #[test]
    fn the_wallet_modules_signature_is_a_key_image_proof() {
        let reply: Value = serde_json::from_str(include_str!("../tests/data/wallet_module_export.json")).unwrap();
        let outputs = parse_received_outputs(&reply["receivedOutputs"]).unwrap();
        let signed = parse_signed_key_images(&reply["exportSignedKeyImages"]).unwrap();
        assert!(!signed.is_empty());
        for (out, (ki, sig)) in outputs.iter().zip(&signed) {
            assert_eq!(out.key_image, *ki);
            KeyImageProof::from_bytes(sig).verify(&out.one_time_key, ki).unwrap();
        }
        let (ki, mut sig) = signed[0];
        sig[0] ^= 1;
        assert!(KeyImageProof::from_bytes(&sig).verify(&outputs[0].one_time_key, &ki).is_err());
    }
}
