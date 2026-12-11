use krypper::frontend::FrontendProtocol;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    request_id: u32,
    version: u16,
    method: String,
    #[serde(default)]
    required_capabilities: Vec<String>,
    #[serde(default)]
    optional_capabilities: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct Reply {
    request_id: Option<u32>,
    #[serde(flatten)]
    body: ReplyBody,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ReplyBody {
    Ok {
        version: u16,
        capabilities: [&'static str; 0],
    },
    Error {
        code: ErrorCode,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ErrorCode {
    FrameTooLarge,
    TruncatedFrame,
    InvalidRequest,
    MethodNotSupported,
    UnsupportedVersion,
    UnsupportedRequiredCapability,
}

impl Reply {
    pub(super) fn error(request_id: Option<u32>, code: ErrorCode) -> Self {
        Self {
            request_id,
            body: ReplyBody::Error { code },
        }
    }
}

pub(super) fn initialize(bytes: &[u8]) -> Reply {
    let Ok(request) = serde_json::from_slice::<Request>(bytes) else {
        return Reply::error(None, ErrorCode::InvalidRequest);
    };
    let id = Some(request.request_id);
    if request.method != "initialize" {
        return Reply::error(id, ErrorCode::MethodNotSupported);
    }
    let Ok(negotiated) = FrontendProtocol::negotiate(request.version, &[], &[]) else {
        return Reply::error(id, ErrorCode::UnsupportedVersion);
    };
    // In-process support is not a wire capability. This probe has no task-
    // access channel, so it cannot truthfully negotiate any of these names.
    if !request.required_capabilities.is_empty() {
        return Reply::error(id, ErrorCode::UnsupportedRequiredCapability);
    }
    let _ignored_optional_capabilities = request.optional_capabilities;
    Reply {
        request_id: id,
        body: ReplyBody::Ok {
            version: negotiated.version(),
            capabilities: [],
        },
    }
}
