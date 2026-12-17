//! 同步操作：生成本地↔云端同步计划并执行。

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use glob::Pattern;
use serde::Serialize;

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::ops::changes::remove_path;
use crate::ops::scan::{remote_tree, scan_local, LocalEntry};
use crate::ops::transfer::{download_file, download_path, RemoteDirs};
use crate::ops::upload::UploadBatch;
use crate::paths::{normalize_remote_path, split_path};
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

/// 另一个客户端可能仍需这些恢复副本。本项目不创建或回收它们。
fn protected_copy(relative: &str) -> bool {
    relative
        .split('/')
        .any(|name| name.starts_with(".cloud139-backup-") || name.starts_with(".cloud139-upload-"))
}

fn different_kind(local: LocalEntry, remote: EntryKind) -> bool {
    !matches!(
        (local, remote),
        (LocalEntry::Directory, EntryKind::Folder) | (LocalEntry::File(_), EntryKind::File)
    )
}

pub struct SyncPlan {
    pub direction: SyncDirection,
    pub actions: Vec<SyncAction>,
}

struct Prepared {
    plan: SyncPlan,
    downloads: HashMap<String, (String, u64)>,
    deletes: HashMap<String, DeleteTarget>,
}

enum DeleteTarget {
    Local(u64),
    Cloud(String, u64),
}

impl DeleteTarget {
    async fn remove(&self, client: &DriveClient, path: &str) -> Result<()> {
        let changed =
            || ServiceError::new(ErrorKind::Conflict, format!("待清理条目已变化: {path}"));
        match self {
            Self::Cloud(id, size) => {
                let entry = client.resolve_path(path).await?.entry.ok_or_else(changed)?;
                if entry.kind != EntryKind::File || entry.file_id != *id || entry.size != *size {
                    return Err(changed());
                }
                client.trash(std::slice::from_ref(id)).await
            }
            Self::Local(size) => {
                let meta = tokio::fs::symlink_metadata(path)
                    .await
                    .map_err(|_| changed())?;
                if !meta.is_file() || meta.len() != *size {
                    return Err(changed());
                }
                remove_local(path).await
            }
        }
    }
}

async fn remove_local(path: &str) -> Result<()> {
    tokio::fs::remove_file(path)
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Io, format!("删除本地文件失败: {e}")))
}

pub async fn plan_sync(
    client: &DriveClient,
    source: &str,
    target: &str,
    recursive: bool,
    delete: bool,
    exclude: &[String],
) -> Result<SyncPlan> {
    Ok(prepare(client, source, target, recursive, delete, exclude)
        .await?
        .plan)
}

