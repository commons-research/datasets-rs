use std::{fmt, ops::Range, path::Path, str::FromStr};
use bytes::{Bytes, BytesMut};
use datasets_core::ArtifactFormat;
use futures::{AsyncRead, Stream};
use strum::VariantArray;

use super::{artifact::SourceArtifact, error::CrawlerError, repository::RepositorySummary};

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

    /// Reads a specific byte range from a remote artifact.
    ///
    /// # Parameters
    /// - `repository_id`: Repository containing the artifact.
    /// - `artifact`: Metadata describing the artifact.
    /// - `range`: Start-inclusive, end-exclusive byte range.
    ///
    /// # Errors
    /// - Returns an error if the requested range cannot be retrieved.
    fn read_artifact_range<'a>(
        &'a self,
        repository_id: &'a str,
        artifact: &'a SourceArtifact,
        range: Range<u64>,
    ) -> impl Future<Output = Result<bytes::Bytes, CrawlerError>> + Send + 'a;
}

/// Accumulates a single requested byte range, with an exact size limit.
pub struct RangeBuffer {
    /// Number of bytes requested.
    expected: usize,
    /// Bytes received so far.
    bytes: BytesMut,
}

impl RangeBuffer {
    /// Validates the range before a network request is made.
    ///
    /// # Errors
    /// - Returns an error for an invalid range or an unrepresentable length.
    pub(crate) fn new(range: &Range<u64>, size: u64) -> Result<Self, CrawlerError> {
        if range.is_empty() || range.end > size {
            return Err(CrawlerError::InvalidByteRange { start: range.start, end: range.end });
        }

        let expected = usize::try_from(range.end - range.start)?;
        Ok(Self { expected, bytes: BytesMut::new() })
    }

    /// Checks any known response length before reading the body.
    ///
    /// # Errors
    /// - Returns an error when the advertised length differs from the request.
    pub(crate) fn check_length(&self, length: Option<u64>) -> Result<(), CrawlerError> {
        if let Some(length) = length
            && usize::try_from(length)? != self.expected
        {
            return Err(CrawlerError::InvalidRangeResponse(format!(
                "expected {} bytes, advertised {length}",
                self.expected
            )));
        }
        Ok(())
    }

    /// Adds a chunk while enforcing the requested size.
    ///
    /// # Errors
    /// - Returns an error before copying a chunk that would overflow the range.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<(), CrawlerError> {
        if chunk.len() > self.expected - self.bytes.len() {
            return Err(CrawlerError::InvalidRangeResponse(format!(
                "received more than the requested {} bytes",
                self.expected
            )));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    /// Returns the completed response.
    ///
    /// # Errors
    /// - Returns an error when the stream ends before the range is complete.
    pub(crate) fn finish(self) -> Result<Bytes, CrawlerError> {
        if self.bytes.len() != self.expected {
            return Err(CrawlerError::InvalidRangeResponse(format!(
                "expected {} bytes, received {}",
                self.expected,
                self.bytes.len()
            )));
        }
        Ok(self.bytes.freeze())
    }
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
    Parquet,
}

impl FileFormat {
    /// Returns the canonical name of the file format
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::PlainText => "plain-text",
            Self::Parquet => "parquet",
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
            ("data.parquet", FileFormat::Parquet),
            ("data.PARQUET", FileFormat::Parquet),
        ];

        for (path, expected) in cases {
            assert_eq!(FileFormat::from_path(path), Some(expected), "incorrect format for {path}");
        }
    }

    #[test]
    fn rejects_unsupported_file_extensions() {
        for path in ["data", "data.zip", "data.csv.gz", "image.png", "document.pdf", "data.csv.bak"]
        {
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
        assert!(matches!("avro".parse::<FileFormat>(), Err(CrawlerError::ParseFileFormat(_))));
    }

        #[test]
    fn range_buffer_rejects_invalid_bounds() {
        for (start, end) in [(2, 2), (7, 3), (0, 11)] {
            assert!(
                matches!(
                    RangeBuffer::new(&(start..end), 10),
                    Err(CrawlerError::InvalidByteRange { .. })
                ),
                "accepted {start}..{end} for a ten-byte artifact"
            );
        }
    }

    /// # Errors
    /// Returns an error if a valid response is rejected.
    #[test]
    fn range_buffer_accepts_exact_chunks() -> Result<(), CrawlerError> {
        let mut buffer = RangeBuffer::new(&(6..10), 10)?;
        buffer.check_length(None)?;
        buffer.check_length(Some(4))?;
        buffer.push(b"ab")?;
        buffer.push(b"")?;
        buffer.push(b"cd")?;
        assert_eq!(buffer.finish()?.as_ref(), b"abcd");
        Ok(())
    }

    /// # Errors
    /// Returns an error if the valid part of the response is rejected.
    #[test]
    fn range_buffer_rejects_wrong_lengths() -> Result<(), CrawlerError> {
        let mut buffer = RangeBuffer::new(&(3..7), 10)?;
        assert!(
            matches!(buffer.check_length(Some(5)), Err(CrawlerError::InvalidRangeResponse(_))),
            "an incorrect advertised size must fail"
        );
        buffer.push(b"abc")?;
        assert!(
            matches!(buffer.push(b"de"), Err(CrawlerError::InvalidRangeResponse(_))),
            "a chunk larger than the remaining space must fail"
        );
        assert!(
            matches!(buffer.finish(), Err(CrawlerError::InvalidRangeResponse(_))),
            "a truncated response must fail"
        );
        Ok(())
    }
}
