//! 同步操作：生成本地↔云端同步计划并执行。

use std::path::{Path, PathBuf};

use glob::Pattern;
use serde::Serialize;

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::ops::changes::remove_path;
use crate::ops::transfer::{collect_remote_tree, download_path, ensure_remote_dir, upload_single};
use crate::paths::parse_cloud_uri;
use crate::types::EntryKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncAction {
    pub kind: &'static str,
    pub source: String,
    pub target: String,
}

#[derive(Debug, Serialize)]
pub struct SyncOutcome {
    pub direction: SyncDirection,
    pub dry_run: bool,
    pub actions: Vec<SyncAction>,
    pub executed: usize,
    pub failed: Vec<SyncFailure>,
}

#[derive(Debug, Serialize)]
pub struct SyncFailure {
    pub target: String,
    pub message: String,
}

/// 判断相对路径是否被排除模式命中。
pub fn is_excluded(relative: &str, patterns: &[String]) -> bool {
    let normalized = relative.replace('\\', "/");
    patterns.iter().any(|pattern| {
        Pattern::new(pattern)
            .map(|p| p.matches(&normalized))
            .unwrap_or(false)
    })
}

/// 递归扫描本地文件，返回相对路径→大小。
async fn scan_local(root: &Path) -> Result<Vec<(String, u64)>> {
    let mut result = Vec::new();
    async fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, u64)>) -> Result<()> {
        let mut entries = tokio::fs::read_dir(dir)
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取目录失败: {e}")))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取目录项失败: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let relative = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let ty = entry
                .file_type()
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取文件类型失败: {e}")))?;
            if ty.is_dir() {
                Box::pin(walk(&entry.path(), &relative, out)).await?;
            } else if ty.is_file() {
                let meta = entry.metadata().await.map_err(|e| {
                    ServiceError::new(ErrorKind::Io, format!("读取文件大小失败: {e}"))
                })?;
                out.push((relative, meta.len()));
            }
        }
        Ok(())
    }
    walk(root, "", &mut result).await?;
    Ok(result)
}

/// 同步计划。
pub struct SyncPlan {
    pub direction: SyncDirection,
    pub actions: Vec<SyncAction>,
}

