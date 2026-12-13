use anyhow::{Context, anyhow, bail};
use model_registry::LoadableModel;
use model_registry::capture::predictions::{
    PredictionLogConfig, PredictionLogError, PredictionLogger, PredictionRecord, StorageMode,
};
use model_registry::hotreload::manager::{ModelManager, Options};
use model_registry::storage::s3::S3Storage;
use std::io;
use std::path::Path;
use std::time::Duration;

struct SampleModel {
    name: String,
    version: String,
    message: String,
}

impl LoadableModel for SampleModel {
    type Error = io::Error;

    fn load_from_disk(path: &Path, name: &str, version: &str) -> Result<Self, Self::Error> {
        log::info!("Loading model from disk at path: {:?}", path);
        let contents = std::fs::read(path.join("model.onnx.json"))?;
        Ok(Self {
            name: name.to_string(),
            version: version.to_string(),
            message: String::from_utf8(contents)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        })
    }

    fn validate(&self) -> Result<(), Self::Error> {
        log::info!(
            "Validating model {} with version: {}",
            self.name,
            self.version
        );
        if self.message.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "model message must not be empty",
            ));
        }
        Ok(())
    }
}

impl SampleModel {
    fn predict(
        &self,
        input: &str,
        logger: &PredictionLogger,
    ) -> Result<String, PredictionLogError> {
        let output = format!("{input}: {}", self.message);

        logger.try_log(&PredictionRecord::now(
            &self.name,
            &self.version,
            input,
            &output,
        ))?;
        Ok(output)
    }
}

const USAGE: &str =
    "usage: mr-simple-test <bucket> <model> <tag> [interval-secs] [cache-dir] [flush-secs]";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    tracing::info!("Starting mr-simple-test");

    if let Err(e) = main_int().await {
        log::error!("{}", e);
        return Err(e);
    }
    Ok(())
}

async fn main_int() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let bucket = args.next().ok_or_else(|| anyhow!(USAGE))?;
    let model = args.next().ok_or_else(|| anyhow!(USAGE))?;
    let tag = args.next().ok_or_else(|| anyhow!(USAGE))?;
    let interval_secs = args
        .next()
        .map_or(Ok(5), |value| value.parse())
        .context("invalid interval-secs")?;
    let cache_dir = args
        .next()
        .unwrap_or_else(|| ".model-registry-cache".into());
    let flush_secs: u64 = args
        .next()
        .map_or(Ok(3600), |value| value.parse())
        .context("invalid flush-secs")?;
    if flush_secs == 0 {
        bail!("flush-secs must be greater than zero");
    }
    if args.next().is_some() {
        bail!(USAGE);
    }

    tracing::info!(bucket, model, tag, "info");
    tracing::info!(cache_dir, "info");

    // S3Storage blocks on its own runtime, which is not allowed on an async thread
    let storage_bucket = bucket.clone();
    let storage = tokio::task::spawn_blocking(move || {
        S3Storage::new(&storage_bucket).map_err(|e| e.to_string())
    })
    .await?
    .map_err(|e| anyhow!(e))?;
    let client = storage.client();
    let manager = ModelManager::<SampleModel>::new(
        Box::new(storage),
        model.clone(),
        tag,
        cache_dir,
        Options {
            interval_secs,
            keep_versions: 2,
        },
    )
    .await
    .map_err(|e| anyhow!(e.to_string()))?;

    let logger = PredictionLogger::start(
        client,
        PredictionLogConfig {
            bucket: bucket.clone(),
            flush_interval: Duration::from_secs(flush_secs),
            mode: StorageMode::Memory {
                max_records: usize::MAX,
            },
            ..Default::default()
        },
    );
    log::info!(
        "Capturing sample predictions to s3://{bucket}/predictions/ every {flush_secs} seconds"
    );

    let mut displayed = String::new();
    let mut previous_stats = logger.stats();
    loop {
        let (state, output) = {
            let current = manager.get_model();
            (
                format!("{}: {}", current.version, current.message),
                current.predict("sample input", &logger)?,
            )
        };
        if state != displayed {
            log::info!("Loaded model {state}");
            displayed = state;
        }
        log::info!("Sample prediction: {output}");
        let stats = logger.stats();
        if stats.failed_uploads > previous_stats.failed_uploads {
            log::warn!("Prediction upload failed; buffered records will be retried");
        }
        if stats.uploaded_batches > previous_stats.uploaded_batches {
            log::info!("Prediction batch uploaded to s3://{bucket}/predictions/");
        }
        previous_stats = stats;
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_s3::config::{BehaviorVersion, Credentials, Region};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[tokio::test]
    async fn flushes_buffered_predictions_on_interval() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            let (header_end, body_len) = loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0, "connection closed before request headers");
                request.extend_from_slice(&buffer[..count]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header_end = pos + 4;
                    let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                    let body_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .expect("missing content-length");
                    break (header_end, body_len);
                }
            };
            while request.len() < header_end + body_len {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0, "connection closed before request body");
                request.extend_from_slice(&buffer[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            request
        });

        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(format!("http://{address}"))
            .force_path_style(true)
            .build();
        let mut server = tokio::task::spawn_blocking(move || server.join().unwrap());
        let logger = PredictionLogger::start(
            aws_sdk_s3::Client::from_conf(config),
            PredictionLogConfig {
                bucket: "test-bucket".into(),
                flush_interval: Duration::from_millis(700),
                mode: StorageMode::Memory {
                    max_records: usize::MAX,
                },
                ..Default::default()
            },
        );
        let model = SampleModel {
            name: "test-model".into(),
            version: "v2".into(),
            message: "message v2".into(),
        };
        model.predict("test input", &logger).unwrap();
        model.predict("another input", &logger).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut server)
                .await
                .is_err()
        );
        let request = tokio::time::timeout(Duration::from_secs(5), &mut server)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while logger.stats().uploaded_batches == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(logger.stats().uploaded_batches, 1);
        assert_eq!(logger.stats().failed_uploads, 0);

        let header_end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let headers = std::str::from_utf8(&request[..header_end]).unwrap();
        assert!(headers.starts_with("PUT /test-bucket/predictions/"));
        let records: Vec<serde_json::Value> = std::str::from_utf8(&request[header_end..])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["model_name"], "test-model");
        assert_eq!(records[0]["model_version"], "v2");
        assert_eq!(records[0]["input"], "test input");
        assert_eq!(records[0]["output"], "test input: message v2");
        assert!(records[0]["timestamp_ms"].is_number());
        assert_eq!(records[1]["input"], "another input");
    }
}
