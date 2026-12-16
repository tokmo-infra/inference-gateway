use serde_json::{Value, json};

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub param: Option<String>,
}

impl ApiError {
    pub fn invalid(param: impl Into<String>, message: impl Into<String>) -> Self {
        let param = param.into();
        Self::bad_request("invalid_value", (!param.is_empty()).then_some(param), message)
    }

    pub fn bad_request(code: &str, param: Option<String>, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: code.into(),
            message: message.into(),
            param,
        }
    }

    pub fn size_limit(param: &str, code: &str, message: &str) -> Self {
        Self { status: 413, code: code.into(), message: message.into(), param: Some(param.into()) }
    }

    pub fn backend() -> Self {
        Self {
            status: 502,
            code: "upstream_error".into(),
            message: "The upstream service could not complete this request.".into(),
            param: None,
        }
    }

    // Use the public status after classification: an upstream auth failure is
    // a gateway failure, not an authentication error for the caller.
    pub fn messages_type(&self) -> &'static str {
        match self.status {
            401 => "authentication_error",
            402 => "billing_error",
            403 => "permission_error",
            404 => "not_found_error",
            409 => "conflict_error",
            413 => "request_too_large",
            429 => "rate_limit_error",
            504 => "timeout_error",
            529 => "overloaded_error",
            400..=499 => "invalid_request_error",
            _ => "api_error",
        }
    }

    pub fn envelope(&self, messages: bool) -> Value {
        if messages {
            return json!({"type":"error", "error":{"type":self.messages_type(),"message":self.message}});
        }
        let kind = if self.status == 429 {
            "rate_limit_error"
        } else if self.status >= 500 {
            "server_error"
        } else {
            "invalid_request_error"
        };
        let error =
            json!({"type": kind, "code": self.code, "message": self.message, "param": self.param});
        json!({"error":error})
    }
}
