/// One message as the program receives it, for the cycle guest: the
/// program's account, its root's state, and the borsh of the `Message`.
/// Shared by the host (`cycles`) and the guest (`guest/src/bin/cycles.rs`).
#[derive(borsh::BorshSerialize, borsh::BorshDeserialize)]
pub struct Step {
    /// What the step is.
    pub name: String,
    /// The program's account.
    pub program: [u8; 32],
    /// The root actor's state before the message.
    pub root: Vec<u8>,
    /// Borsh of the `Message::Execute`.
    pub message: Vec<u8>,
}
