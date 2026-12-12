//! The program's work on each recorded message, timed in cycles: what
//! `fundraise.rs` does for an `Execute` (decode the message and the root,
//! load the claims and the attestation's, run the instruction, plan the
//! token calls, compute the records' writes and the new root), without LEZ's
//! own framing and the other actors' runs (the records' `Apply`, the
//! attestation's `Expect`, the token calls).

use std::hint::black_box;

use fundraise_core::{monero::store::Partial, Instruction};
use fundraise_program_types::{applies, Message, Root, State};
use risc0_zkvm::guest::env;

include!("../../../step.rs");

fn main() {
    let input: Vec<u8> = env::read();
    let steps: Vec<Step> = borsh::from_slice(&input).unwrap();
    let mut out: Vec<(String, u64)> = Vec::new();
    for step in steps {
        let start = env::cycle_count();
        let Message::Execute { caller, now, ix, claims, attestation } = borsh::from_slice(&step.message).unwrap()
        else {
            panic!("{}: not an Execute", step.name)
        };
        let ix: Instruction = borsh::from_slice(&ix).unwrap();
        let root: Root = borsh::from_slice(&step.root).unwrap();
        let view = attestation.as_ref().map(|a| a.view().unwrap());
        let mut state = State::partial(root.head.clone(), view);
        for c in &claims {
            state.load(&c.key, c.value.as_deref()).unwrap();
        }
        state.make_strict();
        let o = state.execute(caller, now, ix).unwrap_or_else(|e| panic!("{}: {e:?}", step.name));
        let plan = root.tokens.effects(&step.program, &o.effects);
        let writes = applies(&claims, &state).unwrap();
        let head = borsh::to_vec(&Root { head: state.program.head(), ..root }).unwrap();
        black_box((plan, writes, head, attestation));
        out.push((step.name, env::cycle_count() - start));
    }
    env::commit(&out);
}
