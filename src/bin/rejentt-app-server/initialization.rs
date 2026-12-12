//! Strict initialization envelope and local, host-selected capability policy.

use rejentt::frontend::{FrontendInitError, FrontendProtocol, FRONTEND_PROTOCOL_VERSION};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InitializeRequest {
    pub(super) request_id: u32,
    pub(super) method: String,
    version: u16,
    #[serde(default)]
    required_capabilities: Vec<String>,
    #[serde(default)]
    optional_capabilities: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) enum Rejection {
    UnsupportedVersion,
    UnsupportedRequiredCapability,
}

impl InitializeRequest {
    /// The allowlist belongs to the host, never to the request, and is not
    /// evidence of task access. Unsupported required capabilities fail
    /// before selection; unsupported optional ones are ignored.
    pub(super) fn select<const VERSION_FIRST: bool>(
        &self,
        wire_allowlist: &[&str],
    ) -> Result<FrontendProtocol, Rejection> {
        if VERSION_FIRST && self.version != FRONTEND_PROTOCOL_VERSION {
            return Err(Rejection::UnsupportedVersion);
        }
        let required: Vec<_> = self
            .required_capabilities
            .iter()
            .map(String::as_str)
            .collect();
        if required.iter().any(|name| !wire_allowlist.contains(name)) {
            return Err(Rejection::UnsupportedRequiredCapability);
        }
        let optional: Vec<_> = self
            .optional_capabilities
            .iter()
            .map(String::as_str)
            .filter(|name| wire_allowlist.contains(name))
            .collect();
        FrontendProtocol::negotiate(self.version, &required, &optional).map_err(|error| match error
        {
            FrontendInitError::UnsupportedVersion => Rejection::UnsupportedVersion,
            _ => Rejection::UnsupportedRequiredCapability,
        })
    }
}
