//! Byte-offset tail of a client log (GOG's GalaxyClient.log, EA's EADesktopVerbose.log): each read returns the
//! complete lines appended since the last one and starts over when the file was rotated or truncated (size shrank).
//! The install probes anchor the tail at the file's end before the hand-off (`lookback_bytes: 0` + one read), so old
//! lines about the same product (an earlier uninstall, a previous install) never reach the new watch.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex;

#[async_trait]
pub trait LogTail: Send + Sync {
    /// New complete lines since the previous call (the first call starts `lookback_bytes` before the end).
    async fn read_new(&self) -> Vec<String>;
}

/// The options of [`create_log_tail`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateLogTailOptions {
    /// How far before the file's end the first read starts (default 64 KB).
    pub lookback_bytes: Option<u64>,
}

/// The default `lookback_bytes`.
const DEFAULT_LOOKBACK_BYTES: u64 = 64 * 1024;

struct TailState {
    /// Where the next read starts; `None` until the file was seen.
    offset: Option<u64>,
    /// The bytes after the last line break read so far (a line the client has not finished writing).
    ///
    /// PORT-NOTE: TS kept this as text, decoding every chunk on its own, so a multi-byte character cut by the end
    /// of a read became two replacement characters. The bytes are kept instead and a line is decoded once it is
    /// complete; the lines are otherwise the same.
    partial: Vec<u8>,
}

/// The [`LogTail`] of a file on disk.
pub struct FileLogTail {
    file: PathBuf,
    lookback: u64,
    state: Mutex<TailState>,
}

impl FileLogTail {
    pub fn new(file: impl AsRef<Path>, options: CreateLogTailOptions) -> Self {
        FileLogTail {
            file: file.as_ref().to_path_buf(),
            lookback: options.lookback_bytes.unwrap_or(DEFAULT_LOOKBACK_BYTES),
            state: Mutex::new(TailState {
                offset: None,
                partial: Vec::new(),
            }),
        }
    }
}

/// Read up to `length` bytes of `file` starting at `offset` (fewer when the file ends before).
async fn read_range(file: &Path, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
    let mut handle = tokio::fs::File::open(file).await?;
    handle.seek(SeekFrom::Start(offset)).await?;
    let mut buffer = Vec::new();
    handle.take(length).read_to_end(&mut buffer).await?;
    Ok(buffer)
}

/// `text.split(/\r?\n/)` over bytes: the complete lines, and what follows the last line break.
fn split_lines(bytes: &[u8]) -> (Vec<String>, Vec<u8>) {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let mut end = index;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(String::from_utf8_lossy(&bytes[start..end]).into_owned());
        start = index + 1;
    }
    (lines, bytes[start..].to_vec())
}

#[async_trait]
impl LogTail for FileLogTail {
    async fn read_new(&self) -> Vec<String> {
        let mut state = self.state.lock().await;
        let size = match tokio::fs::metadata(&self.file).await {
            Ok(stats) => stats.len(),
            Err(_) => {
                state.offset = None;
                state.partial.clear();
                return Vec::new();
            }
        };
        let mut offset = match state.offset {
            Some(offset) => offset,
            None => size.saturating_sub(self.lookback),
        };
        state.offset = Some(offset);
        if size < offset {
            // Rotated or truncated: the new file starts from scratch.
            offset = 0;
            state.offset = Some(0);
            state.partial.clear();
        }
        if size == offset {
            return Vec::new();
        }
        let Ok(buffer) = read_range(&self.file, offset, size - offset).await else {
            return Vec::new();
        };
        state.offset = Some(offset + buffer.len() as u64);
        let mut bytes = std::mem::take(&mut state.partial);
        bytes.extend_from_slice(&buffer);
        let (lines, partial) = split_lines(&bytes);
        state.partial = partial;
        lines.into_iter().filter(|line| !line.is_empty()).collect()
    }
}

pub fn create_log_tail(file: impl AsRef<Path>, options: CreateLogTailOptions) -> Arc<dyn LogTail> {
    Arc::new(FileLogTail::new(file, options))
}
