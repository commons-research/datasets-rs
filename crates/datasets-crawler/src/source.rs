use std::{fmt, path::Path, str::FromStr, ops::Range};

use datasets_core::ArtifactFormat;
use futures::{AsyncRead, Stream};
use strum::VariantArray;

use super::{artifact::SourceArtifact, error::CrawlerError, repository::RepositorySummary};

/// Reads arbitrary byte ranges from a remote artifact.
pub trait ArtifactRangeReader: Send + Sync {
    /// Reads the requested byte range.
    ///
    /// # Errors
    /// - Returns an error if the range cannot be retrieved.
    fn read_range(
        &self,
        range: Range<u64>,
    ) -> impl Future<Output = Result<Vec<u8>, CrawlerError>> + Send;
}

/// Operations required to discover and retrieve remote datasets
pub trait DatasetSource: Send + Sync {
    /// Discovers datasets available from the remote source.
    ///
    /// # Errors
    /// - Returns an error if dataset discovery fails.
    fn discover_datasets(
        &self,
    ) -> Result<impl Stream<Item = Result<RepositorySummary, CrawlerError>> + Send, CrawlerError>;

    /// Lists the artifacts available within a dataset.
    ///
    /// Parameters:
    /// - `dataset_id`: Identifier of the dataset whose artifacts should be
    ///   listed.
    ///
    /// # Errors
    /// - Returns an error if artifact listing fails.
    fn list_artifacts<'a>(
        &'a self,
        repository_id: &'a str,
    ) -> impl Stream<Item = Result<SourceArtifact, CrawlerError>> + Send + 'a;

    /// Opens a remote artifact for asynchronous reading.
    ///
    /// # Parameters
    /// - `dataset_id`: Identifier of the dataset containing the artifact.
    /// - `artifact`: Metadata describing the artifact to open.
    ///
    /// # Errors
    /// - Returns an error if the artifact cannot be opened.
    fn open_artifact<'a>(
        &'a self,
        dataset_id: &'a str,
        artifact: &'a SourceArtifact,
    ) -> impl Future<Output = Result<impl AsyncRead + Send + Unpin + 'a, CrawlerError>> + Send + 'a;

    /// Returns the provider identifier used for database records.
    fn provider(&self) -> &'static str;

    /// Resolves a source-specific repository identifier.
    ///
    /// # Errors
    /// - Returns an error if the repository identifier is invalid.
    fn resolve_repository(&self, repository_id: &str) -> Result<RepositorySummary, CrawlerError>;

    /// Opens an owned reader for random-access artifact retrieval.
    ///
    /// # Errors
    /// - Returns an error if a range reader cannot be created.
    fn open_artifact_range_reader(
        &self,
        repository_id: &str,
        artifact: &SourceArtifact,
    ) -> Result<impl ArtifactRangeReader + Send + 'static, CrawlerError>;
}

pub(crate) fn byte_range_len(range: &Range<u64>) -> Result<usize, CrawlerError> {
    if range.start >= range.end {
        return Err(CrawlerError::InvalidByteRange {
            start: range.start,
            end: range.end,
        });
    }

    Ok(usize::try_from(range.end - range.start)?)
}

/// File format exposed by dataset source
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, VariantArray)]
#[non_exhaustive]
pub enum FileFormat {
    /// Comma-separated values
    Csv,
    /// JSON document
    Json,
    /// Plain text formatted files
    PlainText,
    /// Apache Parquet columnar data
    Parquet
}

impl FileFormat {
    /// Returns the canonical name of the file format
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::PlainText => "plain-text",
            Self::Parquet => "parquet"
        }
    }

    /// Returns structural artifact format
    #[must_use]
    pub const fn artifact_format(self) -> ArtifactFormat {
        match self {
            Self::Csv | Self::PlainText => ArtifactFormat::Tabular,
            Self::Json => ArtifactFormat::Json,
            Self::Parquet => ArtifactFormat::Parquet,
        }
    }

    /// Returns all supported file formats
    #[must_use]
    pub fn all_formats() -> Vec<Self> {
        Self::VARIANTS.to_vec()
    }

    /// Returns the file format implied by a path's extension if supported.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();

        match extension.as_str() {
            "csv" | "tsv" => Some(Self::Csv),
            "json" | "jsonl" | "ndjson" => Some(Self::Json),
            "txt" | "smi" => Some(Self::PlainText),
            "parquet" => Some(Self::Parquet),
            _ => None,
        }
    }
}

impl fmt::Display for FileFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FileFormat {
    type Err = CrawlerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "csv" => Ok(Self::Csv),
            "json" => Ok(Self::Json),
            "txt" | "text" | "plain-text" => Ok(Self::PlainText),
            "parquet" => Ok(Self::Parquet),
            _ => Err(CrawlerError::ParseFileFormat(s.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_panics_doc)]

    use super::*;

    #[test]
    fn recognizes_supported_file_extensions() {
        let cases = [
            ("data.csv", FileFormat::Csv),
            ("data.tsv", FileFormat::Csv),
            ("data.CSV", FileFormat::Csv),
            ("data.json", FileFormat::Json),
            ("data.jsonl", FileFormat::Json),
            ("data.ndjson", FileFormat::Json),
            ("data.JSONL", FileFormat::Json),
            ("data.txt", FileFormat::PlainText),
            ("data.smi", FileFormat::PlainText),
            ("directory/data.csv", FileFormat::Csv),
        ];

        for (path, expected) in cases {
            assert_eq!(FileFormat::from_path(path), Some(expected), "incorrect format for {path}");
        }
    }

    #[test]
    fn rejects_unsupported_file_extensions() {
        for path in [
            "data",
            "data.zip",
            "data.csv.gz",
            "data.parquet",
            "image.png",
            "document.pdf",
            "data.csv.bak",
        ] {
            assert_eq!(FileFormat::from_path(path), None, "unsupported path accepted: {path}");
        }
    }

    /// # Errors
    /// - Returns `CrawlerError` if parsing fails
    #[test]
    fn file_formats_round_trip() -> Result<(), CrawlerError> {
        for format in FileFormat::all_formats() {
            assert_eq!(format.to_string().parse::<FileFormat>()?, format);
        }

        Ok(())
    }

    #[test]
    fn rejects_unknown_file_format() {
        assert!(matches!("parquet".parse::<FileFormat>(), Err(CrawlerError::ParseFileFormat(_))));
    }
}
