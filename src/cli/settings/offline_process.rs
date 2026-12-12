//! Host-owned offline process settings and root-separation policy.

use super::{
    ensure_private_permissions_with_source, open_private_file, persist_private_file,
    PrivateFileWriteError, PrivatePermissionsError,
};
use crate::OfflineCargoPolicy;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const OFFLINE_PROCESS_FILE: &str = "offline-process.json";
const MAX_OFFLINE_PROCESS_BYTES: u64 = 4096;
pub(super) const OFFLINE_PROCESS_SETTINGS_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OfflineProcessSettings {
    pub(super) version: u32,
    pub(super) toolchain_root: PathBuf,
    pub(super) registry_root: PathBuf,
}

pub(in crate::cli) struct OfflineProcessConfiguration {
    pub(in crate::cli) toolchain_root: PathBuf,
    pub(in crate::cli) registry_root: PathBuf,
    pub(in crate::cli) policy: OfflineCargoPolicy,
}

#[derive(Debug)]
pub(in crate::cli) struct RootSeparationError(&'static str);

impl fmt::Display for RootSeparationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for RootSeparationError {}

#[derive(Debug)]
pub(in crate::cli) enum OfflineProcessSettingsError {
    UnsupportedPlatform,
    RelativeProcessRoots,
    CannotVerifyProcessRootSeparation(RootSeparationError),
    OverlappingProcessRoots,
    CapturedRootsRejected(RootSeparationError),
    CannotVerifySettingsSeparation(RootSeparationError),
    OverlappingSettingsRoot,
    RelativeSettingsDirectory,
    UnresolvableSettingsDirectory,
    SettingsPathNotDirectory,
    RootIo(&'static str, io::Error),
    RootPolicy(crate::OfflineCargoPolicyError),
    MissingDirectory,
    FileIo(&'static str, PathBuf, io::Error),
    NotRegularFile(PathBuf),
    Permissions(PrivatePermissionsError),
    TooLarge(PathBuf),
    InvalidFormat(PathBuf),
    UnsupportedVersion(PathBuf),
    Encode,
    Write(PrivateFileWriteError),
}

impl fmt::Display for OfflineProcessSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => formatter.write_str("the offline process profile is currently available only on Linux"),
            Self::RelativeProcessRoots => formatter.write_str("toolchain and offline registry roots must be absolute paths"),
            Self::CannotVerifyProcessRootSeparation(_) => formatter.write_str("cannot verify offline process roots are disjoint"),
            Self::OverlappingProcessRoots | Self::CapturedRootsRejected(_) => formatter.write_str("toolchain and offline registry roots must be disjoint"),
            Self::CannotVerifySettingsSeparation(_) => formatter.write_str("cannot verify offline roots are disjoint from private user settings"),
            Self::OverlappingSettingsRoot => formatter.write_str("toolchain and offline registry roots must be disjoint from the private user settings directory"),
            Self::RelativeSettingsDirectory => formatter.write_str("private user settings directory must be absolute"),
            Self::UnresolvableSettingsDirectory => formatter.write_str("private user settings directory is not safely resolvable"),
            Self::SettingsPathNotDirectory => formatter.write_str("private user settings path is not a directory"),
            Self::RootIo(action, source) => write!(formatter, "{action}: {}", source.kind()),
            Self::RootPolicy(source) => write!(formatter, "offline process roots are unavailable: {source}"),
            Self::MissingDirectory => formatter.write_str("offline process settings must be stored inside the private user settings directory"),
            Self::FileIo(action, path, source) => write!(formatter, "cannot {action} offline process settings '{}': {}", path.display(), source.kind()),
            Self::NotRegularFile(path) => write!(formatter, "offline process settings '{}' are not a regular file", path.display()),
            Self::Permissions(source) => fmt::Display::fmt(source, formatter),
            Self::TooLarge(path) => write!(formatter, "offline process settings '{}' exceed {MAX_OFFLINE_PROCESS_BYTES} bytes", path.display()),
            Self::InvalidFormat(path) => write!(formatter, "offline process settings '{}' are invalid or unsupported", path.display()),
            Self::UnsupportedVersion(path) => write!(formatter, "offline process settings '{}' use an unsupported version", path.display()),
            Self::Encode => formatter.write_str("offline process settings could not be encoded"),
            Self::Write(source) => fmt::Display::fmt(source, formatter),
        }
    }
}

impl std::error::Error for OfflineProcessSettingsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RootIo(_, source) | Self::FileIo(_, _, source) => Some(source),
            Self::RootPolicy(source) => Some(source),
            Self::CannotVerifyProcessRootSeparation(source)
            | Self::CannotVerifySettingsSeparation(source)
            | Self::CapturedRootsRejected(source) => Some(source),
            Self::Permissions(source) => Some(source),
            Self::Write(source) => Some(source),
            _ => None,
        }
    }
}

