//! Audited open-enum refinements for Rex's string-valued `kind` fields and the terminal `format` argument.
//! Unknown wire values are preserved, not silently collapsed to a known variant.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

macro_rules! open_kind {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[non_exhaustive]
        pub enum $name {
            $($variant,)+
            Unknown(String),
        }

        impl $name {
            pub fn from_wire(value: impl Into<String>) -> Self {
                let value = value.into();
                match value.as_str() {
                    $($value => Self::$variant,)+
                    _ => Self::Unknown(value),
                }
            }

            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)+
                    Self::Unknown(value) => value,
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer).map(Self::from_wire)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.as_str().fmt(f)
            }
        }
    };
}

open_kind!(ClientKind {
    App => "app",
    Cli => "cli",
    Agent => "agent",
    Other => "other",
});

open_kind!(PrincipalKind {
    Peer => "peer",
    WindowsPeer => "windows_peer",
    Tailscale => "tailscale",
    Anonymous => "anonymous",
});

open_kind!(ActionKind {
    Client => "client",
    Lua => "lua",
    Block => "block",
});

open_kind!(LayerKind {
    Tiled => "tiled",
    Floating => "floating",
});

open_kind!(TargetKind {
    Session => "session",
    Window => "window",
    Block => "block",
    Client => "client",
});

open_kind!(BlockedKind {
    Permission => "permission",
    Question => "question",
    Auth => "auth",
});

// The `format` argument of the terminal `format` method. The schema documents the three values
// in prose only, so this is an explicit rule (see codegen/src/semantic.rs), not an inference.
open_kind!(TerminalFormat {
    Text => "text",
    Html => "html",
    Vt => "vt",
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_kinds_decode_to_variants() {
        let principal: PrincipalKind = serde_json::from_str("\"peer\"").unwrap();
        assert_eq!(principal, PrincipalKind::Peer);
        let client: ClientKind = serde_json::from_str("\"agent\"").unwrap();
        assert_eq!(client, ClientKind::Agent);
    }

    #[test]
    fn terminal_formats_use_their_wire_names() {
        for (format, wire) in [
            (TerminalFormat::Text, "\"text\""),
            (TerminalFormat::Html, "\"html\""),
            (TerminalFormat::Vt, "\"vt\""),
        ] {
            assert_eq!(serde_json::to_string(&format).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<TerminalFormat>(wire).unwrap(),
                format
            );
        }
        assert_eq!(
            serde_json::from_str::<TerminalFormat>("\"markdown\"").unwrap(),
            TerminalFormat::Unknown("markdown".into())
        );
    }

    #[test]
    fn unknown_values_survive_round_trip() {
        let future: LayerKind = serde_json::from_str("\"future-layout\"").unwrap();
        assert_eq!(future, LayerKind::Unknown("future-layout".into()));
        assert_eq!(serde_json::to_string(&future).unwrap(), "\"future-layout\"");
    }
}
