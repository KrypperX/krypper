use super::{
    ensure_private_permissions_with_source, open_private_file, sync_parent_directory,
    write_private_file_with_outcome, PrivateFileWriteError, PrivatePermissionsError,
    SettingsIoAction,
};
use crate::tools::permission_policy::PermissionMode;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const MAX_PERMISSION_MODE_BYTES: u64 = 128;

#[derive(Debug)]
pub(in crate::cli) enum PermissionModeSettingsError {
    Io {
        action: SettingsIoAction,
        path: PathBuf,
        source: io::Error,
    },
    Permissions(PrivatePermissionsError),
    NotRegularFile(PathBuf),
    TooLarge(PathBuf),
    InvalidUtf8(PathBuf),
    InvalidValue {
        path: PathBuf,
        reason: &'static str,
    },
    Write(PrivateFileWriteError),
}

impl PermissionModeSettingsError {
    fn io(action: SettingsIoAction, path: &Path, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.to_owned(),
            source,
        }
    }
}

impl fmt::Display for PermissionModeSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => {
                write!(
                    formatter,
                    "cannot {} permission settings '{}': {}",
                    action.verb(),
                    path.display(),
                    source.kind()
                )
            }
            Self::Permissions(error) => fmt::Display::fmt(error, formatter),
            Self::Write(error) => fmt::Display::fmt(error, formatter),
            Self::NotRegularFile(path) => write!(
                formatter,
                "permission settings '{}' are not a regular file",
                path.display()
            ),
            Self::TooLarge(path) => write!(
                formatter,
                "permission settings '{}' are larger than {MAX_PERMISSION_MODE_BYTES} bytes",
                path.display()
            ),
            Self::InvalidUtf8(path) => write!(
                formatter,
                "permission settings '{}' are not valid UTF-8",
                path.display()
            ),
            Self::InvalidValue { path, reason } => write!(
                formatter,
                "invalid permission settings '{}': {reason}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for PermissionModeSettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Permissions(source) => Some(source),
            Self::Write(source) => Some(source),
            _ => None,
        }
    }
}

/// Load the permission preference from its dedicated per-user file.
///
/// This deliberately does not use `KRYPPER_CONFIG`, which may point into a
/// project. A missing file means the conservative Ask mode.
pub(in crate::cli) fn load_permission_mode(
    path: &Path,
) -> Result<PermissionMode, PermissionModeSettingsError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => return Ok(PermissionMode::Ask),
        Err(cause) => {
            return Err(PermissionModeSettingsError::io(
                SettingsIoAction::Inspect,
                path,
                cause,
            ))
        }
    };
    if !metadata.file_type().is_file() {
        return Err(PermissionModeSettingsError::NotRegularFile(path.to_owned()));
    }
    let file = open_private_file(path)
        .map_err(|cause| PermissionModeSettingsError::io(SettingsIoAction::Read, path, cause))?;
    let opened_metadata = file
        .metadata()
        .map_err(|cause| PermissionModeSettingsError::io(SettingsIoAction::Inspect, path, cause))?;
    if !opened_metadata.is_file() {
        return Err(PermissionModeSettingsError::NotRegularFile(path.to_owned()));
    }
    ensure_private_permissions_with_source(path, &opened_metadata, "permission settings")
        .map_err(PermissionModeSettingsError::Permissions)?;
    let mut bytes = Vec::new();
    file.take(MAX_PERMISSION_MODE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|cause| PermissionModeSettingsError::io(SettingsIoAction::Read, path, cause))?;
    if bytes.len() as u64 > MAX_PERMISSION_MODE_BYTES {
        return Err(PermissionModeSettingsError::TooLarge(path.to_owned()));
    }
    let value = std::str::from_utf8(&bytes)
        .map_err(|_| PermissionModeSettingsError::InvalidUtf8(path.to_owned()))?
        .trim();
    PermissionMode::parse(value).map_err(|reason| PermissionModeSettingsError::InvalidValue {
        path: path.to_owned(),
        reason,
    })
}

pub(in crate::cli) fn save_permission_mode(
    path: &Path,
    mode: PermissionMode,
) -> Result<(), PermissionModeSettingsError> {
    let contents = format!("{}\n", mode.as_str());
    write_private_file_with_outcome(
        path,
        contents.as_bytes(),
        "permission settings",
        sync_parent_directory,
    )
    .map_err(PermissionModeSettingsError::Write)
}