/// Validate and capture the two preprovisioned roots without installing or downloading anything.
/// The returned policy pins the root identities for use by the current task.
pub(in crate::cli) fn prepare_offline_process_configuration(
    toolchain_root: &Path,
    registry_root: &Path,
    private_settings_directory: &Path,
) -> Result<OfflineProcessConfiguration, OfflineProcessSettingsError> {
    use OfflineProcessSettingsError as Error;

    if !cfg!(target_os = "linux") {
        return Err(Error::UnsupportedPlatform);
    }
    if !toolchain_root.is_absolute() || !registry_root.is_absolute() {
        return Err(Error::RelativeProcessRoots);
    }
    let toolchain_root = std::fs::canonicalize(toolchain_root)
        .map_err(|error| Error::RootIo("cannot resolve toolchain root", error))?;
    let registry_root = std::fs::canonicalize(registry_root)
        .map_err(|error| Error::RootIo("cannot resolve offline registry root", error))?;
    if crate::tools::process::paths_overlap_with_mounts(&toolchain_root, &registry_root)
        .map_err(|reason| Error::CannotVerifyProcessRootSeparation(RootSeparationError(reason)))?
    {
        return Err(Error::OverlappingProcessRoots);
    }
    let private_settings_directory =
        resolve_private_settings_directory(private_settings_directory)?;
    if crate::tools::process::paths_overlap_with_mounts(
        &toolchain_root,
        &private_settings_directory,
    )
    .map_err(|reason| Error::CannotVerifySettingsSeparation(RootSeparationError(reason)))?
        || crate::tools::process::paths_overlap_with_mounts(
            &registry_root,
            &private_settings_directory,
        )
        .map_err(|reason| Error::CannotVerifySettingsSeparation(RootSeparationError(reason)))?
    {
        return Err(Error::OverlappingSettingsRoot);
    }
    let policy =
        OfflineCargoPolicy::new(&toolchain_root, &registry_root).map_err(Error::RootPolicy)?;
    policy
        .validate_roots_are_disjoint()
        .map_err(|reason| Error::CapturedRootsRejected(RootSeparationError(reason)))?;
    Ok(OfflineProcessConfiguration {
        toolchain_root,
        registry_root,
        policy,
    })
}

/// Resolve the host-owned settings directory even before first setup creates it.
/// Existing ancestors are canonicalized so symlink aliases cannot make a trusted
/// process root appear separate from the directory that stores user secrets.
fn resolve_private_settings_directory(path: &Path) -> Result<PathBuf, OfflineProcessSettingsError> {
    use OfflineProcessSettingsError as Error;

    if !path.is_absolute() {
        return Err(Error::RelativeSettingsDirectory);
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(Error::UnresolvableSettingsDirectory);
            }
            _ => normalized.push(component.as_os_str()),
        }
    }

    let mut candidate = normalized;
    let mut missing_components = Vec::new();
    loop {
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {
                let metadata = fs::metadata(&candidate).map_err(|error| {
                    Error::RootIo("cannot resolve private user settings directory", error)
                })?;
                if !metadata.is_dir() {
                    return Err(Error::SettingsPathNotDirectory);
                }
                let mut resolved = fs::canonicalize(&candidate).map_err(|error| {
                    Error::RootIo("cannot resolve private user settings directory", error)
                })?;
                for component in missing_components.into_iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = candidate.file_name() else {
                    return Err(Error::UnresolvableSettingsDirectory);
                };
                missing_components.push(PathBuf::from(name));
                candidate = candidate
                    .parent()
                    .ok_or(Error::UnresolvableSettingsDirectory)?
                    .to_path_buf();
            }
            Err(error) => {
                return Err(Error::RootIo(
                    "cannot inspect private user settings directory",
                    error,
                ));
            }
        }
    }
}

/// Load the host-owned configuration from its private per-user location. This path is never
/// derived from `REJENTT_CONFIG`, the current workspace, or a task argument.
pub(in crate::cli) fn load_offline_process_configuration(
    path: &Path,
) -> Result<Option<OfflineProcessConfiguration>, OfflineProcessSettingsError> {
    use OfflineProcessSettingsError as Error;

    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::FileIo("inspect", path.to_owned(), error)),
    };
    if !metadata.file_type().is_file() {
        return Err(Error::NotRegularFile(path.to_owned()));
    }
    let file =
        open_private_file(path).map_err(|error| Error::FileIo("read", path.to_owned(), error))?;
    let opened_metadata = file
        .metadata()
        .map_err(|error| Error::FileIo("inspect", path.to_owned(), error))?;
    if !opened_metadata.is_file() {
        return Err(Error::NotRegularFile(path.to_owned()));
    }
    ensure_private_permissions_with_source(path, &opened_metadata, "offline process settings")
        .map_err(Error::Permissions)?;
    let mut bytes = Vec::new();
    file.take(MAX_OFFLINE_PROCESS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Error::FileIo("read", path.to_owned(), error))?;
    if bytes.len() as u64 > MAX_OFFLINE_PROCESS_BYTES {
        return Err(Error::TooLarge(path.to_owned()));
    }
    let settings: OfflineProcessSettings =
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidFormat(path.to_owned()))?;
    if settings.version != OFFLINE_PROCESS_SETTINGS_VERSION {
        return Err(Error::UnsupportedVersion(path.to_owned()));
    }
    let private_settings_directory = path.parent().ok_or(Error::MissingDirectory)?;
    prepare_offline_process_configuration(
        &settings.toolchain_root,
        &settings.registry_root,
        private_settings_directory,
    )
    .map(Some)
}

pub(in crate::cli) fn save_offline_process_configuration(
    path: &Path,
    toolchain_root: &Path,
    registry_root: &Path,
) -> Result<(), OfflineProcessSettingsError> {
    use OfflineProcessSettingsError as Error;

    let private_settings_directory = path.parent().ok_or(Error::MissingDirectory)?;
    let configuration = prepare_offline_process_configuration(
        toolchain_root,
        registry_root,
        private_settings_directory,
    )?;
    let settings = OfflineProcessSettings {
        version: OFFLINE_PROCESS_SETTINGS_VERSION,
        toolchain_root: configuration.toolchain_root,
        registry_root: configuration.registry_root,
    };
    let contents = serde_json::to_vec(&settings).map_err(|_| Error::Encode)?;
    persist_private_file(path, &contents, "offline process settings").map_err(Error::Write)
}
