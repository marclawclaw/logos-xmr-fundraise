//! The XMR fundraise program on LEZ: the sales of `fundraise-core`, kept in
//! a root actor and one actor per record, moving tokens with LEZ's token and
//! ATA programs, and reading Monero from each sale's attestation program. See
//! `fundraise_program_types` for the messages, the state, the claims that
//! carry records to the root, the attestation reads, the token calls, and the
//! prototype's trust assumptions (no proof-of-work check).
//!
//! Adapted from zXMR's `zxmr.rs` guest, without its private proof checks.
//! A refused message panics: the transaction fails and changes nothing.

use fundraise_core::{monero::store::Partial, Instruction};
use fundraise_program_types::tokens::{ActorId, TokenPlan};
use fundraise_program_types::{
    applies, attestation, record_account, record_seed, state_seed, AttestationClaims, AttestationMessage, Claim,
    Message, Root, State, Write, MAX_CLOCK_SKEW,
};
use lee_core::{
    account::{AccountId, Actor},
    program::{PdaSeed, ReceiveInput, Response, SyncMessage},
};

lee_core::actor_entrypoint!(handle_message);

fn handle_message(input: &ReceiveInput, message: Message) -> Response {
    let program = input.receiver.program_account_id;
    let root_actor = Actor::new(AccountId::for_public_pda(&program, &PdaSeed::new(state_seed())), program);
    if let Message::Apply { key, expect, write } = message {
        return apply(input, root_actor, &key, expect, write);
    }
    assert_eq!(input.receiver, root_actor, "fundraise: messages go to the program's root actor");
    match message {
        Message::Initialize { deployer, tokens } => {
            assert!(input.pre_state.is_empty(), "fundraise: already initialized");
            require_signer(input, AccountId::new(deployer));
            let mut state = State::new();
            // Sales' domains commit to this deployment.
            state.program.set_program_id(*program.value());
            let root = Root { head: state.program.head(), deployer, tokens };
            Response::set_state(borsh::to_vec(&root).expect("encodes"))
        }
        Message::Execute { caller, now, ix, claims, attestation } => {
            execute(input, program, caller, now, ix, claims, attestation)
                .try_timestamp_window(now..now.saturating_add(MAX_CLOCK_SKEW))
                .expect("fundraise: time window")
        }
        Message::Apply { .. } => unreachable!("handled above"),
    }
}

/// Run `ix` as `caller` (who signed) at `now` on the claimed records: the new
/// root, the records' writes, the attestation read and the token calls.
fn execute(
    input: &ReceiveInput,
    program: AccountId,
    caller: [u8; 32],
    now: u64,
    ix: Vec<u8>,
    claims: Vec<Claim>,
    attestation: Option<AttestationClaims>,
) -> Response {
    require_signer(input, AccountId::new(caller));
    let ix: Instruction = borsh::from_slice(&ix).expect("fundraise: instruction encoding");
    let (root, mut state) = load(input, &claims, attestation.as_ref());
    let out = state.execute(caller, now, ix).unwrap_or_else(|e| panic!("fundraise: {e:?}"));
    let plan = root.tokens.effects(program.value(), &out.effects);
    // The program takes tokens only from its caller (the seller locking the
    // pool and bond): never lend another signer's grant.
    assert!(
        plan.calls.iter().all(|c| c.grant.is_none_or(|g| g.account == caller)),
        "fundraise: an effect takes tokens from someone other than the caller"
    );
    let consulted = state.program.consulted();
    let mut response = finish(program, root, &state, claims);
    // The attestation state the run relied on must be that of the program
    // the sale names, which the sale's record picked: check it there.
    if let Some(att) = consulted {
        let claims = attestation.expect("a run that consulted an attestation was given one");
        response = response.send(expect_message(att, claims));
    }
    send_all(input, response, plan)
}

