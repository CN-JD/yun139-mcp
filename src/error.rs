//! 统一错误类型：把配置、认证、网络、API 与本地 IO 错误归一化为带分类的错误。

use thiserror::Error;

/// 错误分类，供 MCP 工具层输出稳定的 kind 字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Config,
    Auth,
    Network,
    Api,
    Validation,
    NotFound,
    Conflict,
    Io,
    Internal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Config => "config",
            ErrorKind::Auth => "auth",
            ErrorKind::Network => "network",
            ErrorKind::Api => "api",
            ErrorKind::Validation => "validation",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Io => "io",
            ErrorKind::Internal => "internal",
        }
    }
}

/// 服务错误，携带分类与可选业务错误码。
#[derive(Debug, Error)]
pub struct ServiceError {
    pub kind: ErrorKind,
    pub message: String,
    pub code: Option<String>,
}

impl ServiceError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            code: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// 序列化为稳定的 JSON 对象（用于工具错误输出）。
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "kind".into(),
            serde_json::Value::String(self.kind.as_str().into()),
        );
        map.insert(
            "message".into(),
            serde_json::Value::String(self.message.clone()),
        );
        if let Some(code) = &self.code {
            map.insert("code".into(), serde_json::Value::String(code.clone()));
        }
        serde_json::Value::Object(map)
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub type Result<T> = std::result::Result<T, ServiceError>;

/// 把任意错误转成 ServiceError。
pub fn into_service_error(err: &anyhow::Error, kind: ErrorKind) -> ServiceError {
    ServiceError::new(kind, format!("{err:#}"))
}

/// 把 reqwest 错误转成网络错误。
pub fn network_error(err: reqwest::Error, context: &str) -> ServiceError {
    ServiceError::new(
        ErrorKind::Network,
        format!("{context}: {}", err.without_url()),
    )
}
