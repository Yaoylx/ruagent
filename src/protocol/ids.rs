//! Structured wire identifiers (§4.8): a turn id is `{run}:{turn}`, a
//! message id `{run}:{turn}:{step}:{index}` — strings on the wire for
//! exact compatibility, parsed strictly at every boundary. Anything
//! that does not fit the shape is a protocol violation with a typed
//! error, never a silently zeroed number.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;
use ts_rs::TS;

/// Why one identifier string is not a valid id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid id {:?}: {}", self.input, self.reason)
    }
}

impl std::error::Error for IdError {}

fn parse_number(segment: &str) -> Result<u64, &'static str> {
    // Strictly digits only: `u64::from_str` accepts a leading `+`
    // (`r:+1` would alias `r:1`), which the wire grammar never
    // carries — signs of either kind are protocol violations.
    if segment.is_empty() || !segment.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("numeric segment");
    }
    segment.parse::<u64>().map_err(|_| "numeric segment")
}

fn parse_parts(input: &str, segments: usize) -> Result<(String, Vec<u64>), IdError> {
    let parts: Vec<&str> = input.split(':').collect();
    if parts.len() != segments {
        return Err(IdError {
            input: input.to_owned(),
            reason: "wrong segment count",
        });
    }
    let run_id = parts[0];
    if run_id.is_empty() {
        return Err(IdError {
            input: input.to_owned(),
            reason: "empty run id",
        });
    }
    let mut numbers = Vec::with_capacity(segments - 1);
    for segment in &parts[1..] {
        match parse_number(segment) {
            Ok(number) => numbers.push(number),
            Err(reason) => {
                return Err(IdError {
                    input: input.to_owned(),
                    reason,
                });
            }
        }
    }
    Ok((run_id.to_owned(), numbers))
}

/// `{run}:{turn}` — the wire identity of one turn.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TurnRef {
    pub run_id: String,
    pub turn: u64,
}

impl fmt::Display for TurnRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.run_id, self.turn)
    }
}

impl FromStr for TurnRef {
    type Err = IdError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (run_id, numbers) = parse_parts(input, 2)?;
        Ok(Self {
            run_id,
            turn: numbers[0],
        })
    }
}

/// `{run}:{turn}:{step}:{index}` — the wire identity of one model
/// message inside its turn.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct MessageRef {
    pub run_id: String,
    pub turn: u64,
    pub step: u64,
    pub index: u64,
}

impl fmt::Display for MessageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}:{}",
            self.run_id, self.turn, self.step, self.index
        )
    }
}

impl FromStr for MessageRef {
    type Err = IdError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (run_id, numbers) = parse_parts(input, 4)?;
        Ok(Self {
            run_id,
            turn: numbers[0],
            step: numbers[1],
            index: numbers[2],
        })
    }
}

macro_rules! string_serde {
    ($ty:ident) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
        impl TS for $ty {
            type WithoutGenerics = Self;
            type OptionInnerType = Self;
            fn name(_cfg: &ts_rs::Config) -> String {
                "string".to_owned()
            }
            fn inline(cfg: &ts_rs::Config) -> String {
                Self::name(cfg)
            }
            fn output_path() -> Option<std::path::PathBuf> {
                None
            }
            fn decl(_cfg: &ts_rs::Config) -> String {
                unreachable!("string-typed id never declares")
            }
            fn decl_concrete(_cfg: &ts_rs::Config) -> String {
                unreachable!("string-typed id never declares")
            }
            fn dependencies(_cfg: &ts_rs::Config) -> Vec<ts_rs::Dependency> {
                Vec::new()
            }
            fn visit_dependencies(_: &mut impl ts_rs::TypeVisitor) {}
            fn visit_generics(_: &mut impl ts_rs::TypeVisitor) {}
        }
    };
}

string_serde!(TurnRef);
string_serde!(MessageRef);

/// A candidate id: a UUID on the wire as its canonical string.
/// Deserialization validates at the serde boundary — a malformed
/// candidate id is a corrupt frame (the event never parses), never a
/// nil uuid discovered after the durable seq was already committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct CandidateId(pub(crate) uuid::Uuid);

impl fmt::Display for CandidateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for CandidateId {
    type Err = IdError;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        uuid::Uuid::parse_str(input).map(Self).map_err(|_| IdError {
            input: input.to_owned(),
            reason: "candidate id must be a uuid",
        })
    }
}

string_serde!(CandidateId);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_strict_rejections() {
        let turn: TurnRef = "run-1-abcdef12:3".parse().unwrap();
        assert_eq!(turn.run_id, "run-1-abcdef12");
        assert_eq!(turn.turn, 3);
        assert_eq!(turn.to_string(), "run-1-abcdef12:3");

        let message: MessageRef = "run:3:1:42".parse().unwrap();
        assert_eq!(message.turn, 3);
        assert_eq!(message.step, 1);
        assert_eq!(message.index, 42);
        assert_eq!(message.to_string(), "run:3:1:42");

        // serde is exactly the display string.
        assert_eq!(
            serde_json::to_string(&turn).unwrap(),
            "\"run-1-abcdef12:3\""
        );
        assert_eq!(
            serde_json::from_str::<TurnRef>("\"run-1-abcdef12:3\"").unwrap(),
            turn
        );

        for bad in [
            "r:1:x",                  // non-numeric segment
            "r::1",                   // empty numeric segment
            "r:1:2:3:4:5",            // too many segments
            "r:-1",                   // negative
            "r:+1",                   // an explicit plus is not a digit
            "r:1:+2:3",               // … in any segment
            "r:1:2:+3",               // … nor the last one
            "r: 1",                   // whitespace is not a digit
            "r:18446744073709551616", // overflow
            ":1",                     // empty run id
            "r:1:2",                  // message shape with three segments
        ] {
            assert!(
                bad.parse::<TurnRef>().is_err() && bad.parse::<MessageRef>().is_err(),
                "{bad} must not parse"
            );
        }
        // Leading zeros are plain digits — the grammar rejects signs,
        // not the written width.
        assert_eq!("r:01".parse::<TurnRef>().unwrap().turn, 1);
        // A turn id is never a message id and vice versa.
        assert!("r:1".parse::<MessageRef>().is_err());
        assert!("r:1:2:3".parse::<TurnRef>().is_err());
    }
}
