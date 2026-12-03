use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

pub const SNAPSHOT: &str = include_str!("../schema/snapshot.json");

/// Preserves absent vs present-null on optional nullable schema properties.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum Field<T> {
    #[default]
    Missing,
    Present(T),
}

impl<T> Field<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

impl<T: Serialize> Serialize for Field<T> {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Missing => Err(serde::ser::Error::custom(
                "Missing must be skipped as a struct field",
            )),
            Self::Present(v) => v.serialize(s),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        T::deserialize(d).map(Self::Present)
    }
}

pub fn required<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<T, D::Error> {
    T::deserialize(d)
}

/// Full signed/unsigned 64-bit JSON integer range, without lossy f64 conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Integer {
    Signed(i64),
    Unsigned(u64),
}

impl From<i64> for Integer {
    fn from(v: i64) -> Self {
        Self::Signed(v)
    }
}

impl From<i32> for Integer {
    fn from(v: i32) -> Self {
        Self::Signed(v.into())
    }
}

impl From<u32> for Integer {
    fn from(v: u32) -> Self {
        Self::Unsigned(v.into())
    }
}

impl From<u64> for Integer {
    fn from(v: u64) -> Self {
        Self::Unsigned(v)
    }
}

/// The JSON literal `false`, distinct from a boolean that can also be `true`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct False;

impl TryFrom<bool> for False {
    type Error = &'static str;

    fn try_from(value: bool) -> std::result::Result<Self, Self::Error> {
        if value {
            Err("expected false")
        } else {
            Ok(Self)
        }
    }
}

impl From<False> for bool {
    fn from(_: False) -> Self {
        false
    }
}

pub trait Method {
    type Request: Serialize + DeserializeOwned;

    type Response: Serialize + DeserializeOwned;

    const NAME: &'static str;
}

pub trait Flavor {
    type Options: Serialize + DeserializeOwned;

    const NAME: &'static str;
}

pub trait BlockEvent {
    type Payload: Serialize + DeserializeOwned;

    const CREATOR: &'static str;

    const NAME: &'static str;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api;
    use serde_json::json;

    #[derive(Debug, Serialize, Deserialize)]
    struct Tri {
        #[serde(default, skip_serializing_if = "Field::is_missing")]
        v: Field<Option<String>>,
    }

    #[test]
    fn missing_null_value() {
        let missing: Tri = serde_json::from_value(json!({})).unwrap();
        let null: Tri = serde_json::from_value(json!({"v":null})).unwrap();
        assert_eq!(missing.v, Field::Missing);
        assert_eq!(null.v, Field::Present(None));
        assert_eq!(serde_json::to_value(missing).unwrap(), json!({}));
        assert_eq!(serde_json::to_value(null).unwrap(), json!({"v":null}));
    }

    #[test]
    fn snapshot_generates() {
        let s: rex_schema::Snapshot = serde_json::from_str(SNAPSHOT).unwrap();
        let g = rex_schema::generate(&s).unwrap();
        assert_eq!(g.manifest.api_revision, api::API_REVISION as u64);
        assert_eq!(g.manifest.fingerprint, api::SCHEMA_FINGERPRINT);
    }

    #[test]
    fn nullable_required_is_required() {
        let s: api::RexProcessResponse = serde_json::from_value(json!({"last_exit":null})).unwrap();
        assert!(s.last_exit.is_none());
        assert!(serde_json::from_value::<api::RexProcessResponse>(json!({})).is_err());
    }

    #[test]
    fn integers_preserve_full_64bit_range() {
        for value in [json!(i64::MIN), json!(u64::MAX)] {
            let typed: Integer = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(typed).unwrap(), value);
        }
    }
}
