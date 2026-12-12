use super::initialization::{InitializeRequest, Rejection};
use serde::Serialize;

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
    let Ok(request) = serde_json::from_slice::<InitializeRequest>(bytes) else {
        return Reply::error(None, ErrorCode::InvalidRequest);
    };
    let id = Some(request.request_id);
    if request.method != "initialize" {
        return Reply::error(id, ErrorCode::MethodNotSupported);
    }
    // Preserve the one-shot probe's version-first error order. Its fixed
    // wire allowlist stays empty even when in-process projections exist.
    const VERSION_FIRST: bool = true;
    let negotiated = match request.select::<VERSION_FIRST>(&[]) {
        Ok(negotiated) => negotiated,
        Err(Rejection::UnsupportedVersion) => {
            return Reply::error(id, ErrorCode::UnsupportedVersion);
        }
        Err(Rejection::UnsupportedRequiredCapability) => {
            return Reply::error(id, ErrorCode::UnsupportedRequiredCapability);
        }
    };
    Reply {
        request_id: id,
        body: ReplyBody::Ok {
            version: negotiated.version(),
            capabilities: [],
        },
    }
}
