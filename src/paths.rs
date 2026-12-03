//! 远程路径工具：规范化、校验、父子关系判断、cloud: URI 解析。

use crate::error::{ErrorKind, Result, ServiceError};

/// 规范化远程路径，解析 . 与 ..，始终以 / 开头。
pub fn normalize_remote_path(input: &str) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            name => {
                validate_segment(name)?;
                parts.push(name);
            }
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// 校验路径段。
pub fn validate_segment(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            format!("非法名称: {name}"),
        ));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            format!("名称不能以点或空格结尾: {name}"),
        ));
    }
    if name
        .chars()
        .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
    {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            format!("名称包含非法字符: {name}"),
        ));
    }
    let upper = name.to_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_digit() && c != '0'))
    {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            format!("名称是系统保留字: {name}"),
        ));
    }
    Ok(())
}

/// 校验名称（不含路径分隔符）。
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "名称不能为空且不能包含路径分隔符",
        ));
    }
    validate_segment(name)
}

/// 拒绝根目录操作。
pub fn require_non_root(path: &str) -> Result<String> {
    let normalized = normalize_remote_path(path)?;
    if normalized == "/" {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "不能对根目录执行此操作",
        ));
    }
    Ok(normalized)
}

/// 拆分路径为父目录与末段。
pub fn split_path(path: &str) -> Result<(String, String)> {
    let normalized = normalize_remote_path(path)?;
    if normalized == "/" {
        return Err(ServiceError::new(ErrorKind::Validation, "根目录没有父目录"));
    }
    let idx = normalized.rfind('/').unwrap();
    let parent = if idx == 0 {
        "/".into()
    } else {
        normalized[..idx].into()
    };
    Ok((parent, normalized[idx + 1..].into()))
}

/// 拼接路径。
pub fn join_remote_path(parent: &str, name: &str) -> Result<String> {
    let base = normalize_remote_path(parent)?;
    validate_segment(name)?;
    Ok(if base == "/" {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    })
}

/// 判断 path 是否位于 ancestor 之下。
pub fn is_descendant(path: &str, ancestor: &str) -> bool {
    let p = normalize_remote_path(path).unwrap_or_default();
    let a = normalize_remote_path(ancestor).unwrap_or_default();
    if a == "/" {
        return p != "/";
    }
    p.starts_with(&format!("{a}/"))
}

/// 解析 cloud: 前缀路径；非云端 URI 返回 None。
pub fn parse_cloud_uri(value: &str) -> Option<String> {
    if let Some(rest) = value.strip_prefix("cloud:") {
        normalize_remote_path(rest).ok()
    } else {
        None
    }
}
