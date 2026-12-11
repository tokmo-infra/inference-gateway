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

    pub fn backend() -> Self {
        Self {
            status: 502,
            code: "upstream_error".into(),
            message: "The upstream service could not complete this request.".into(),
            param: None,
        }
    }

    pub fn envelope(&self, messages: bool) -> Value {
        let kind = if self.status == 429 {
            "rate_limit_error"
        } else if self.status >= 500 {
            "server_error"
        } else {
            "invalid_request_error"
        };
        let error =
            json!({"type": kind, "code": self.code, "message": self.message, "param": self.param});
        if messages {
            let typ = if self.code == "not_found" {
                "not_found_error"
            } else if kind == "server_error" {
                "api_error"
            } else {
                kind
            };
            json!({"type":"error", "error":{"type":typ,"message":self.message}})
        } else {
            json!({"error":error})
        }
    }
}
