//! 变更操作：创建目录、删除、重命名、移动、复制。

use serde::Serialize;

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::ops::transfer::ensure_remote_dir;
use crate::paths::{
    is_descendant, normalize_remote_path, require_non_root, split_path, validate_name,
};
use crate::types::EntryKind;

#[derive(Debug, Serialize)]
pub struct MkdirOutcome {
    pub path: String,
    pub created: Vec<String>,
    pub existed: Vec<String>,
}

/// 递归创建目录。
pub async fn mkdir_all(client: &DriveClient, path: &str) -> Result<MkdirOutcome> {
    let normalized = require_non_root(path)?;
    let mut outcome = MkdirOutcome {
        path: normalized.clone(),
        created: vec![],
        existed: vec![],
    };
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let mut parent_id = "/".to_string();
    let mut current = String::new();
    for segment in segments {
        validate_name(segment)?;
        current.push_str(&format!("/{segment}"));
        if let Some(existing) = client.find_child(&parent_id, segment).await? {
            if existing.kind != EntryKind::Folder {
                return Err(ServiceError::new(
                    ErrorKind::Conflict,
                    format!("路径已存在同名文件: {current}"),
                ));
            }
            outcome.existed.push(current.clone());
            parent_id = existing.file_id;
        } else {
            let (id, name) = client.create_folder(&parent_id, segment).await?;
            outcome.created.push(current.clone());
            parent_id = client
                .find_child(&parent_id, &name)
                .await?
                .map(|entry| entry.file_id)
                .unwrap_or(id);
        }
    }
    Ok(outcome)
}

#[derive(Debug, Serialize)]
pub struct SimpleOutcome<T> {
    pub item: T,
}

#[derive(Debug, Serialize)]
pub struct RemoveOutcome {
    pub removed: Vec<String>,
}

/// 删除（移入回收站）。
pub async fn remove_path(
    client: &DriveClient,
    path: &str,
    recursive: bool,
) -> Result<RemoveOutcome> {
    let normalized = require_non_root(path)?;
    let resolved = client.resolve_path(&normalized).await?;
    let entry = resolved.entry.ok_or_else(|| {
        ServiceError::new(ErrorKind::NotFound, format!("路径不存在: {normalized}"))
    })?;
    if entry.kind == EntryKind::Folder && !recursive {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "删除目录需要 recursive=true",
        ));
    }
    client.trash(&[resolved.id]).await?;
    Ok(RemoveOutcome {
        removed: vec![normalized],
    })
}

#[derive(Debug, Serialize)]
pub struct RenameOutcome {
    pub from: String,
    pub to: String,
}

/// 重命名。
pub async fn rename_path(
    client: &DriveClient,
    path: &str,
    new_name: &str,
) -> Result<RenameOutcome> {
    validate_name(new_name)?;
    let normalized = require_non_root(path)?;
    let resolved = client.resolve_path(&normalized).await?;
    if resolved.entry.is_none() {
        return Err(ServiceError::new(
            ErrorKind::NotFound,
            format!("路径不存在: {normalized}"),
        ));
    }
    let (parent, _) = split_path(&normalized)?;
    if let Some(conflict) = client
        .find_child(&parent_id_for(client, &parent).await?, new_name)
        .await?
    {
        if conflict.file_id != resolved.id {
            return Err(ServiceError::new(
                ErrorKind::Conflict,
                format!("目标名称已存在: {new_name}"),
            ));
        }
    }
    client.rename(&resolved.id, new_name).await?;
    let to = if parent == "/" {
        format!("/{new_name}")
    } else {
        format!("{parent}/{new_name}")
    };
    Ok(RenameOutcome {
        from: normalized,
        to,
    })
}

/// 把父目录路径转成 ID（小工具函数）。
async fn parent_id_for(client: &DriveClient, parent: &str) -> Result<String> {
    if parent == "/" {
        return Ok("/".into());
    }
    Ok(client.resolve_path(parent).await?.id)
}

#[derive(Debug, Serialize)]
pub struct RelocateOutcome {
    pub sources: Vec<String>,
    pub destination: String,
}

/// 解析移动/复制参数。
async fn resolve_relocate(
    client: &DriveClient,
    sources: &[String],
    destination: &str,
) -> Result<(Vec<String>, String, Vec<String>)> {
    if sources.is_empty() {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "至少需要指定一个源路径",
        ));
    }
    let dest_path = normalize_remote_path(destination)?;
    let dest = client.resolve_path(&dest_path).await?;
    if let Some(entry) = &dest.entry {
        if entry.kind != EntryKind::Folder {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "目标必须是已存在的目录",
            ));
        }
    }
    let mut ids = Vec::new();
    let mut normalized_sources = Vec::new();
    for source in sources {
        let normalized = require_non_root(source)?;
        let resolved = client.resolve_path(&normalized).await?;
        if resolved.entry.is_none() {
            return Err(ServiceError::new(
                ErrorKind::NotFound,
                format!("路径不存在: {normalized}"),
            ));
        }
        if normalized == dest_path || is_descendant(&dest_path, &normalized) {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "不能把目录移动到自身或其子目录",
            ));
        }
        ids.push(resolved.id);
        normalized_sources.push(normalized);
    }
    Ok((ids, dest.id, normalized_sources))
}

/// 移动。
pub async fn move_paths(
    client: &DriveClient,
    sources: &[String],
    destination: &str,
    force: bool,
) -> Result<RelocateOutcome> {
    let (ids, dest_id, normalized) = resolve_relocate(client, sources, destination).await?;
    if !force {
        check_conflicts(client, &normalized, &dest_id).await?;
    }
    client.move_entries(&ids, &dest_id).await?;
    Ok(RelocateOutcome {
        sources: normalized,
        destination: normalize_remote_path(destination)?,
    })
}

/// 复制。
pub async fn copy_paths(
    client: &DriveClient,
    sources: &[String],
    destination: &str,
    force: bool,
) -> Result<RelocateOutcome> {
    let (ids, dest_id, normalized) = resolve_relocate(client, sources, destination).await?;
    if !force {
        check_conflicts(client, &normalized, &dest_id).await?;
    }
    client.copy_entries(&ids, &dest_id).await?;
    Ok(RelocateOutcome {
        sources: normalized,
        destination: normalize_remote_path(destination)?,
    })
}

/// 同名冲突检查。
async fn check_conflicts(client: &DriveClient, sources: &[String], dest_id: &str) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    for source in sources {
        let name = source.rsplit('/').next().unwrap_or(source);
        if !names.insert(name) {
            return Err(ServiceError::new(
                ErrorKind::Conflict,
                format!("源路径包含同名条目: {name}"),
            ));
        }
    }
    if let Some(conflict) = client
        .list_all(dest_id, 100)
        .await?
        .into_iter()
        .find(|item| names.contains(item.name.as_str()))
    {
        return Err(ServiceError::new(
            ErrorKind::Conflict,
            format!("目标目录已存在同名条目: {}", conflict.name),
        ));
    }
    Ok(())
}

/// 准备同步目标目录。
pub async fn prepare_destination(client: &DriveClient, path: &str) -> Result<String> {
    ensure_remote_dir(client, path).await
}
