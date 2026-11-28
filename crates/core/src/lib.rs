//! BrowserNest 核心引擎 crate：GUI 与 CLI 共用唯一管理权威。

pub mod brave;
pub mod cdp;
pub mod db;
pub mod error;
pub mod ipc;
pub mod ipc_registry;
pub mod lease;
pub mod logging;
pub mod manager;
pub mod process;
pub mod storage;
pub mod system;
pub mod validation;

pub use error::{CoreError, CoreResult};
pub use manager::CoreManager;
