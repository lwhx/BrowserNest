//! 核心统一错误定义与协议载荷转换。

use browsernest_protocol::{ErrorCode, ErrorPayload};
use serde_json::Value;
use thiserror::Error;

/// 核心模块统一结果类型
pub type CoreResult<T> = Result<T, CoreError>;

/// 核心业务与系统错误
#[derive(Debug, Error)]
#[error("{message}")]
pub struct CoreError {
    pub code: ErrorCode,
    pub message: String,
    pub id: Option<String>,
    pub details: Option<Value>,
}

impl CoreError {
    /// 创建标准核心错误
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            id: None,
            details: None,
        }
    }

    /// 绑定关联的环境 UUID
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 绑定结构化诊断详情
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// 转换为协议层可序列化的错误载荷
    pub fn to_payload(&self) -> ErrorPayload {
        let mut payload = ErrorPayload::new(self.code, self.message.clone());
        if let Some(ref id) = self.id {
            payload = payload.with_id(id.clone());
        }
        if let Some(ref details) = self.details {
            payload = payload.with_details(details.clone());
        }
        payload
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::new(ErrorCode::StorageError, format!("数据库操作失败：{err}"))
    }
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        Self::new(ErrorCode::StorageError, format!("文件系统操作失败：{err}"))
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(ErrorCode::InternalError, format!("JSON 解析或序列化失败：{err}"))
    }
}
