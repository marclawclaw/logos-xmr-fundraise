use core::fmt;

/// Why an operation was refused. A refused operation changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The Monero evidence failed a check.
    Monero(monero_lightclient::Error),
    /// The terms are inconsistent.
    InvalidTerms,
    /// The sale address's keys are not valid points.
    InvalidAddress,
    /// The caller may not do this.
    Unauthorized,
    /// No such sale.
    UnknownSale,
    /// No such contribution in this sale.
    UnknownContribution,
    /// The instruction needs the sale's attestation, which was not given.
    AttestationMissing,
    /// The attestation given is not the one the sale reads, or its clock is
    /// not the program's.
    WrongAttestation,
    /// The attestation follows another Monero network.
    WrongNetwork,
    /// The attestation does not check proofs of work; only a `devnet` build
    /// takes it.
    UncheckedPow,
    /// The attestation's tip has already reached the window's start: a sale
    /// opens before its window.
    WindowStarted,
    /// The registration deadline leaves no time for the window to be mined
    /// and confirmed.
    RegistrationTooEarly,
    /// The sale's deadlines outlast the attestation's memory of the blocks
    /// their evidence is in.
    PeriodsOutlastEvidence,
    /// A reorganisation this deep would be followed: confirmations must stay
    /// below the attestation's fork bound.
    ConfirmationsPastForkDepth,
    /// The transaction has too few confirmations.
    NotEnoughConfirmations,
    /// The payment is in a block outside the window.
    OutsideWindow,
    /// The payment is below the minimum contribution.
    BelowMinimum,
    /// This output was registered before.
    AlreadyRegistered,
    /// Registration has closed.
    RegistrationClosed,
    /// The deadline has not passed.
    DeadlineNotPassed,
    /// The attestation trails the clock by more than the sale allows: no
    /// deadline that waits for Monero evidence runs until it catches up.
    ChainBehind,
    /// The key image is already registered.
    KeyImageAlreadyRegistered,
    /// The contribution's key image deadline has passed.
    KeyImageLate,
    /// The key image was registered in time.
    KeyImageRegistered,
    /// The spend is in a block above the window's end: the seller may spend then.
    SpentAfterWindow,
    /// The transaction spends no output whose key image the sale registered.
    NoRegisteredInputs,
    /// The bond was already burned.
    BondBurned,
    /// The bond went back to the seller.
    BondReleased,
    /// Registered outputs still await their key images.
    KeyImagesPending,
    /// Registration has not closed.
    NotClosed,
    /// The account has nothing to claim in this sale.
    NothingToClaim,
    /// The account has already claimed.
    AlreadyClaimed,
    /// Contributions were registered: the pool is theirs.
    PoolSold,
    /// The pool was already reclaimed.
    PoolReclaimed,
    /// An amount does not fit.
    Overflow,
}

impl From<monero_lightclient::Error> for Error {
    fn from(e: monero_lightclient::Error) -> Self {
        Error::Monero(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}
