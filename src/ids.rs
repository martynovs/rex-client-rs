//! Nominal resource identifiers. Serde preserves Rex's wire strings.
use serde::{Deserialize, Deserializer, Serialize};
use std::{borrow::Borrow, fmt, str::FromStr};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "expected a {expected_prefix} ID with a nonempty suffix and no whitespace/control characters"
)]
pub struct IdError {
    pub expected_prefix: &'static str,
}

macro_rules! resource_id {
    ($name:ident, $prefix:literal) => {
        /// A validated, nominal Rex ID. Not interchangeable with other ID types.
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn parse(value: impl AsRef<str>) -> Result<Self, IdError> {
                Self::try_from(value.as_ref().to_owned())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid = value.strip_prefix($prefix).is_some_and(|suffix| {
                    !suffix.is_empty()
                        && !suffix.chars().any(|c| c.is_whitespace() || c.is_control())
                });
                if !valid {
                    return Err(IdError {
                        expected_prefix: $prefix,
                    });
                }
                Ok(Self(value))
            }
        }

        impl TryFrom<&str> for $name {
            type Error = IdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::parse(value)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::parse(value)
            }
        }

        impl From<&$name> for $name {
            fn from(value: &$name) -> Self {
                value.clone()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.as_str().fmt(f)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::try_from(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

resource_id!(SessionId, "session:");
resource_id!(BlockId, "block:");

macro_rules! numeric_id {
    ($name:ident) => {
        /// A nonnegative OS identifier; distinct from other numeric ID domains.
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(u64);

        impl $name {
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl From<&$name> for $name {
            fn from(value: &$name) -> Self {
                *value
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

numeric_id!(Uid);
numeric_id!(Gid);
numeric_id!(Pid);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_kind_and_nonempty_suffix() {
        assert!(SessionId::parse("session:test").is_ok());
        assert!(BlockId::parse("block:test").is_ok());
        for invalid in [
            "",
            "session:",
            "block:test",
            "session:has space",
            "session:x\n",
        ] {
            assert!(SessionId::parse(invalid).is_err());
        }
    }

    #[test]
    fn numeric_ids_preserve_numbers_and_reject_negative_values() {
        let gid = Gid::new(20);
        assert_eq!(serde_json::to_string(&gid).unwrap(), "20");
        assert_eq!(serde_json::from_str::<Gid>("20").unwrap(), gid);
        assert!(serde_json::from_str::<Gid>("-1").is_err());
    }

    #[test]
    fn serializes_as_the_original_wire_string() {
        let session = SessionId::parse("session:test").unwrap();
        assert_eq!(serde_json::to_string(&session).unwrap(), "\"session:test\"");
        let decoded: SessionId = serde_json::from_str("\"session:test\"").unwrap();
        assert_eq!(decoded, session);
        assert!(serde_json::from_str::<SessionId>("\"block:test\"").is_err());
        assert!(serde_json::from_str::<BlockId>("\"session:test\"").is_err());
    }
}
