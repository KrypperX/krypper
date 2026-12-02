use crate::harness::context::{MAX_REPOSITORY_CONTEXT_BYTES, MAX_REPOSITORY_CONTEXT_JSON_BYTES};
use serde_json::Value;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(super) enum RepositoryContextReadError {
    Read(PathBuf, io::Error),
    FileTooLarge,
    InvalidJson,
    ExpectedObject,
    ExpectedEntries,
    MissingByteCount,
    ByteCountTooLarge,
    EncodeEntries,
    EntriesTooLarge,
    ByteCountMismatch,
}

impl std::fmt::Display for RepositoryContextReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(path, cause) => write!(
                formatter,
                "cannot read repository context file '{}': {cause}",
                path.display()
            ),
            Self::FileTooLarge => write!(
                formatter,
                "repository context JSON must not exceed {MAX_REPOSITORY_CONTEXT_JSON_BYTES} bytes"
            ),
            Self::InvalidJson => {
                formatter.write_str("repository context file must contain valid JSON")
            }
            Self::ExpectedObject => {
                formatter.write_str("repository context JSON must be an object")
            }
            Self::ExpectedEntries => formatter.write_str(
                "repository context JSON must contain exactly one snippets or modules array",
            ),
            Self::MissingByteCount => {
                formatter.write_str("repository context JSON must include a byte count")
            }
            Self::ByteCountTooLarge => write!(
                formatter,
                "repository context byte count must not exceed {MAX_REPOSITORY_CONTEXT_BYTES}"
            ),
            Self::EncodeEntries => {
                formatter.write_str("repository context entries could not be encoded")
            }
            Self::EntriesTooLarge => write!(
                formatter,
                "repository context entries must not exceed {MAX_REPOSITORY_CONTEXT_BYTES} bytes"
            ),
            Self::ByteCountMismatch => {
                formatter.write_str("repository context byte count does not match its entries")
            }
        }
    }
}

impl std::error::Error for RepositoryContextReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(_, cause) => Some(cause),
            _ => None,
        }
    }
}

pub(super) fn read_repository_context_json(
    path: &Path,
) -> Result<Value, RepositoryContextReadError> {
    let file = std::fs::File::open(path)
        .map_err(|cause| RepositoryContextReadError::Read(path.to_owned(), cause))?;
    let mut bytes = Vec::new();
    file.take((MAX_REPOSITORY_CONTEXT_JSON_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|cause| RepositoryContextReadError::Read(path.to_owned(), cause))?;
    if bytes.len() > MAX_REPOSITORY_CONTEXT_JSON_BYTES {
        return Err(RepositoryContextReadError::FileTooLarge);
    }

    let context: Value =
        serde_json::from_slice(&bytes).map_err(|_| RepositoryContextReadError::InvalidJson)?;
    if !context.is_object() {
        return Err(RepositoryContextReadError::ExpectedObject);
    }
    let context_entries = match (
        context.get("snippets").filter(|value| value.is_array()),
        context.get("modules").filter(|value| value.is_array()),
    ) {
        (Some(entries), None) | (None, Some(entries)) => entries,
        _ => return Err(RepositoryContextReadError::ExpectedEntries),
    };
    let Some(context_bytes) = context.get("bytes").and_then(Value::as_u64) else {
        return Err(RepositoryContextReadError::MissingByteCount);
    };
    if context_bytes > MAX_REPOSITORY_CONTEXT_BYTES as u64 {
        return Err(RepositoryContextReadError::ByteCountTooLarge);
    }
    let measured_bytes = serde_json::to_vec(context_entries)
        .map_err(|_| RepositoryContextReadError::EncodeEntries)?
        .len();
    if measured_bytes > MAX_REPOSITORY_CONTEXT_BYTES {
        return Err(RepositoryContextReadError::EntriesTooLarge);
    }
    if context_bytes != measured_bytes as u64 {
        return Err(RepositoryContextReadError::ByteCountMismatch);
    }
    Ok(context)
}