/// The root and a strict partial state holding the claimed records, reading
/// the claimed attestation state.
fn load(input: &ReceiveInput, claims: &[Claim], attestation: Option<&AttestationClaims>) -> (Root, State) {
    assert!(!input.pre_state.is_empty(), "fundraise: not initialized");
    let root: Root = borsh::from_slice(&input.pre_state).expect("fundraise: root encoding");
    let view = attestation.map(|a| a.view().unwrap_or_else(|e| panic!("fundraise: {e}")));
    let mut state = State::partial(root.head.clone(), view);
    for (i, c) in claims.iter().enumerate() {
        assert!(i == 0 || claims[i - 1].key < c.key, "fundraise: claims must be in strictly increasing key order");
        assert!(!fundraise_program_types::is_chain_key(&c.key), "fundraise: claim {i} is an attestation record");
        state.load(&c.key, c.value.as_deref()).unwrap_or_else(|e| panic!("fundraise: claim {i}: {e:?}"));
    }
    state.make_strict();
    (root, state)
}

/// The new root, and an `Apply` to every claimed record: each checks its
/// claim and stores what the run left.
fn finish(program: AccountId, mut root: Root, state: &State, claims: Vec<Claim>) -> Response {
    root.head = state.program.head();
    let mut response = Response::set_state(borsh::to_vec(&root).expect("encodes"));
    let writes = applies(&claims, state).unwrap_or_else(|k| panic!("fundraise: changed record {k:02x?} not claimed"));
    for (key, expect, write) in writes {
        response = response.send(apply_message(program, key, expect, write));
    }
    response
}

/// The read-only check of `claims` against the attestation program
/// `program`'s root, which checks its records in turn.
fn expect_message(program: [u8; 32], claims: AttestationClaims) -> SyncMessage {
    let to = Actor::new(AccountId::new(attestation::state_account(&program)), AccountId::new(program));
    SyncMessage::new(to, &AttestationMessage::Expect { root: claims.root, claims: claims.claims })
}

/// The token calls of `plan`, after what `response` sends. A call lending a
/// grant needs the transaction to have given it to the root.
fn send_all(input: &ReceiveInput, mut response: Response, plan: TokenPlan) -> Response {
    for call in plan.calls {
        let grants: Vec<Actor> = call.grant.iter().map(actor).collect();
        for g in &grants {
            assert!(
                input.grants.contains(g),
                "fundraise: {} must sign with its actor under {} marked",
                g.account_id,
                g.program_account_id
            );
        }
        response = response.send(SyncMessage {
            to: actor(&call.to),
            message: call.message,
            pda_seeds: call.seed.map(PdaSeed::new).into_iter().collect(),
            grants: grants.into_iter().collect(),
        });
    }
    response
}

fn actor(a: &ActorId) -> Actor {
    Actor::new(AccountId::new(a.account), AccountId::new(a.program))
}

fn apply_message(program: AccountId, key: Vec<u8>, expect: Option<Vec<u8>>, write: Write) -> SyncMessage {
    let seed = PdaSeed::new(record_seed(&key));
    let to = Actor::new(AccountId::new(record_account(program.value(), &key)), program);
    SyncMessage::new(to, &Message::Apply { key, expect, write }).with_pda_seeds([seed])
}

/// A record checks its claim and stores its new value, on the root's word
/// alone.
fn apply(input: &ReceiveInput, root: Actor, key: &[u8], expect: Option<Vec<u8>>, write: Write) -> Response {
    assert_eq!(input.from, Some(root), "fundraise: records take writes from the root alone");
    assert!(input.is_authorized(), "fundraise: the root must name the record's seed");
    let program = input.receiver.program_account_id;
    assert_eq!(*input.receiver.account_id.value(), record_account(program.value(), key), "fundraise: wrong record");
    let held: &[u8] = &input.pre_state;
    assert_eq!(expect.as_deref().unwrap_or(&[]), held, "fundraise: record {key:02x?} does not hold what was claimed");
    match write {
        Write::Keep => Response::keep_state(),
        Write::Put(v) => Response::set_state(v),
        Write::Delete => Response::set_state(Vec::new()),
    }
}

/// The transaction carries `who`'s signature over its actor under this program.
fn require_signer(input: &ReceiveInput, who: AccountId) {
    let actor = Actor::new(who, input.receiver.program_account_id);
    assert!(input.grants.contains(&actor), "fundraise: {who} must sign and declare its actor under this program");
}
