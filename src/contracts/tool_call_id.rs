use std::fmt;

const MAX_TOOL_CALL_ID_BYTES: usize = 256;

/// A bounded opaque identifier supplied with one provider tool call.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ToolCallId(String);

/// Why a provider tool call ID did not meet the correlation contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToolCallIdError;

impl ToolCallId {
    /// Validates a nonempty ASCII ID of at most 256 bytes using the
    /// provider-independent correlation alphabet.
    pub fn parse(value: &str) -> Result<Self, ToolCallIdError> {
        if value.is_empty()
            || value.len() > MAX_TOOL_CALL_ID_BYTES
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-')
            })
        {
            return Err(ToolCallIdError);
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the validated opaque ID without transforming it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ToolCallIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("provider tool call ID is invalid")
    }
}

impl std::error::Error for ToolCallIdError {}

#[cfg(test)]
mod tests {
    use super::ToolCallId;

    #[test]
    fn accepts_the_minimum_and_maximum_allowed_lengths() {
        assert_eq!(ToolCallId::parse("a").unwrap().as_str(), "a");
        let maximum = "a".repeat(256);
        assert_eq!(
            ToolCallId::parse(&maximum).unwrap().as_str(),
            maximum.as_str()
        );
    }

    #[test]
    fn rejects_empty_and_over_limit_ids() {
        assert!(ToolCallId::parse("").is_err());
        assert!(ToolCallId::parse(&"a".repeat(257)).is_err());
    }

    #[test]
    fn rejects_non_ascii_and_characters_outside_the_provider_id_alphabet() {
        for invalid in ["é", "call/id", "call id", "call@id", "call%id"] {
            assert!(ToolCallId::parse(invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[test]
    fn accepts_all_documented_punctuation() {
        assert_eq!(
            ToolCallId::parse("A-z_09.:-").unwrap().as_str(),
            "A-z_09.:-"
        );
    }
}
