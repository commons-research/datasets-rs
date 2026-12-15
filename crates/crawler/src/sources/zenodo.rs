use std::{collections::VecDeque, future::Future, ops::Range, time::Duration};

use bytes::{Bytes, BytesMut};
use futures::{AsyncRead, Stream, TryStreamExt, stream};
use zenodo_rs::{ArtifactSelector, Record, RecordId, RecordQuery, ZenodoClient, ZenodoError};

use super::super::{
    artifact::SourceArtifact,
    error::CrawlerError,
    repository::RepositorySummary,
    source::{DatasetSource, byte_range_len},
};

/// Number of records to request from Zenodo per search page.
const PAGE_SIZE: u32 = 25;

/// Minimum cooldown between operations with Zenodo.
const REQUEST_COOLDOWN: Duration = Duration::from_millis(4_100);

/// Executes a Zenodo operation and pauses before continuing.
///
/// # Errors
/// - Returns the error produced by the requested operation.
async fn paced_request<T, E>(
    request: impl Future<Output = Result<T, E>>,
    cooldown: Duration,
) -> Result<T, E> {
    let result = request.await;

    tokio::time::sleep(cooldown).await;

    result
}
/// Source for discovering public datasets from Zenodo
#[derive(Clone)]
pub struct ZenodoSource {
    /// Client used with Zenodo
    client: ZenodoClient,
    /// Client used for ranged artifact downloads
    range_client: reqwest::Client,
}

impl ZenodoSource {
    /// Creates an anonymous client for public Zenodo records
    ///
    /// # Errors
    /// - Returns error if client fails to initialize
    pub fn new() -> Result<Self, CrawlerError> {
        let client = ZenodoClient::anonymous_builder()
            .retry_options(zenodo_rs::RetryOptions {
                max_retries: 3,
                initial_delay: Duration::from_secs(5),
                max_delay: Duration::from_secs(60),
            })
            .build()?;

        let range_client = reqwest::Client::builder().build()?;

        Ok(Self { client, range_client })
    }
}

impl DatasetSource for ZenodoSource {
    fn discover_datasets(
        &self,
    ) -> Result<impl Stream<Item = Result<RepositorySummary, CrawlerError>> + Send, CrawlerError>
    {
        let repositories = stream::try_unfold(
            (self.client.clone(), 1_u32, VecDeque::<RepositorySummary>::new(), false),
            |(client, page_number, mut pending, finished)| {
                async move {
                    if let Some(repository) = pending.pop_front() {
                        return Ok::<_, ZenodoError>(Some((
                            repository,
                            (client, page_number, pending, finished),
                        )));
                    }

                    if finished {
                        return Ok(None);
                    }

                    let query = RecordQuery::builder()
                        .published()
                        .most_recent()
                        .page(page_number)
                        .size(PAGE_SIZE)
                        .build();

                    let page =
                        paced_request(client.search_records(&query), REQUEST_COOLDOWN).await?;

                    let finished = page.hits.len() < PAGE_SIZE as usize;

                    let mut pending =
                        page.hits.iter().map(dataset_summary).collect::<VecDeque<_>>();

                    let Some(repository) = pending.pop_front() else {
                        return Ok(None);
                    };

                    Ok(Some((repository, (client, page_number + 1, pending, finished))))
                }
            },
        )
        .map_err(CrawlerError::Zenodo);

        Ok(repositories)
    }

