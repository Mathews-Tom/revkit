//! Common strict documentary evidence parsing primitives.
use std::{fmt, marker::PhantomData};

use serde::{Deserialize, de};

// Independently version the standalone offline evidence contracts.
pub(crate) const OFFLINE_SCHEMA_VERSION: u8 = 1;

// Derived struct deserializers also accept positional sequences. Require maps
// while delegating field validation (including duplicates) to the derived types.
pub(crate) struct Object<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

pub(crate) fn lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn commit_id(value: &str) -> bool {
    (lowercase_hex(value, 40) || lowercase_hex(value, 64)) && value.bytes().any(|b| b != b'0')
}
