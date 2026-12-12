# logos-xmr-fundraise: a LEZ token sale that takes XMR

A token sale on LEZ that takes XMR directly, the way Ethereum's 2014 sale took
bitcoin. Buyers pay XMR to the seller's Monero address from any wallet, register
the payment on LEZ with a payment proof, and later claim their share of a token
pool. The seller ends up with real XMR at its own address: no bridge and no
vault are involved.

The design comes from zXMR's
[docs/xmr-sale.md](https://github.com/marclawclaw/zxmr/blob/master/docs/xmr-sale.md),
the "direct, with a seller bond" variant. Monero is read through the
[Monero attestation](https://github.com/marclawclaw/logos-monero-attestation),
a Monero light client on LEZ, which this app is listed as a consumer of.

Status: started. See [Status](#status).

## Terms

A sale's terms are fixed when it opens. The program has no admin, and no term
can change afterwards.

| Term | Meaning |
|---|---|
| Sale address | The seller's Monero address. Contributions are payments to it. |
| Window | Monero heights `A` to `B`, inclusive. Heights rather than timestamps, because miners can skew timestamps by about 2 hours. |
| Pool | The `P` tokens on sale, locked in the program when the sale opens, before `A`. Often 50% of the supply; the rest goes to a treasury, which isn't the program's concern. |
| Confirmations | How deep a payment's block must be before it can be registered. |
| Minimum contribution | The smallest payment that can be registered. |
| Registration deadline | A LEZ time `R`, set long enough after `B` for its headers to become final. Pushed back while the attestation stalls. |
| Bond | An amount of a stable LEZ asset the seller locks when the sale opens, and the reporter's share of it if it's burned. |
| Key image period | How long the seller has, after a contribution is registered, to register the key image of the output it paid. |
| Report period | How long after the last key image deadline watchers have to report an early spend, before the bond can go back. |
| Attestation | The attestation program the sale reads Monero from, named by its account and the hash of its config. |

There is no cap and no refund. Every piconero paid to the sale address in a
block within the window, and registered in time, counts. Everything else stays
with the seller and earns nothing: payments before `A` or after `B`, and
payments nobody registers.

## Flow

The sale runs on two clocks: its window is in Monero heights, its deadlines
in LEZ time.

```mermaid
flowchart LR
    subgraph MON["Monero heights"]
        direction LR
        H0["Below A: payments don't count"] --> HW["A to B: payments count"]
        HW --> HC["Above B: registered outputs may be spent"]
    end
    subgraph LEZ["LEZ time"]
        direction LR
        T0["Open: pool and bond locked, before A"] --> T1["Registrations and key images, until R"]
        T1 --> T2["After R: total fixed, claims"]
        T2 --> T3["Report period after the last key image deadline: bond back"]
    end
    HW -. "registered once confirmed" .-> T1
```

1. **Open.** The seller opens the sale with its terms, before the attestation
   reaches height `A`. The same message locks the pool and the bond.
2. **Contribute.** A buyer pays the sale address from any Monero wallet, in a
   block between heights `A` and `B`. The wallet keeps the transaction key
   (`get_tx_key`).
3. **Register.** Once the payment has its confirmations on the attestation,
   anyone sends `Register` with the payment proof, built from the transaction
   key, whose message names the sale and the LEZ account to credit. The
   program checks that:
   * the transaction is in a main-chain block between heights `A` and `B`, with
     the confirmations required;
   * the output pays the sale address the amount, at least the minimum;
   * the output hasn't been registered before, in this sale or any other on
     the same attestation (the record is keyed by the output's one-time key).

   It then credits the amount to the account. Only the payer can make the
   proof, and since the proof names the account, seeing it doesn't let anyone
   register the payment for another account. Registration closes at `R`.
4. **Register key images.** For every registered output, the seller registers
   its key image before the key image deadline. Only the seller can, since it
   holds the spend key; anyone may send the proof.
5. **Claim.** Once `R` has passed, the total `T` is fixed. Each account claims
   `P × amount / T`, rounded down. Any rounding remainder stays in the
   program.
6. **Bond back.** After the last key image deadline and the report period, if
   every key image was registered and no early spend was proven, the bond goes
   back to the seller.

A buyer's part:

```mermaid
sequenceDiagram
    autonumber
    participant W as Buyer's Monero wallet
    participant M as Monero
    participant A as Attestation program
    participant S as Sale program
    W->>M: Pay the sale address, in a block from A to B
    Note over W: Keeps the transaction key
    M-->>A: Relayers submit the headers
    W->>W: Build the payment proof from the transaction key, naming the sale and a LEZ account
    W->>S: Register: transaction, inclusion proof, payment proof
    S->>A: Expect: the headers the check read
    Note over S: Checks the block is in A to B with enough confirmations, the output pays the sale address and was never registered, then credits the account
    Note over S: R passes, the total is fixed
    W->>S: Claim, signed by the LEZ account
    S-->>W: pool x amount / total tokens
```

A sale's states: registration and the bond run side by side.

```mermaid
stateDiagram-v2
    [*] --> Sale: OpenSale, before height A
    state Sale {
        [*] --> Registering
        Registering --> Closed: R passed, fixed by Close, Claim or ReleaseBond
        Closed --> [*]: every account claimed
        --
        [*] --> Locked
        Locked --> Burned: early spend or missed key image reported
        Locked --> Released: report period over, every key image in
        Burned --> [*]
        Released --> [*]
    }
```

## Recycling, and the bond

A payment to the sale address returns to the seller, so the seller can buy
from itself and dilute everyone else's share. Without a further rule that
needs almost no XMR: Monero lets an output be spent again 10 blocks after it's
received, so the seller could pay itself, wait 20 minutes and pay itself again,
about 500 times in a 7-day window.

Monero's `unlock_time` is not relied on: few wallets set it, it would lock the
buyer's change too, and the FCMP++ upgrade is set to remove it. Instead:

* **Registered outputs may not be spent before `B`.** The seller registers the
  key image of each registered output before its deadline (the key image
  period after the registration). Anyone who sees one of those key images used
  in a block at or below `B` reports it with the attestation (`ReportSpend`).
  Detection works backwards: once a key image is registered, a spend from any
  earlier block can be proven.
* **A violation burns the bond.** A proven spend before `B`, or a missed key
  image deadline (`MissedKeyImage`), burns the seller's bond, apart from a
  reward to whoever reported it. The sale goes on, and buyers still claim.
  The seller can't escape the rule by withholding a key image: a missing key
  image burns the bond as surely as a spend.

The seller's duties for each registered output:

```mermaid
flowchart TD
    REG["A contribution is registered"] --> KI{"Seller registers the output's key image before its deadline?"}
    KI -- no --> MISS["Anyone sends MissedKeyImage"]
    KI -- yes --> SP{"Output spent in a block at or below B?"}
    SP -- yes --> REP["Anyone sends ReportSpend with the spending transaction"]
    SP -- "no, or only after B" --> OK["Report period passes: ReleaseBond returns the bond"]
    MISS --> BURN["Bond burned, less the reporter's reward"]
    REP --> BURN
    BURN --> GO["The sale goes on: buyers still claim"]
```

With the rule, faking `X` XMR of contributions takes `X` XMR held for the
whole window. The seller gets it back afterwards, so this only raises the cost
of faking from nothing to the capital it locks up. The bond is what makes
cheating a loss:

* **Why a bond, and its size.** Burning the seller's token allocation doesn't
  deter: a token holder owns a share of the supply, and a seller that fakes
  its way to most of the sale holds most of what's left after its treasury is
  burned, plus the buyers' XMR. What a cheat can gain is at most the pool's
  share of the token's value. So the bond, in a stable LEZ asset, should be
  worth at least the pool at the sale price: for example USDL worth 1,000 XMR
  for a 1,000 XMR raise. With no cap, the raise isn't known in advance, so the
  program doesn't size the bond: it's a term buyers check against what they
  expect the sale to raise.
* **Why burn rather than pay buyers.** Paying the bond to buyers pro rata would
  return `X / (X + Y)` of it to a seller that faked `X` against `Y` of real
  contributions: the more it cheats, the more of its own bond it gets back.
  Burning costs it the whole bond, whatever it faked.

The seller's wallet must therefore not spend any output received in the
window until `B` has passed: monero-wallet-rpc's `freeze` does that.

## What is trusted

* **The attestation is honest and live.** As for zXMR: one honest watcher per
  challenge window and relayers pushing the window's headers. If headers stall,
  payments made in time can't be registered, so `R` is pushed back while the
  attestation lags, as zXMR's deadlines are.
* **Someone watches for early spends.** The reporter's reward pays for it.
* **The program is what it claims to be.** LEZ v0.4.1 can't check another
  program's image id, so the sale records the attestation's image id as the
  seller declared it, and buyers check the deployment off-chain.

## Privacy

`Register` makes public the transaction, the sale address, the amount and the
LEZ account it's credited to. It doesn't reveal the transaction key or anything
else about the buyer's wallet. A buyer who wants to keep the LEZ side apart can
register for a fresh account.

## Layout

| Path | What |
|---|---|
| [`crates/fundraise-core`](crates/fundraise-core) | The sale as a pure state machine, reached through an `Instruction` enum, with its tests. |
| `module/` | `xmr_fundraise_module`, the Logos core module: builds the evidence and submits instructions. |
| `program/fundraise_program_types` | The program's messages, record layout, token calls and the client's dry run. |
| `program/methods` | The guest (`guest/src/bin/fundraise.rs`), built with risc0-build, and `cycles`, which measures it. |

The Monero light client and evidence checks (`monero-lightclient`) and the
attestation program's types (`monero-attestation-types`) come from
[logos-monero-attestation](https://github.com/marclawclaw/logos-monero-attestation),
pinned by its tag `v0.1.0`. A sale reads an attestation program deployed
from that repository's guest: `OpenSale` names it by its account and the
hash of its config, whose domain tag is `"Monero attestation config v1"`.

The module reads Monero from `monero_node_module` itself (`/get_transactions`
and `get_block`, about 40 lines) rather than through
`monero_attestation_module`'s `evidence` and `block`. Calling that module
would add a flake input and a module to install, and remove no code: the
tests and the regtest test still need a node stand-in. Worth revisiting once
the attestation module is in a catalogue.

## Cycles

LEZ caps a transaction at 10M cycles. Each message's cost is mostly its
Monero check, so every message fits in one transaction:

| Message | Cycles | Records claimed | Attestation records read | Message bytes |
|---|---:|---:|---:|---:|
| OpenSale | 1,990,000 | 1 | 0 | 645 |
| Register | 2,950,000 | 3 | 2 | 1,600 to 1,700 |
| RegisterKeyImage | 3,120,000 to 3,150,000 | 3 | 0 | 955 |
| ReportSpend | 180,000 | 3 | 2 | 1,634 |
| MissedKeyImage | 60,000 | 2 | 0 | 789 |
| Close | 31,000 | 1 | 0 | 821 |
| Claim | 53,000 | 2 | 0 | 641 |
| ReleaseBond | 45,000 | 1 | 0 | 821 |
| ReclaimPool | 43,000 | 1 | 0 | 821 |

Measured on logos-monero-attestation v0.1.0's crates; on zXMR's, before the
switch, every count was within 0.5% of these (the same code; `Register`
varies by a few thousand cycles with its random proof).

`Register` is one payment proof; `RegisterKeyImage` one key image proof;
`ReportSpend` reads a transaction's key images and needs no curve
arithmetic. `OpenSale` decodes the sale address's keys as curve points.

The counts are the program's own work in RISC Zero's executor, with the
guest's accelerated curve arithmetic: decoding the message and the root,
loading the claims and the attestation's records, running the instruction,
planning the token calls, and computing the writes and the new root
(`program/methods/guest/src/bin/cycles.rs`). A transaction also runs LEZ's
framing, an `Apply` on each claimed record, the attestation's `Expect` when
it reads one, and the token calls. They are not measured here. zXMR's
similar messages, measured whole on a sequencer, cost 0.35M to 0.65M
cycles beyond their proof checks (its docs/gas.md: `ProveDeposit` 3.34M
with a 2.7M payment proof, `RegisterDepositKeyImage` 3.44M with a 3.07M key
image proof). Expect about 3.5M for a `Register` and 3.8M for a
`RegisterKeyImage`.

```sh
cd program/methods && cargo run --release -p fundraise-cycles
```

The guest is built locally (risc0 toolchain, no Docker), so its image id is
not reproducible across machines.

## Status

Done:

* `crates/fundraise-core`: the sale's logic and its tests, including the
  attacks: a double registration (also across sales on one attestation), a
  proof re-aimed at another account or sale, payments outside the window, too
  few confirmations, early spends (proven after the fact too), missed key
  images, pro-rata rounding, and a stalled attestation pushing `R` back.
* `program/fundraise_program_types`: the program's messages, record layout,
  token calls and the client's dry run, tested by running a sale from each
  message's claims alone.
* README diagrams: the phases on both clocks, a buyer, the seller's duties,
  the sale's states.
* `module/`: `xmr_fundraise_module`, started (flake.nix, metadata.json,
  rust-lib). `lib.rs` has the pure logic over `Monero`, `Wallet` and `Lez`
  traits: reads (`root`, `sale`, `holding`, `contribution`, `status` with the
  phase and share), `open_sale`, `register` (a proof for every output of a
  txid that pays the sale address, tx key from the wallet or supplied),
  `key_images` (the seller's pending `RegisterKeyImage`s), `report_spend`, and
  `submit` (dry run, then declare root, caller, claimed records, the
  attestation's root and records, token actors). `glue.rs` exposes them as
  module calls returning `{ ok, result | error }`.
* Module tests (`module/rust-lib/tests`): an in-memory LEZ runs each message
  as the guest would (the caller signs; claimed records, the attestation's
  root and records as stored and declared; every token actor declared; only
  claimed records change) over a synthetic Monero chain, with buyer and
  seller wallets. Every call and its refusals are tested, and that each
  account a message declares is needed.
* CI: the module's lints and tests (`module`) and its `nix build`
  (`module-nix`), which compiles the glue against the generated clients.

* Module calls `sales` (pages through sales) and `scan_spends` (a watcher's
  scan of up to 1000 Monero blocks in a sale's window for spends of its
  registered key images), tested in memory.
* The guest (`program/methods`), adapted from zXMR's, and its cycles above.
  CI checks it with clippy on the host target; it does not build the ELF.
* On logos-monero-attestation v0.1.0's crates in place of zXMR's.
* A regtest test of the module (`module/rust-lib/tests/regtest.rs`, ignored by
  default): register from the wallet's tx key and from a given key, the
  seller's key images, an early spend found by `scan_spends` and reported.
  It passes locally (about a minute, monero v0.18.5.5).

Next:

1. Deploy to a LEZ sequencer and drive a sale end to end, measuring whole
   transactions (zXMR's `smoke`).
2. The fundraise UI, a Basecamp app of its own in this repo.
3. Later: private proof checks as in zXMR's docs/gas.md.

No contribution index on chain: a per-account or per-sale list would cost
every `Register` another claimed record (more cycles and bytes) and grow
without bound. A buyer knows its own payments (txids, so `contribution`
finds them by one-time key); the seller's wallet knows every output the sale
address received; `sales` and `scan_spends` cover listing sales and
watching.

## Build and test

```sh
cargo test --workspace
cargo test --manifest-path program/Cargo.toml
# The module, and its regtest test (monerod and monero-wallet-rpc on PATH:
# tools/install-monero.sh):
cargo test --manifest-path module/rust-lib/Cargo.toml --no-default-features
cargo test --manifest-path module/rust-lib/Cargo.toml --no-default-features --test regtest -- --ignored
# The guest, and its cycles:
cd program/methods && cargo run --release -p fundraise-cycles
# The logic as the program's guest builds it:
cargo build -p fundraise-core --no-default-features --target riscv32imac-unknown-none-elf
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option. Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in this work,
as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
