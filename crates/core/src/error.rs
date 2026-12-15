use thiserror::Error;

/// Errors produced while inspecting dataset contents.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CoreError {
    /// Tabular data could not be parsed.
    #[error("failed to parse tabular data: {0}")]
    Tabular(#[from] csv::Error),

    /// JSON data could not be parsed
    #[error("failed to parse JSON data: {0}")]
    Json(#[from] serde_json::Error),

    /// A string could not be parsed as a supported scientific content type
    #[error("unsupported content type: {value}")]
    ParseContentTypeError {
        /// Value not able to parse
        value: String,
    },

    /// An I/O error occurred while reading dataset content.
    #[error("failed to read dataset content: {0}")]
    Io(#[from] std::io::Error),

    /// A regex implementation has failed
    #[error("failed to parse regex pattern: {0}")]
    Regex(#[from] regex::Error),

    /// An error occurred while consuming a Parquet batch stream.
    #[error("Parquet batch stream failed: {0}")]
    ParquetStream(String),

    /// The number of columns in a Parquet batch differs from its supplied
    /// schema.
    #[error("Parquet batch contains {actual} columns, but {expected} column names were supplied")]
    ParquetColumnCountMismatch {
        /// Expected number of columns.
        expected: usize,
        /// Actual number of columns.
        actual: usize,
    },

    /// The supplied input type does not match the requested artifact format.
    #[error("artifact input does not match format {format}")]
    ArtifactInputMismatch {
        /// Requested artifact format.
        format: String,
    },
}
