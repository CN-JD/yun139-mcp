//! 本地与远端目录扫描。上传、下载、同步和递归列目录共用遍历边界。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use crate::client::DriveClient;
use crate::error::{ErrorKind, Result, ServiceError};
use crate::paths::{join_remote_path, normalize_remote_path, validate_name};
use crate::types::{EntryKind, RemoteNode, ResolvedEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalEntry {
    File(u64),
    Directory,
    Other,
}

impl From<&std::fs::Metadata> for LocalEntry {
    fn from(meta: &std::fs::Metadata) -> Self {
        if meta.is_file() {
            Self::File(meta.len())
        } else if meta.is_dir() {
            Self::Directory
        } else {
            Self::Other
        }
    }
}

/// 记录目录本身，避免把与源目录同名的目标文件当成多余文件。
pub(super) async fn scan_local(
    root: &Path,
    recursive: bool,
    excluded: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, LocalEntry>> {
    let mut items = BTreeMap::new();
    let mut pending = vec![String::new()];
    while let Some(rel) = pending.pop() {
        let mut entries = tokio::fs::read_dir(root.join(&rel))
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取目录失败: {e}")))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取目录项失败: {e}")))?
        {
            let name = entry.file_name().into_string().map_err(|_| {
                ServiceError::new(ErrorKind::Validation, "本地文件名不是有效 UTF-8")
            })?;
            let relative = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if excluded(&relative) {
                continue;
            }
            validate_name(&name)?;
            let meta = entry
                .metadata()
                .await
                .map_err(|e| ServiceError::new(ErrorKind::Io, format!("读取文件属性失败: {e}")))?;
            if meta.is_dir() && recursive {
                pending.push(relative.clone());
            }
            items.insert(relative, LocalEntry::from(&meta));
        }
    }
    Ok(items)
}

/// 递归收集云端目录树。
pub async fn collect_remote_tree(client: &DriveClient, path: &str) -> Result<Vec<RemoteNode>> {
    let normalized = normalize_remote_path(path)?;
    let root = client.resolve_path(&normalized).await?;
    remote_tree(client, &normalized, &root, true, |_| false).await
}

/// 递归与非递归共用遍历边界。排除规则基于相对路径，排除目录后不再进入。
pub(super) async fn remote_tree(
    client: &DriveClient,
    path: &str,
    root: &ResolvedEntry,
    recursive: bool,
    excluded: impl Fn(&str) -> bool,
) -> Result<Vec<RemoteNode>> {
    if root
        .entry
        .as_ref()
        .is_some_and(|e| e.kind != EntryKind::Folder)
    {
        return Err(ServiceError::new(ErrorKind::Validation, "远端路径不是目录"));
    }
    let mut nodes = vec![RemoteNode {
        id: root.id.clone(),
        name: root
            .entry
            .as_ref()
            .map(|e| e.name.clone())
            .unwrap_or_default(),
        path: path.to_owned(),
        kind: EntryKind::Folder,
        size: 0,
    }];
    let mut seen = HashSet::from([root.id.clone(), "/".to_owned()]);
    let mut pending = vec![(0usize, 1)];
    let prefix_len = path.trim_end_matches('/').len() + 1;
    while let Some((index, depth)) = pending.pop() {
        if depth > 256 {
            return Err(ServiceError::new(ErrorKind::Validation, "目录层级超过上限"));
        }
        let items = client.list_all(&nodes[index].id, 100).await?;
        let mut names = HashSet::new();
        for item in items {
            let node_path = join_remote_path(&nodes[index].path, &item.name)?;
            if excluded(&node_path[prefix_len..]) {
                continue;
            }
            if item.file_id.is_empty()
                || !names.insert(item.name.clone())
                || !seen.insert(item.file_id.clone())
            {
                return Err(ServiceError::new(
                    ErrorKind::Api,
                    format!("条目 ID 无效、目录循环或名称重复: {node_path}"),
                ));
            }
            if recursive && item.kind == EntryKind::Folder {
                pending.push((nodes.len(), depth + 1));
            }
            nodes.push(RemoteNode {
                id: item.file_id,
                name: item.name,
                path: node_path,
                kind: item.kind,
                size: item.size,
            });
        }
    }
    Ok(nodes)
}
