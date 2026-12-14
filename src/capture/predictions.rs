use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time;

#[derive(Debug, Error)]
pub enum PredictionLogError {
    #[error("failed to serialize prediction record: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("prediction log channel is full")]
    ChannelFull,
    #[error("prediction log worker has stopped")]
    WorkerClosed,
}

#[derive(Debug, Clone, Serialize)]
pub struct PredictionRecord<I, O, M = serde_json::Value> {
    pub timestamp_ms: u128,
    pub model_name: String,
    pub model_version: String,
    pub input: I,
    pub output: O,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<M>,
}

impl<I, O> PredictionRecord<I, O, serde_json::Value> {
    pub fn now(
        model_name: impl Into<String>,
        model_version: impl Into<String>,
        input: I,
        output: O,
    ) -> Self {
        Self {
            timestamp_ms: now_millis(),
            model_name: model_name.into(),
            model_version: model_version.into(),
            input,
            output,
            metadata: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum StorageMode {
    /// Buffer records in RAM until `max_records` or `flush_interval`, then upload to S3.
    Memory { max_records: usize },
    /// Append JSONL records to local files in `spool_dir`, rotate at `max_bytes` or `flush_interval`,
    /// upload to S3, and retain failed uploads for retry.
    LocalFile {
        spool_dir: PathBuf,
        max_bytes: usize,
    },
}

#[derive(Debug, Clone)]
pub struct PredictionLogConfig {
    pub bucket: String,
    pub prefix: String,
    pub flush_interval: Duration,
    pub channel_capacity: usize,
    pub mode: StorageMode,
    /// When `Memory` mode fails to upload to S3, optionally spill batch to this directory.
    pub fallback_spool_dir: Option<PathBuf>,
}

impl Default for PredictionLogConfig {
    fn default() -> Self {
        Self {
            bucket: String::new(),
            prefix: "predictions".to_string(),
            flush_interval: Duration::from_secs(10),
            channel_capacity: 4096,
            mode: StorageMode::Memory { max_records: 500 },
            fallback_spool_dir: None,
        }
    }
}

impl PredictionLogConfig {
    pub fn with_bucket(self, bucket: impl Into<String>) -> Self {
        let mut config = self;
        config.bucket = bucket.into();
        config
    }
    pub fn with_prefix(self, prefix: impl Into<String>) -> Self {
        let mut config = self;
        config.prefix = prefix.into();
        config
    }
    pub fn with_flush_interval(self, flush_interval: Duration) -> Self {
        let mut config = self;
        config.flush_interval = flush_interval;
        config
    }
    pub fn with_channel_capacity(self, channel_capacity: usize) -> Self {
        let mut config = self;
        config.channel_capacity = channel_capacity;
        config
    }
    pub fn with_mode(self, mode: StorageMode) -> Self {
        let mut config = self;
        config.mode = mode;
        config
    }
    pub fn with_fallback_spool_dir(self, fallback_spool_dir: PathBuf) -> Self {
        let mut config = self;
        config.fallback_spool_dir = Some(fallback_spool_dir);
        config
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PredictionLogStats {
    pub queued: u64,
    pub dropped: u64,
    pub uploaded_batches: u64,
    pub failed_uploads: u64,
}

#[derive(Clone)]
pub struct PredictionLogger {
    tx: mpsc::Sender<Command>,
    stats: Arc<StatsCounters>,
}

struct StatsCounters {
    queued: AtomicU64,
    dropped: AtomicU64,
    uploaded_batches: AtomicU64,
    failed_uploads: AtomicU64,
}

enum Command {
    Record(String),
    Flush(oneshot::Sender<()>),
}

impl PredictionLogger {
    /// Starts the background flusher task and returns a cloneable logger handle.
    pub fn start(s3: S3Client, config: PredictionLogConfig) -> Self {
        let (tx, rx) = mpsc::channel(config.channel_capacity);
        let stats = Arc::new(StatsCounters {
            queued: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            uploaded_batches: AtomicU64::new(0),
            failed_uploads: AtomicU64::new(0),
        });

        tokio::spawn(flusher_loop(s3, config, rx, Arc::clone(&stats)));
        Self { tx, stats }
    }

    /// Non-blocking enqueue; returns `Err(PredictionLogError::ChannelFull)` if backpressure hits.
    pub fn try_log<I: Serialize, O: Serialize, M: Serialize>(
        &self,
        record: &PredictionRecord<I, O, M>,
    ) -> Result<(), PredictionLogError> {
        let line = serde_json::to_string(record)?;
        match self.tx.try_send(Command::Record(line)) {
            Ok(()) => {
                self.stats.queued.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.stats.dropped.fetch_add(1, Ordering::Relaxed);
                Err(PredictionLogError::ChannelFull)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(PredictionLogError::WorkerClosed),
        }
    }

    /// Forces an immediate flush and upload of buffered/spooled predictions.
    pub async fn flush(&self) -> Result<(), PredictionLogError> {
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(Command::Flush(done_tx))
            .await
            .map_err(|_| PredictionLogError::WorkerClosed)?;
        done_rx.await.map_err(|_| PredictionLogError::WorkerClosed)
    }

    pub fn stats(&self) -> PredictionLogStats {
        PredictionLogStats {
            queued: self.stats.queued.load(Ordering::Relaxed),
            dropped: self.stats.dropped.load(Ordering::Relaxed),
            uploaded_batches: self.stats.uploaded_batches.load(Ordering::Relaxed),
            failed_uploads: self.stats.failed_uploads.load(Ordering::Relaxed),
        }
    }
}

async fn flusher_loop(
    s3: S3Client,
    config: PredictionLogConfig,
    mut rx: mpsc::Receiver<Command>,
    stats: Arc<StatsCounters>,
) {
    let mut ticker = time::interval(config.flush_interval);
    let mut mem_lines: Vec<String> = Vec::new();
    let mut active_spool: Option<(PathBuf, usize)> = None;

    if let StorageMode::LocalFile { ref spool_dir, .. } = config.mode {
        let _ = fs::create_dir_all(spool_dir).await;
    }
    if let Some(ref fb_dir) = config.fallback_spool_dir {
        let _ = fs::create_dir_all(fb_dir).await;
    }

    ticker.tick().await;
    retry_directories(&s3, &config, &stats).await;

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    Some(Command::Record(line)) => {
                        match &config.mode {
                            StorageMode::Memory { max_records } => {
                                mem_lines.push(line);
                                if mem_lines.len() >= *max_records {
                                    flush_mem(&s3, &config, &mut mem_lines, &stats).await;
                                }
                            }
                            StorageMode::LocalFile { spool_dir, max_bytes } => {
                                append_spool(&s3, &config, spool_dir, *max_bytes, &mut active_spool, line, &stats).await;
                            }
                        }
                    }
                    Some(Command::Flush(ack)) => {
                        flush_all(&s3, &config, &mut mem_lines, &mut active_spool, &stats).await;
                        let _ = ack.send(());
                    }
                    None => {
                        flush_all(&s3, &config, &mut mem_lines, &mut active_spool, &stats).await;
                        break;
                    }
                }
            }
            _ = ticker.tick() => {
                flush_all(&s3, &config, &mut mem_lines, &mut active_spool, &stats).await;
                retry_directories(&s3, &config, &stats).await;
            }
        }
    }
}

async fn append_spool(
    s3: &S3Client,
    config: &PredictionLogConfig,
    spool_dir: &Path,
    max_bytes: usize,
    active_spool: &mut Option<(PathBuf, usize)>,
    mut line: String,
    stats: &Arc<StatsCounters>,
) {
    line.push('\n');
    let bytes = line.as_bytes();

    let (path, current_size) = match active_spool.take() {
        Some(existing) => existing,
        None => (new_spool_file(spool_dir), 0),
    };

    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        && file.write_all(bytes).await.is_ok()
    {
        let next_size = current_size + bytes.len();
        if next_size >= max_bytes {
            let _ = file.flush().await;
            drop(file);
            upload_file(s3, config, &path, stats).await;
        } else {
            *active_spool = Some((path, next_size));
        }
        return;
    }

    *active_spool = Some((path, current_size));
}

async fn flush_all(
    s3: &S3Client,
    config: &PredictionLogConfig,
    mem_lines: &mut Vec<String>,
    active_spool: &mut Option<(PathBuf, usize)>,
    stats: &Arc<StatsCounters>,
) {
    if !mem_lines.is_empty() {
        flush_mem(s3, config, mem_lines, stats).await;
    }
    if let Some((path, _)) = active_spool.take() {
        upload_file(s3, config, &path, stats).await;
    }
}

async fn flush_mem(
    s3: &S3Client,
    config: &PredictionLogConfig,
    mem_lines: &mut Vec<String>,
    stats: &Arc<StatsCounters>,
) {
    if mem_lines.is_empty() {
        return;
    }
    let mut body = mem_lines.join("\n");
    body.push('\n');
    let bytes = body.into_bytes();
    let key = object_key(
        &config.prefix,
        &format!("mem-{}-{}.jsonl", now_millis(), std::process::id()),
    );

    if put_bytes(s3, &config.bucket, &key, bytes.clone()).await {
        stats.uploaded_batches.fetch_add(1, Ordering::Relaxed);
        mem_lines.clear();
    } else {
        stats.failed_uploads.fetch_add(1, Ordering::Relaxed);
        if let Some(ref fb_dir) = config.fallback_spool_dir {
            let fb_path = new_spool_file(fb_dir);
            if fs::write(&fb_path, bytes).await.is_ok() {
                mem_lines.clear();
            }
        }
    }
}

async fn upload_file(
    s3: &S3Client,
    config: &PredictionLogConfig,
    path: &Path,
    stats: &Arc<StatsCounters>,
) {
    if !fs::try_exists(path).await.unwrap_or(false) {
        return;
    }
    let Ok(bytes) = fs::read(path).await else {
        return;
    };
    if bytes.is_empty() {
        let _ = fs::remove_file(path).await;
        return;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("predictions.jsonl");
    let key = object_key(&config.prefix, file_name);

    if put_bytes(s3, &config.bucket, &key, bytes).await {
        stats.uploaded_batches.fetch_add(1, Ordering::Relaxed);
        let _ = fs::remove_file(path).await;
    } else {
        stats.failed_uploads.fetch_add(1, Ordering::Relaxed);
    }
}

async fn retry_directories(
    s3: &S3Client,
    config: &PredictionLogConfig,
    stats: &Arc<StatsCounters>,
) {
    if let StorageMode::LocalFile { ref spool_dir, .. } = config.mode {
        retry_dir_files(s3, config, spool_dir, stats).await;
    }
    if let Some(ref fb_dir) = config.fallback_spool_dir {
        retry_dir_files(s3, config, fb_dir, stats).await;
    }
}

async fn retry_dir_files(
    s3: &S3Client,
    config: &PredictionLogConfig,
    dir: &Path,
    stats: &Arc<StatsCounters>,
) {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            upload_file(s3, config, &path, stats).await;
        }
    }
}

async fn put_bytes(s3: &S3Client, bucket: &str, key: &str, bytes: Vec<u8>) -> bool {
    match s3
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(bytes))
        .send()
        .await
    {
        Ok(_) => true,
        Err(error) => {
            log::error!(
                "Failed to upload predictions to s3://{bucket}/{key}: {}",
                DisplayErrorContext(error)
            );
            false
        }
    }
}

fn object_key(prefix: &str, filename: &str) -> String {
    let clean_prefix = prefix.trim_matches('/');
    if clean_prefix.is_empty() {
        filename.to_string()
    } else {
        format!("{clean_prefix}/{filename}")
    }
}

fn new_spool_file(dir: &Path) -> PathBuf {
    dir.join(format!(
        "pred-{}-{}.jsonl",
        now_millis(),
        std::process::id()
    ))
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn flush_reports_a_dropped_acknowledgement() {
        let (tx, mut rx) = mpsc::channel(1);
        let logger = PredictionLogger {
            tx,
            stats: Arc::new(StatsCounters {
                queued: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                uploaded_batches: AtomicU64::new(0),
                failed_uploads: AtomicU64::new(0),
            }),
        };
        let worker = tokio::spawn(async move {
            assert!(matches!(rx.recv().await, Some(Command::Flush(_))));
        });
        assert!(matches!(
            logger.flush().await,
            Err(PredictionLogError::WorkerClosed)
        ));
        worker.await.unwrap();
    }
}