/// 生成同步计划。
pub async fn plan_sync(
    client: &DriveClient,
    source: &str,
    target: &str,
    recursive: bool,
    delete: bool,
    exclude: &[String],
) -> Result<SyncPlan> {
    let source_cloud = parse_cloud_uri(source);
    let target_cloud = parse_cloud_uri(target);
    if source_cloud.is_none() && target_cloud.is_none() {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "同步必须有一端使用 cloud: 前缀",
        ));
    }
    if source_cloud.is_some() && target_cloud.is_some() {
        return Err(ServiceError::new(
            ErrorKind::Validation,
            "同步不支持云端到云端",
        ));
    }
    let mut actions = Vec::new();
    if let Some(remote_root) = target_cloud {
        // 本地 → 云端
        let direction = SyncDirection::Up;
        let local_root = PathBuf::from(source);
        let local_files = scan_local(&local_root).await?;
        let remote_nodes = if recursive {
            collect_remote_tree(client, &remote_root).await?
        } else {
            vec![]
        };
        let mut remote_map = std::collections::HashMap::new();
        for node in &remote_nodes {
            if node.kind == EntryKind::File {
                remote_map.insert(node.path.clone(), node.size);
            }
        }
        for (rel, size) in &local_files {
            if is_excluded(rel, exclude) {
                continue;
            }
            let remote_path = format!("{}/{}", remote_root.trim_end_matches('/'), rel);
            let remote_path = if remote_root == "/" {
                format!("/{rel}")
            } else {
                remote_path
            };
            if remote_map.get(&remote_path) != Some(size) {
                actions.push(SyncAction {
                    kind: "upload",
                    source: local_root.join(rel).to_string_lossy().to_string(),
                    target: remote_path,
                });
            }
        }
        if delete {
            let local_set: std::collections::HashSet<String> = local_files
                .iter()
                .map(|(rel, _)| {
                    if remote_root == "/" {
                        format!("/{rel}")
                    } else {
                        format!("{}/{rel}", remote_root.trim_end_matches('/'))
                    }
                })
                .collect();
            for node in &remote_nodes {
                if node.kind == EntryKind::File
                    && !local_set.contains(&node.path)
                    && !is_excluded(&node.path, exclude)
                {
                    actions.push(SyncAction {
                        kind: "delete",
                        source: node.path.clone(),
                        target: node.path.clone(),
                    });
                }
            }
        }
        Ok(SyncPlan { direction, actions })
    } else {
        // 云端 → 本地（上方校验已保证 source_cloud 存在）
        let Some(remote_root) = source_cloud else {
            return Err(ServiceError::new(
                ErrorKind::Validation,
                "同步必须有一端使用 cloud: 前缀",
            ));
        };
        let direction = SyncDirection::Down;
        let local_root = PathBuf::from(target);
        let nodes = if recursive {
            collect_remote_tree(client, &remote_root).await?
        } else {
            let resolved = client.resolve_path(&remote_root).await?;
            let items = client.list_all(&resolved.id, 100).await?;
            items
                .into_iter()
                .map(|item| {
                    let name = item.name.clone();
                    let path = if remote_root == "/" {
                        format!("/{name}")
                    } else {
                        format!("{remote_root}/{name}")
                    };
                    crate::types::RemoteNode {
                        id: item.file_id,
                        name,
                        path,
                        kind: item.kind,
                        size: item.size,
                    }
                })
                .collect()
        };
        for node in &nodes {
            if node.kind != EntryKind::File || is_excluded(&node.path, exclude) {
                continue;
            }
            let rel = node
                .path
                .strip_prefix(&format!("{}/", remote_root.trim_end_matches('/')))
                .unwrap_or(&node.name);
            let local_path = local_root.join(rel);
            let need = match tokio::fs::metadata(&local_path).await {
                Ok(meta) => meta.len() != node.size,
                Err(_) => true,
            };
            if need {
                actions.push(SyncAction {
                    kind: "download",
                    source: node.path.clone(),
                    target: local_path.to_string_lossy().to_string(),
                });
            }
        }
        if delete {
            let cloud_set: std::collections::HashSet<String> = nodes
                .iter()
                .filter(|n| n.kind == EntryKind::File)
                .map(|n| n.path.clone())
                .collect();
            for (rel, _) in scan_local(&local_root).await? {
                let remote_path = if remote_root == "/" {
                    format!("/{rel}")
                } else {
                    format!("{}/{rel}", remote_root.trim_end_matches('/'))
                };
                if !cloud_set.contains(&remote_path) && !is_excluded(&rel, exclude) {
                    let local_path = local_root.join(rel).to_string_lossy().to_string();
                    actions.push(SyncAction {
                        kind: "delete",
                        source: local_path.clone(),
                        target: local_path,
                    });
                }
            }
        }
        Ok(SyncPlan { direction, actions })
    }
}

/// 执行同步计划。
pub async fn execute_sync(client: &DriveClient, plan: SyncPlan) -> Result<SyncOutcome> {
    let direction = plan.direction;
    let mut outcome = SyncOutcome {
        direction,
        dry_run: false,
        actions: plan.actions.clone(),
        executed: 0,
        failed: vec![],
    };
    for action in &plan.actions {
        let result: Result<()> = match action.kind {
            "upload" => {
                let parent = Path::new(&action.target)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/".into());
                let parent_id = ensure_remote_dir(client, &parent).await?;
                let name = Path::new(&action.target)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                upload_single(client, Path::new(&action.source), &parent_id, &name, false)
                    .await
                    .map(|_| ())
            }
            "download" => download_path(client, &action.source, &action.target, false)
                .await
                .map(|_| ()),
            "delete" if direction == SyncDirection::Up => {
                remove_path(client, &action.target, false).await.map(|_| ())
            }
            "delete" => tokio::fs::remove_file(&action.target)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("删除本地文件失败: {e}"))),
            _ => Err(ServiceError::new(ErrorKind::Internal, "未知的同步动作")),
        };
        match result {
            Ok(()) => outcome.executed += 1,
            Err(e) => outcome.failed.push(SyncFailure {
                target: action.target.clone(),
                message: e.message,
            }),
        }
    }
    Ok(outcome)
}

/// 规划并执行同步。
pub async fn sync_paths(
    client: &DriveClient,
    source: &str,
    target: &str,
    recursive: bool,
    dry_run: bool,
    delete: bool,
    exclude: &[String],
) -> Result<SyncOutcome> {
    let plan = plan_sync(client, source, target, recursive, delete, exclude).await?;
    if dry_run {
        return Ok(SyncOutcome {
            direction: plan.direction,
            dry_run: true,
            actions: plan.actions,
            executed: 0,
            failed: vec![],
        });
    }
    execute_sync(client, plan).await
}
