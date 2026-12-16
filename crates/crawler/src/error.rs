use std::io;

use datasets_core::CoreError;
use thiserror::Error;

/// Error handling for crawling datasets
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CrawlerError {
    /// Artifact not classifiable
    #[error("dataset classification failed: {0}")]
    Core(#[from] CoreError),
    /// Operation against HF failed
    #[error("Hugging Face operation failed: {0}")]
    HuggingFace(#[from] hf_hub::HFError),
    /// Hugging Face repository ID was invalid.
    #[error("invalid Hugging Face repository ID: {0}")]
    InvalidHuggingFaceRepositoryId(String),
    /// Error returned from Zenodo client
    #[error("Zenodo request failed: {0}")]
    Zenodo(#[from] zenodo_rs::ZenodoError),
    /// Zenodo ID was invalid
    #[error("invalid Zenodo record ID: {0}")]
    InvalidZenodoRecordId(String),
    /// Reading downloaded artifact failed
    #[error("failed to read downloaded artifact: {0}")]
    Io(#[from] io::Error),
    /// Tokio async runtime failure
    #[error("failed to initialize Tokio runtime: {0}")]
    Runtime(#[source] io::Error),
    /// The selected source is not available in this build
    #[error("source is not available yet: {0}")]
    SourceUnavailable(&'static str),
    /// Parsing file format failed
    #[error("failed to parse file format: {0}")]
    ParseFileFormat(String),
    /// Error operating sqlite database
    #[error("database operation failed: {0}")]
    Database(#[from] rusqlite::Error),
    /// Failed to convert an integer
    #[error("integer conversion failed: {0}")]
    IntegerConversion(#[from] std::num::TryFromIntError),
    /// Parquet decoding or metadata retrieval failed.
    #[error("Parquet operation failed: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    /// HTTP range request failed.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Artifact has no direct URL for range retrieval.
    #[error("artifact has no range-readable download URL: {0}")]
    MissingArtifactDownloadUrl(String),
    /// Requested byte range is invalid.
    #[error("invalid byte range: {start}..{end}")]
    InvalidByteRange {
        /// Start of range
        start: u64,
        /// End of range
        end: u64,
    },
    /// Server returned bytes that do not match the requested range.
    #[error("invalid range response: {0}")]
    InvalidRangeResponse(String),
}
