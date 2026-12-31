//! Random numbers for the protocol's nonces and challenges, and for passwords.

/// Unpredictable bits from the operating system's random source.
pub(crate) fn random_u64() -> u64 {
    getrandom::u64().expect("internal error: the operating system gave no random bytes")
}
