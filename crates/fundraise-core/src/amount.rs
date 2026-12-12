//! A 128-bit amount in JSON, as a decimal string.
//!
//! JSON numbers are doubles in most readers, and `serde` cannot buffer a
//! `u128` for an internally tagged enum such as [`crate::Instruction`]. Such
//! amounts are written as decimal strings; reading also accepts a plain number
//! that fits in 64 bits. Borsh is unaffected.

use alloc::string::ToString;
use core::fmt;

use serde::{de, Deserializer, Serializer};

pub(crate) fn serialize<S: Serializer>(amount: &u128, s: S) -> Result<S::Ok, S::Error> {
    if s.is_human_readable() {
        s.serialize_str(&amount.to_string())
    } else {
        s.serialize_u128(*amount)
    }
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
    struct Amount;

    impl de::Visitor<'_> for Amount {
        type Value = u128;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an amount, as a decimal string or a number")
        }

        fn visit_str<E: de::Error>(self, s: &str) -> Result<u128, E> {
            s.parse().map_err(|_| E::invalid_value(de::Unexpected::Str(s), &self))
        }

        fn visit_u64<E: de::Error>(self, n: u64) -> Result<u128, E> {
            Ok(n.into())
        }

        fn visit_u128<E: de::Error>(self, n: u128) -> Result<u128, E> {
            Ok(n)
        }
    }

    if d.is_human_readable() {
        d.deserialize_any(Amount)
    } else {
        d.deserialize_u128(Amount)
    }
}

/// An optional amount, the same way (`null` for none).
pub(crate) mod option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Amount(#[serde(with = "super")] u128);

    pub(crate) fn serialize<S: Serializer>(amount: &Option<u128>, s: S) -> Result<S::Ok, S::Error> {
        amount.map(Amount).serialize(s)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u128>, D::Error> {
        Ok(Option::<Amount>::deserialize(d)?.map(|a| a.0))
    }
}