/// 两端按同一相对路径、递归深度及排除规则比较。先传输，最后才清理目标。
async fn prepare(
    client: &DriveClient,
    source: &str,
    target: &str,
    recursive: bool,
    delete: bool,
    exclude: &[String],
) -> Result<Prepared> {
    let (direction, local, remote) =
        match (source.strip_prefix("cloud:"), target.strip_prefix("cloud:")) {
            (Some(path), None) => (
                SyncDirection::Down,
                Path::new(target),
                normalize_remote_path(path)?,
            ),
            (None, Some(path)) => (
                SyncDirection::Up,
                Path::new(source),
                normalize_remote_path(path)?,
            ),
            (None, None) => {
                return Err(ServiceError::new(
                    ErrorKind::Validation,
                    "同步必须有一端使用 cloud: 前缀",
                ))
            }
            _ => {
                return Err(ServiceError::new(
                    ErrorKind::Validation,
                    "同步不支持云端到云端",
                ))
            }
        };
    let patterns = exclude
        .iter()
        .map(|p| {
            Pattern::new(p).map_err(|e| {
                ServiceError::new(ErrorKind::Validation, format!("排除规则无效 {p}: {e}"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let excluded = |path: &str| patterns.iter().any(|p| p.matches(path));
    let up = direction == SyncDirection::Up;
    let local_items = if up
        || (delete
            && tokio::fs::try_exists(local)
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("检查目录失败: {e}")))?)
    {
        scan_local(local, recursive, excluded).await?
    } else {
        BTreeMap::new()
    };
    let nodes = match client.resolve_path(&remote).await {
        Ok(root) => remote_tree(client, &remote, &root, recursive, excluded).await?,
        Err(e) if up && e.kind == ErrorKind::NotFound => vec![],
        Err(e) => return Err(e),
    };
    let base = remote.trim_end_matches('/');
    let remote_items: BTreeMap<_, _> = nodes
        .iter()
        .skip(1)
        .map(|node| (&node.path[base.len() + 1..], node))
        .collect();
    let mut actions = Vec::new();
    let mut downloads = HashMap::new();
    let mut deletes = HashMap::new();
    let local_path = |rel: &str| local.join(rel).to_string_lossy().into_owned();
    let conflict =
        |rel: &str| ServiceError::new(ErrorKind::Conflict, format!("同步两端条目类型不同: {rel}"));
    if up {
        for (rel, &local_entry) in &local_items {
            let entry = remote_items.get(rel.as_str());
            if entry.is_some_and(|e| different_kind(local_entry, e.kind)) {
                return Err(conflict(rel));
            }
            let LocalEntry::File(size) = local_entry else {
                continue;
            };
            if entry.map(|e| e.size) != Some(size) {
                actions.push(SyncAction {
                    kind: "upload",
                    source: local_path(rel),
                    target: format!("{base}/{rel}"),
                });
            }
        }
        if delete {
            for (rel, node) in remote_items {
                if node.kind == EntryKind::File
                    && !local_items.contains_key(rel)
                    && !protected_copy(rel)
                {
                    deletes.insert(
                        node.path.clone(),
                        DeleteTarget::Cloud(node.id.clone(), node.size),
                    );
                    actions.push(SyncAction {
                        kind: "delete",
                        source: node.path.clone(),
                        target: node.path.clone(),
                    });
                }
            }
        }
    } else {
        for (&rel, node) in &remote_items {
            let existing = if delete && local_items.contains_key(rel) {
                local_items.get(rel).copied()
            } else {
                match tokio::fs::symlink_metadata(local.join(rel)).await {
                    // 本地文件系统可能忽略大小写，禁止将同一个文件安排为下载和删除。
                    Ok(_) if delete => {
                        return Err(ServiceError::new(
                            ErrorKind::Conflict,
                            format!("本地路径存在别名: {rel}"),
                        ))
                    }
                    Ok(meta) => Some(LocalEntry::from(&meta)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        return Err(ServiceError::new(
                            ErrorKind::Io,
                            format!("检查目标失败: {e}"),
                        ))
                    }
                }
            };
            if existing.is_some_and(|item| different_kind(item, node.kind)) {
                return Err(conflict(rel));
            }
            if node.kind == EntryKind::File && existing != Some(LocalEntry::File(node.size)) {
                downloads.insert(node.path.clone(), (node.id.clone(), node.size));
                actions.push(SyncAction {
                    kind: "download",
                    source: node.path.clone(),
                    target: local_path(rel),
                });
            }
        }
        if delete {
            for (rel, item) in local_items {
                let LocalEntry::File(size) = item else {
                    continue;
                };
                if !remote_items.contains_key(rel.as_str()) && !protected_copy(&rel) {
                    let path = local_path(&rel);
                    deletes.insert(path.clone(), DeleteTarget::Local(size));
                    actions.push(SyncAction {
                        kind: "delete",
                        source: path.clone(),
                        target: path,
                    });
                }
            }
        }
    }
    Ok(Prepared {
        plan: SyncPlan { direction, actions },
        downloads,
        deletes,
    })
}

pub async fn execute_sync(client: &DriveClient, plan: SyncPlan) -> Result<SyncOutcome> {
    execute(
        client,
        Prepared {
            plan,
            downloads: HashMap::new(),
            deletes: HashMap::new(),
        },
    )
    .await
}

async fn execute(client: &DriveClient, prepared: Prepared) -> Result<SyncOutcome> {
    let SyncPlan { direction, actions } = prepared.plan;
    let mut directories = RemoteDirs::default();
    let mut uploads = UploadBatch::default();
    let mut outcome = SyncOutcome {
        direction,
        dry_run: false,
        actions,
        executed: 0,
        failed: vec![],
    };
    for action in &outcome.actions {
        if action.kind == "delete" && !outcome.failed.is_empty() {
            break;
        }
        let result = match action.kind {
            "upload" => {
                let (parent, name) = split_path(&action.target)?;
                let parent_id = directories.ensure(client, &parent).await?;
                uploads
                    .upload(client, Path::new(&action.source), &parent_id, &name, false)
                    .await
                    .map(|_| ())
            }
            "download" => match prepared.downloads.get(&action.source) {
                Some((id, size)) => {
                    download_file(client, id, Path::new(&action.target), *size).await
                }
                None => download_path(client, &action.source, &action.target, false)
                    .await
                    .map(|_| ()),
            },
            "delete" => match prepared.deletes.get(&action.target) {
                Some(expected) => expected.remove(client, &action.target).await,
                None if direction == SyncDirection::Up => {
                    remove_path(client, &action.target, false).await.map(|_| ())
                }
                None => remove_local(&action.target).await,
            },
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
    let prepared = prepare(client, source, target, recursive, delete, exclude).await?;
    if dry_run {
        let plan = prepared.plan;
        return Ok(SyncOutcome {
            direction: plan.direction,
            dry_run: true,
            actions: plan.actions,
            executed: 0,
            failed: vec![],
        });
    }
    execute(client, prepared).await
}
