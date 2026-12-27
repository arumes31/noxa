//! The JSON form of the authorization types as Go's `encoding/json` reads
//! and writes them; `rust/authorization-rs/proof/constants.txt` holds what
//! Go answers, and `rust/MAP.md` lists what stays different.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::capabilities::Capability;
use crate::channel_changes::ChannelChangeKind;
use crate::role_changes::RoleChangeKind;
use crate::roles::{OverrideEffect, Reason};

/// A null leaves a field at its zero value.
pub(crate) fn null_is_zero<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A list; a null in it is an element at its zero value.
pub(crate) fn list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    let list: Vec<Option<T>> = null_is_zero(deserializer)?;
    Ok(list.into_iter().map(Option::unwrap_or_default).collect())
}

/// Go writes a nil slice as null. A list here is never nil, so an empty
/// one is written as Go writes the zero value.
pub(crate) fn write_list<S: Serializer, T: Serialize>(list: &[T], s: S) -> Result<S::Ok, S::Error> {
    if list.is_empty() {
        s.serialize_none()
    } else {
        list.serialize(s)
    }
}

pub(crate) fn is_zero(value: &i64) -> bool {
    *value == 0
}

pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

pub(crate) fn opt_capability_is_empty(value: &Option<Capability>) -> bool {
    value.as_ref().is_none_or(|c| c.as_str().is_empty())
}

pub(crate) fn opt_capability<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Capability>, D::Error> {
    match Option::<String>::deserialize(deserializer)? {
        Some(text) if !text.is_empty() => Ok(Some(Capability::from(text))),
        _ => Ok(None),
    }
}

macro_rules! impl_wire_name_serde {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Serialize for $ty {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.serialize_str(self.as_str())
                }
            }

            impl<'de> Deserialize<'de> for $ty {
                fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                    String::deserialize(deserializer).map(Self::from)
                }
            }
        )*
    };
}

impl_wire_name_serde!(
    Capability,
    OverrideEffect,
    RoleChangeKind,
    ChannelChangeKind
);

impl Serialize for Reason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Reason {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Reason::ALL
            .iter()
            .copied()
            .find(|r| r.as_str() == text)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown reason: {text}")))
    }
}