    fn list_artifacts<'a>(
        &'a self,
        repository_id: &'a str,
    ) -> impl Stream<Item = Result<SourceArtifact, CrawlerError>> + Send + 'a {
        async_stream::try_stream! {
            let record_id = parse_record_id(repository_id)?;
            let files = paced_request(self.client.list_record_files(record_id), REQUEST_COOLDOWN).await?;

            for file in files {
                yield SourceArtifact {
                    path: file.key,
                    size_bytes: file.size,
                };
            }
        }
    }

    async fn open_artifact<'a>(
        &'a self,
        dataset_id: &'a str,
        artifact: &'a SourceArtifact,
    ) -> Result<impl AsyncRead + Send + Unpin + 'a, CrawlerError> {
        let record_id = parse_record_id(dataset_id)?;
        let selector = ArtifactSelector::file(record_id, artifact.path.clone());

        let download =
            paced_request(self.client.open_artifact(&selector), REQUEST_COOLDOWN).await?;

        Ok(download.stream.map_err(std::io::Error::other).into_async_read())
    }

    fn provider(&self) -> &'static str {
        "zenodo"
    }

    fn resolve_repository(&self, repository_id: &str) -> Result<RepositorySummary, CrawlerError> {
        parse_record_id(repository_id)?;

        Ok(RepositorySummary {
            id: repository_id.to_owned(),
            url: format!("https://zenodo.org/records/{repository_id}"),
        })
    }

    async fn read_artifact_range<'a>(
        &'a self,
        repository_id: &'a str,
        artifact: &'a SourceArtifact,
        range: Range<u64>,
    ) -> Result<Bytes, CrawlerError> {
        let expected_len = byte_range_len(&range)?;

        if range.end > artifact.size_bytes {
            return Err(CrawlerError::InvalidByteRange { start: range.start, end: range.end });
        }

        parse_record_id(repository_id)?;

        let mut url = reqwest::Url::parse("https://zenodo.org/")
            .map_err(|error| CrawlerError::InvalidRangeResponse(error.to_string()))?;

        url.path_segments_mut()
            .map_err(|()| {
                CrawlerError::InvalidRangeResponse("Unable to construct Zenodo file URL".to_owned())
            })?
            .pop_if_empty()
            .extend(["records", repository_id, "files"])
            .extend(artifact.path.split('/'));

        url.query_pairs_mut().append_pair("download", "1");

        paced_request(
            async {
                let mut response = self
                    .range_client
                    .get(url)
                    .header(reqwest::header::ACCEPT_ENCODING, "identity")
                    .header(
                        reqwest::header::RANGE,
                        format!("bytes={}-{}", range.start, range.end - 1),
                    )
                    .send()
                    .await?;

                if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                    return Err(CrawlerError::InvalidRangeResponse(format!(
                        "Expected HTTP 206, received {}",
                        response.status(),
                    )));
                }

                let expected_content_range =
                    format!("bytes {}-{}/{}", range.start, range.end - 1, artifact.size_bytes);

                let content_range = response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok());

                if content_range != Some(expected_content_range.as_str()) {
                    return Err(CrawlerError::InvalidRangeResponse(format!(
                        "Expected {expected_content_range}, received {content_range:?}",
                    )));
                }

                let mut bytes = BytesMut::new();

                while let Some(chunk) = response.chunk().await? {
                    if chunk.len() > expected_len - bytes.len() {
                        return Err(CrawlerError::InvalidRangeResponse(
                            "Zenodo returned more bytes than requested".to_owned(),
                        ));
                    }

                    bytes.extend_from_slice(&chunk);
                }

                if bytes.len() != expected_len {
                    return Err(CrawlerError::InvalidRangeResponse(format!(
                        "Expected {expected_len} bytes, received {}",
                        bytes.len(),
                    )));
                }

                Ok(bytes.freeze())
            },
            REQUEST_COOLDOWN,
        )
        .await
    }
}

/// Converts a Zenodo record into metadata.
fn dataset_summary(record: &Record) -> RepositorySummary {
    let id = record.id.to_string();

    RepositorySummary { id: id.clone(), url: format!("https://zenodo.org/records/{id}") }
}

/// Parses the numeric Zenodo record identifier used by this source.
///
/// # Errors
/// - Returns [`CrawlerError::InvalidZenodoRecordId`] if unable to parse id
fn parse_record_id(dataset_id: &str) -> Result<RecordId, CrawlerError> {
    dataset_id
        .parse::<u64>()
        .map(RecordId)
        .map_err(|_| CrawlerError::InvalidZenodoRecordId(dataset_id.to_owned()))
}

#[cfg(test)]
#[allow(clippy::missing_panics_doc)]
mod tests {
    use zenodo_rs::RecordId;

    use super::{CrawlerError, parse_record_id};

    #[test]
    fn parses_numeric_record_id() {
        assert!(matches!(parse_record_id("123"), Ok(RecordId(123))));
    }

    #[test]
    fn rejects_invalid_record_id() {
        assert!(matches!(parse_record_id("invalid"), Err(CrawlerError::InvalidZenodoRecordId(_))));
    }

    use std::time::{Duration, Instant};

    use zenodo_rs::ZenodoError;

    use super::paced_request;

    #[tokio::test]
    async fn paced_request_waits_after_successful_operation() {
        let cooldown = Duration::from_millis(20);
        let started = Instant::now();

        let result = paced_request(async { Ok::<_, ZenodoError>(42) }, cooldown).await;

        assert!(matches!(result, Ok(42)));
        assert!(started.elapsed() >= cooldown);
    }

    #[tokio::test]
    async fn paced_request_waits_after_failed_operation() {
        let cooldown = Duration::from_millis(20);
        let started = Instant::now();

        let result = paced_request(
            async { Err::<(), _>(ZenodoError::InvalidState("simulated failure".to_owned())) },
            cooldown,
        )
        .await;

        assert!(matches!(
            result,
            Err(ZenodoError::InvalidState(message))
                if message == "simulated failure"
        ));

        assert!(started.elapsed() >= cooldown);
    }
}
