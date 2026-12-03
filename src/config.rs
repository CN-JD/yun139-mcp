//! 配置文件读写：默认 ~/.yun139-mcp/config.json，可用环境变量或工具参数覆盖。

use std::path::{Path, PathBuf};

use crate::error::{ErrorKind, Result, ServiceError};
use crate::types::ServiceConfig;

/// 默认配置路径。
pub fn default_config_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    Path::new(&home).join(".yun139-mcp").join("config.json")
}

/// 解析配置路径：显式 > 环境变量 > 默认。
pub fn resolve_config_path(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("YUN139_MCP_CONFIG") {
        return PathBuf::from(p);
    }
    default_config_path()
}

/// 读取配置并校验必填字段。
pub async fn load_config(explicit: Option<&str>) -> Result<ServiceConfig> {
    let path = resolve_config_path(explicit);
    let text = tokio::fs::read_to_string(&path).await.map_err(|e| {
        ServiceError::new(
            ErrorKind::Config,
            format!("无法读取配置文件 {}: {e}", path.display()),
        )
    })?;
    let config: ServiceConfig = serde_json::from_str(&text)
        .map_err(|e| ServiceError::new(ErrorKind::Config, format!("配置文件不是合法 JSON: {e}")))?;
    validate_config(&config)?;
    Ok(config)
}

/// 校验配置必填字段。
pub fn validate_config(config: &ServiceConfig) -> Result<()> {
    if config.authorization.trim().is_empty() {
        return Err(ServiceError::new(
            ErrorKind::Config,
            "配置缺少 authorization",
        ));
    }
    if config.account.trim().is_empty() {
        return Err(ServiceError::new(ErrorKind::Config, "配置缺少 account"));
    }
    Ok(())
}

/// 原子写入配置：临时文件 + rename，权限 0600（Unix）。
pub async fn save_config(config: &ServiceConfig, explicit: Option<&str>) -> Result<PathBuf> {
    validate_config(config)?;
    let path = resolve_config_path(explicit);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("创建配置目录失败: {e}")))?;
    }
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(config)
        .map_err(|e| ServiceError::new(ErrorKind::Internal, format!("序列化配置失败: {e}")))?;
    tokio::fs::write(&tmp, text)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("写入配置失败: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).await;
    }
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("重命名配置文件失败: {e}")))?;
    Ok(path)
}
