//! 同目录临时文件，写入成功后再替换目标；失败或取消时由 TempPath 清理。

use std::path::{Path, PathBuf};

use tempfile::{NamedTempFile, TempPath};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

use crate::error::{ErrorKind, Result, ServiceError};

pub(crate) struct PendingFile {
    pub file: File,
    temp: TempPath,
    target: PathBuf,
}

fn io_error(e: std::io::Error) -> ServiceError {
    ServiceError::new(ErrorKind::Io, format!("写入文件失败: {e}"))
}

impl PendingFile {
    pub async fn new(target: &Path) -> Result<Self> {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_owned();
        tokio::fs::create_dir_all(&parent).await.map_err(io_error)?;
        let temp = tokio::task::spawn_blocking(move || NamedTempFile::new_in(parent))
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Internal, e.to_string()))?
            .map_err(io_error)?;
        let (file, temp) = temp.into_parts();
        Ok(Self {
            file: File::from_std(file),
            temp,
            target: target.to_owned(),
        })
    }

    pub async fn commit(mut self) -> Result<()> {
        self.file.flush().await.map_err(io_error)?;
        drop(self.file);
        tokio::task::spawn_blocking(move || self.temp.persist(self.target))
            .await
            .map_err(|e| ServiceError::new(ErrorKind::Internal, e.to_string()))?
            .map_err(|e| io_error(e.error))
    }
}
