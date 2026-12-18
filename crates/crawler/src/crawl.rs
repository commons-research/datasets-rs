use std::time::{Duration, Instant};

use arrow_schema::DataType;
use datasets_core::{
    ArtifactInput, ArtifactStopReason, ContentType, ParquetInput, Visit, classify_artifact,
};
use futures::{StreamExt, TryStreamExt, pin_mut, stream};
use parquet::arrow::{ParquetRecordBatchStreamBuilder, ProjectionMask};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{
    CrawlerError, Failure,
    artifact::{ArtifactResult, SourceArtifact},
    database::Database,
    reader::ArtifactReader,
    repository::{
        RecrawlPolicy, RepositoryPolicy, RepositoryResult, RepositoryStop, RepositorySummary,
        Stage::{ClassifyArtifact, OpenArtifact},
    },
    source::{DatasetSource, FileFormat},
};
use crate::{RepositoryAssessment, reader::BlockingReader, repository::Stage::ListArtifacts};

/// Configuration for a repository-independent crawl.
#[derive(Debug, Clone)]
pub struct CrawlConfig {
    /// Scientific content types to seek.
    pub content_types: Vec<ContentType>,
    /// Optional file-format restrictions.
    pub formats: Option<Vec<FileFormat>>,
    /// Optional maximum number of repositories to successfully inspect.
    pub max_repositories: Option<usize>,
    /// Maximum time a streaming artifact may stall.
    pub stall_timeout: Duration,
    /// Policy governing early repository termination.
    pub repository_policy: RepositoryPolicy,
    /// Recrawl policy for repositories found through discovery.
    pub recrawl: RecrawlPolicy,
    /// Optional repository to inspect directly.
    pub repository_id: Option<String>,
}

/// Current state of crawl
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrawlStatus {
    /// Dataset query has been completed
    Completed,
    /// The crawl has not completed and has been cancelled
    Interrupted,
}

/// Discovers, inspects, classifies datasets from the specified source.
///
/// # Errors
/// - Returns an error if initial searches cannot be completed.
pub async fn crawl<S: DatasetSource + Clone + Unpin + 'static>(
    source: &S,
    database: &mut Database,
    config: &CrawlConfig,
    cancellation: &CancellationToken,
) -> Result<CrawlStatus, CrawlerError> {
    let mut session = CrawlSession { source, database, config, cancellation };

    session.run().await
}

/// Holds the state and dependencies for the crawl.
struct CrawlSession<'a, S: DatasetSource> {
    /// Remote source of discoverable and retrievable datasets.
    source: &'a S,
    /// The database where crawl results are stored.
    database: &'a mut Database,
    /// Configuration for crawling data source.
    config: &'a CrawlConfig,
    /// Token for tracking cancellation request of crawl.
    cancellation: &'a CancellationToken,
}

impl<S: DatasetSource + Clone + Unpin + 'static> CrawlSession<'_, S> {
    /// Runs the crawl over the repositories found from source.
    ///
    /// # Errors
    /// - Returns [`CrawlerError`] if search fails
    async fn run(&mut self) -> Result<CrawlStatus, CrawlerError> {
        let run_id = self.database.start_run()?;

        let result = self.run_repositories(run_id).await;

        self.database.finish_run(run_id)?;

        result
    }

    /// Inspects the current repository found.
    ///
    /// # Errors
    /// - Returns [`CrawlerError`] when failing to interact with repository.
    async fn run_repositories(&mut self, run_id: i64) -> Result<CrawlStatus, CrawlerError> {
        if self.config.max_repositories == Some(0) {
            return Ok(CrawlStatus::Completed);
        }

        let requested = self.config.repository_id.as_deref();
        let mut repositories = match requested {
            Some(id) => stream::iter([self.source.resolve_repository(id)]).boxed(),
            None => self.source.discover_datasets()?.boxed(),
        };
        let mut seen_this_run = std::collections::HashSet::new();
        let mut repositories_crawled = 0usize;

        while let Some(repository) = tokio::select! {
            biased;
            () = self.cancellation.cancelled() => return Ok(CrawlStatus::Interrupted),
            repository = repositories.try_next() => repository?,
        } {
            if requested.is_none() {
                let skip = match self.config.recrawl {
                    RecrawlPolicy::Days(0) => !seen_this_run.insert(repository.id.clone()),
                    policy => {
                        self.database.should_skip_repository(
                            self.source.provider(),
                            &repository.id,
                            policy,
                        )?
                    }
                };
                if skip {
                    continue;
                }
            }

            info!(repository = %repository.id, "inspecting repository");
            let Some(result) = self.inspect_repository(&repository).await? else {
                return Ok(CrawlStatus::Interrupted);
            };

            self.database.save_repository(
                run_id,
                self.source.provider(),
                &result,
                &self.config.content_types,
            )?;

            let artifact_failures = result.artifacts.iter().filter(|a| a.failure.is_some()).count();
            info!(
                repository = %repository.id,
                artifacts = result.artifacts.len(),
                failures = result.failures.len() + artifact_failures,
                stop = ?result.stop,
                "repository saved"
            );

            repositories_crawled += 1;
            if self.config.max_repositories.is_some_and(|limit| repositories_crawled >= limit) {
                break;
            }
        }

        Ok(CrawlStatus::Completed)
    }

    /// Inspects the supported artifacts in one dataset.
    ///
    /// # Errors
    /// - Returns a [`CrawlerError`] when failing to inspect repository.
    async fn inspect_repository(
        &self,
        repository: &RepositorySummary,
    ) -> Result<Option<RepositoryResult>, CrawlerError> {
        let artifacts = self.source.list_artifacts(&repository.id);
        pin_mut!(artifacts);

        let mut result = RepositoryResult {
            repository: repository.clone(),
            artifacts: Vec::new(),
            failures: Vec::new(),
            stop: RepositoryStop::Exhausted,
        };

        let mut assessment = RepositoryAssessment::default();

        loop {
            let next = tokio::select! {
                biased;

                () = self.cancellation.cancelled() => {
                    return Ok(None);
                }

                next = artifacts.try_next() => next,
            };

            let artifact = match next {
                Ok(Some(artifact)) => artifact,
                Ok(None) => break,
                Err(error) => {
                    result
                        .failures
                        .push(Failure { stage: ListArtifacts, message: error.to_string() });

                    result.stop = RepositoryStop::ListingFailed;
                    break;
                }
            };

            assessment.artifacts_seen += 1;

            if let Some(format) = select_file_format(&artifact.path, self.config) {
                assessment.artifacts_eligible += 1;

                let Some(artifact_result) =
                    self.inspect_artifact(repository, &artifact, format).await?
                else {
                    return Ok(None);
                };

                assessment.observe(&artifact_result);

                result.artifacts.push(artifact_result);
            }

            if let Some(stop) = assessment.assess(&self.config.repository_policy) {
                result.stop = stop;
                break;
            }
        }

        Ok(Some(result))
    }

    /// Inspects one supported artifact.
    ///
    /// # Errors
    /// - Returns [`CrawlerError`] when interacting with artifact fails.
    async fn inspect_artifact(
        &self,
        repository: &RepositorySummary,
        artifact: &SourceArtifact,
        format: FileFormat,
    ) -> Result<Option<ArtifactResult>, CrawlerError> {
        let started = Instant::now();

        info!(
            repository = %repository.id,
            artifact = %artifact.path,
            size_bytes = artifact.size_bytes,
            "opening artifact"
        );

        let result = tokio::select! {
            biased;

            () = self.cancellation.cancelled() => {
                return Ok(None);
            }

            result = async {
                if format == FileFormat::Parquet {
                    self.inspect_parquet(repository, artifact).await
                } else {
                    self.inspect_stream(repository, artifact, format).await
                }
            } => result,
        };

        if self.cancellation.is_cancelled() {
            return Ok(None);
        }

        let (classifications, failure) = match result {
            Ok(visit) => {
                let failure = match visit.stop {
                    ArtifactStopReason::EndOfInput | ArtifactStopReason::LowContentYield => None,

                    ArtifactStopReason::Error(message) => {
                        Some(Failure { stage: ClassifyArtifact, message })
                    }
                };

                (visit.classifications, failure)
            }

            Err(failure) => (Vec::new(), Some(failure)),
        };

        info!(
            repository = %repository.id,
            artifact = %artifact.path,
            elapsed_secs = started.elapsed().as_secs(),
            "artifact inspection finished"
        );

        Ok(Some(ArtifactResult {
            path: artifact.path.clone(),
            format,
            size_bytes: artifact.size_bytes,
            classifications,
            failure,
        }))
    }

    /// Inspects a Parquet artifact using ranged retrieval.
    ///
    /// # Errors
    /// - Returns [`Failure`] if metadata retrieval, stream construction, or
    ///   classification fails.
    async fn inspect_parquet(
        &self,
        repository: &RepositorySummary,
        artifact: &SourceArtifact,
    ) -> Result<Visit, Failure> {
        let reader = ArtifactReader::new(
            (*self.source).clone(),
            repository.id.clone(),
            artifact.clone(),
            self.config.stall_timeout,
        );

        let builder = ParquetRecordBatchStreamBuilder::new(reader)
            .await
            .map_err(|error| Failure { stage: OpenArtifact, message: error.to_string() })?;

        let string_columns: Vec<usize> = builder
            .schema()
            .fields()
            .iter()
            .enumerate()
            .filter_map(|(index, field)| {
                matches!(
                    field.data_type(),
                    DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
                )
                .then_some(index)
            })
            .collect();

        if string_columns.is_empty() {
            return Ok(Visit {
                classifications: Vec::new(),
                records: 0,
                stop: ArtifactStopReason::EndOfInput,
            });
        }

        let column_names = string_columns
            .iter()
            .map(|&index| builder.schema().field(index).name().clone())
            .collect();

        let projection = ProjectionMask::roots(builder.parquet_schema(), string_columns);

        let stream = builder
            .with_projection(projection)
            .build()
            .map_err(|error| Failure { stage: ClassifyArtifact, message: error.to_string() })?;

        let input =
            ArtifactInput::<std::io::Empty>::Parquet(ParquetInput::new(column_names, stream));

        classify_artifact(input, FileFormat::Parquet.artifact_format(), &self.config.content_types)
            .await
            .map_err(|error| Failure { stage: ClassifyArtifact, message: error.to_string() })
    }

    /// Inspects an artifact using sequential retrieval.
    ///
    /// # Errors
    /// - Returns [`Failure`] if the artifact cannot be opened or classified.
    async fn inspect_stream(
        &self,
        repository: &RepositorySummary,
        artifact: &SourceArtifact,
        format: FileFormat,
    ) -> Result<Visit, Failure> {
        let stream = self
            .source
            .open_artifact(&repository.id, artifact)
            .await
            .map_err(|error| Failure { stage: OpenArtifact, message: error.to_string() })?;

        let reader = BlockingReader::new(stream, self.cancellation, self.config.stall_timeout);

        tokio::task::block_in_place(|| {
            futures::executor::block_on(classify_artifact(
                ArtifactInput::Reader(reader),
                format.artifact_format(),
                &self.config.content_types,
            ))
        })
        .map_err(|error| Failure { stage: ClassifyArtifact, message: error.to_string() })
    }
}

/// Selects an artifact format if the file is supported and permitted.
fn select_file_format(artifact_path: &str, config: &CrawlConfig) -> Option<FileFormat> {
    let file_format = FileFormat::from_path(artifact_path)?;

    if config.formats.as_ref().is_some_and(|formats| !formats.contains(&file_format)) {
        return None;
    }

    Some(file_format)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use std::{future::Future, path::PathBuf};

    use futures::{AsyncRead, Stream, io::Cursor, stream};
    use rusqlite::Connection;

    use super::*;

    #[derive(Clone)]
    struct FixtureArtifact {
        path: &'static str,
        content: bytes::Bytes,
        size_bytes: u64,
        open_error: Option<&'static str>,
    }

    impl FixtureArtifact {
        fn new(path: &'static str, content: &'static [u8]) -> Self {
            Self {
                path,
                content: bytes::Bytes::from_static(content),
                size_bytes: 100,
                open_error: None,
            }
        }

        fn failed_open(path: &'static str, message: &'static str) -> Self {
            Self { path, content: bytes::Bytes::new(), size_bytes: 100, open_error: Some(message) }
        }
    }

    #[derive(Clone)]
    struct FixtureRepository {
        id: &'static str,
        url: String,
        artifacts: Vec<FixtureArtifact>,
        listing_error: Option<&'static str>,
    }

    impl FixtureRepository {
        fn new(id: &'static str, artifacts: Vec<FixtureArtifact>) -> Self {
            Self { id, url: format!("https://example.com/{id}"), artifacts, listing_error: None }
        }

        fn summary(&self) -> RepositorySummary {
            RepositorySummary { id: self.id.to_owned(), url: self.url.clone() }
        }
    }

    #[derive(Clone)]
    struct FixtureSource {
        repositories: Vec<FixtureRepository>,
        discovery_error: Option<&'static str>,
        discovery_stream_error: Option<&'static str>,
        cancel_on_open: Option<CancellationToken>,
    }

    impl FixtureSource {
        fn new(repositories: Vec<FixtureRepository>) -> Self {
            Self {
                repositories,
                discovery_error: None,
                discovery_stream_error: None,
                cancel_on_open: None,
            }
        }
    }

    impl DatasetSource for FixtureSource {
        fn discover_datasets(
            &self,
        ) -> Result<impl Stream<Item = Result<RepositorySummary, CrawlerError>> + Send, CrawlerError>
        {
            if let Some(message) = self.discovery_error {
                return Err(CrawlerError::SourceUnavailable(message));
            }

            let mut repositories: Vec<Result<RepositorySummary, CrawlerError>> =
                self.repositories.iter().map(|repo| Ok(repo.summary())).collect();

            if let Some(message) = self.discovery_stream_error {
                repositories.push(Err(CrawlerError::SourceUnavailable(message)));
            }

            Ok(stream::iter(repositories))
        }

        fn list_artifacts<'a>(
            &'a self,
            repository_id: &'a str,
        ) -> impl Stream<Item = Result<SourceArtifact, CrawlerError>> + Send + 'a {
            let Some(repository) = self.repositories.iter().find(|repo| repo.id == repository_id)
            else {
                return stream::iter(vec![Err(CrawlerError::SourceUnavailable(
                    "fixture repository not found",
                ))]);
            };

            let mut artifacts: Vec<Result<SourceArtifact, CrawlerError>> = repository
                .artifacts
                .iter()
                .map(|artifact| {
                    Ok(SourceArtifact {
                        path: artifact.path.to_owned(),
                        size_bytes: artifact.size_bytes,
                    })
                })
                .collect();

            if let Some(message) = repository.listing_error {
                artifacts.push(Err(CrawlerError::SourceUnavailable(message)));
            }

            stream::iter(artifacts)
        }

        fn open_artifact<'a>(
            &'a self,
            repository_id: &'a str,
            artifact: &'a SourceArtifact,
        ) -> impl Future<Output = Result<impl AsyncRead + Send + Unpin + 'a, CrawlerError>> + Send + 'a
        {
            if let Some(cancellation) = &self.cancel_on_open {
                cancellation.cancel();
            }

            let fixture = self
                .repositories
                .iter()
                .find(|repo| repo.id == repository_id)
                .and_then(|repo| repo.artifacts.iter().find(|item| item.path == artifact.path));

            let result = fixture.map_or_else(
                || Err(CrawlerError::SourceUnavailable("fixture artifact not found")),
                |item| {
                    item.open_error.map_or_else(
                        || Ok(Cursor::new(item.content.clone())),
                        |message| Err(CrawlerError::SourceUnavailable(message)),
                    )
                },
            );

            std::future::ready(result)
        }

        fn provider(&self) -> &'static str {
            "fixture"
        }

        fn resolve_repository(
            &self,
            repository_id: &str,
        ) -> Result<RepositorySummary, CrawlerError> {
            self.repositories
                .iter()
                .find(|repo| repo.id == repository_id)
                .map(FixtureRepository::summary)
                .ok_or(CrawlerError::SourceUnavailable("fixture repository not found"))
        }

        fn read_artifact_range<'a>(
            &'a self,
            repository_id: &'a str,
            artifact: &'a SourceArtifact,
            range: std::ops::Range<u64>,
        ) -> impl Future<Output = Result<bytes::Bytes, CrawlerError>> + Send + 'a {
            let result = (|| {
                if range.is_empty() || range.end > artifact.size_bytes {
                    return Err(CrawlerError::InvalidByteRange {
                        start: range.start,
                        end: range.end,
                    });
                }

                let start = usize::try_from(range.start)?;
                let end = usize::try_from(range.end)?;

                let fixture = self
                    .repositories
                    .iter()
                    .find(|repository| repository.id == repository_id)
                    .and_then(|repository| {
                        repository
                            .artifacts
                            .iter()
                            .find(|candidate| candidate.path == artifact.path)
                    })
                    .ok_or(CrawlerError::SourceUnavailable("fixture artifact not found"))?;

                let content = fixture.content.get(start..end).ok_or_else(|| {
                    CrawlerError::InvalidRangeResponse(
                        "fixture returned fewer bytes than requested".to_owned(),
                    )
                })?;

                Ok(bytes::Bytes::copy_from_slice(content))
            })();

            std::future::ready(result)
        }
    }

    fn test_config() -> CrawlConfig {
        CrawlConfig {
            content_types: vec![ContentType::Smiles],
            formats: None,
            max_repositories: None,
            stall_timeout: Duration::from_secs(1),
            repository_policy: RepositoryPolicy::default(),
            recrawl: RecrawlPolicy::Days(30),
            repository_id: None,
        }
    }
    struct TestDatabase {
        _directory: tempfile::TempDir,
        path: PathBuf,
        database: Database,
    }

    impl TestDatabase {
        fn new() -> Result<Self, CrawlerError> {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("test.sqlite");
            let database = Database::open_database(&path)?;

            Ok(Self { _directory: directory, path, database })
        }
    }

    fn query_i64(database: &TestDatabase, query: &str) -> Result<i64, CrawlerError> {
        let connection = Connection::open(&database.path)?;
        Ok(connection.query_row(query, [], |row| row.get(0))?)
    }

    fn run_finished(database: &TestDatabase) -> Result<bool, CrawlerError> {
        let connection = Connection::open(&database.path)?;

        Ok(connection.query_row(
            "SELECT finished_at IS NOT NULL FROM crawl_run ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?)
    }

    fn failures_at_stage(database: &TestDatabase, stage: &str) -> Result<i64, CrawlerError> {
        let connection = Connection::open(&database.path)?;

        Ok(connection.query_row(
            "SELECT COUNT(*) FROM failure WHERE stage = ?1",
            [stage],
            |row| row.get(0),
        )?)
    }

    fn first_artifact_path(database: &TestDatabase) -> Result<String, CrawlerError> {
        let connection = Connection::open(&database.path)?;

        Ok(connection.query_row("SELECT path FROM artifact LIMIT 1", [], |row| row.get(0))?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persists_completed_repositories_despite_artifact_failures() -> Result<(), CrawlerError>
    {
        let source = FixtureSource::new(vec![
            FixtureRepository::new(
                "broken",
                vec![
                    FixtureArtifact::failed_open("unavailable.csv", "simulated download failure"),
                    FixtureArtifact::new("broken.json", b"{\"smiles\":}"),
                    FixtureArtifact::new("ignored.zip", b""),
                ],
            ),
            FixtureRepository::new(
                "good",
                vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\nO\n")],
            ),
        ]);

        let mut database = TestDatabase::new()?;

        let status =
            crawl(&source, &mut database.database, &test_config(), &CancellationToken::new())
                .await?;

        assert_eq!(status, CrawlStatus::Completed);

        // Both attempts finished, even though one had artifact failures.
        assert!(database.database.repository_is_crawled("fixture", "broken")?);
        assert!(database.database.repository_is_crawled("fixture", "good")?);

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 3);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM failure")?, 2);

        assert_eq!(failures_at_stage(&database, "open artifact")?, 1);
        assert_eq!(failures_at_stage(&database, "classify artifact")?, 1);

        assert_eq!(query_i64(&database, "SELECT SUM(valid) FROM classification")?, 2);

        assert!(run_finished(&database)?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn records_repository_listing_failure_and_marks_attempt_crawled()
    -> Result<(), CrawlerError> {
        let mut repository = FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\nO\n")],
        );

        repository.listing_error = Some("fixture listing failure");

        let source = FixtureSource::new(vec![repository]);
        let mut database = TestDatabase::new()?;

        let status =
            crawl(&source, &mut database.database, &test_config(), &CancellationToken::new())
                .await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(database.database.repository_is_crawled("fixture", "fixture")?);

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 1);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM failure")?, 1);
        assert_eq!(failures_at_stage(&database, "list artifacts")?, 1);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adaptive_no_eligible_formats_marks_repository_crawled() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![
                FixtureArtifact::new("a.zip", b""),
                FixtureArtifact::new("b.zip", b""),
                FixtureArtifact::new("c.zip", b""),
                FixtureArtifact::new("should_not_reach.txt", b"ordinary prose"),
            ],
        )]);

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.formats = Some(vec![FileFormat::PlainText]);
        config.repository_policy = RepositoryPolicy {
            min_artifacts_seen: 3,
            min_artifacts_inspected: 100,
            min_match_ratio: 0.05,
        };

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(database.database.repository_is_crawled("fixture", "fixture")?);

        // The fourth artifact was never reached.
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 0);
        assert!(run_finished(&database)?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adaptive_low_content_yield_marks_repository_crawled() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![
                FixtureArtifact::new("one.txt", b"ordinary prose\nanother sentence\n"),
                FixtureArtifact::new("two.txt", b"more ordinary prose\nanother sentence\n"),
                FixtureArtifact::new("should_not_reach.csv", b"smiles\nCCO\nO\n"),
            ],
        )]);

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.repository_policy = RepositoryPolicy {
            min_artifacts_seen: 100,
            min_artifacts_inspected: 2,
            min_match_ratio: 0.05,
        };

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(database.database.repository_is_crawled("fixture", "fixture")?);

        // The third artifact was never reached.
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 2);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respects_configured_format_allowlist() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![
                FixtureArtifact::new("excluded.csv", b"smiles\nCCO\n"),
                FixtureArtifact::new("included.txt", b"ordinary prose\nanother sentence\n"),
            ],
        )]);

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.formats = Some(vec![FileFormat::PlainText]);

        crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 1);
        assert_eq!(first_artifact_path(&database)?, "included.txt");
        assert!(database.database.repository_is_crawled("fixture", "fixture")?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inspects_only_the_requested_repository() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(vec![
            FixtureRepository::new(
                "first",
                vec![FixtureArtifact::new("first.csv", b"smiles\nCCO\n")],
            ),
            FixtureRepository::new(
                "target",
                vec![FixtureArtifact::new("target.csv", b"smiles\nCCO\n")],
            ),
        ]);

        // Direct repository resolution must bypass discovery.
        source.discovery_error = Some("discovery should not be called");

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.repository_id = Some("target".to_owned());

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(!database.database.repository_is_crawled("fixture", "first")?);
        assert!(database.database.repository_is_crawled("fixture", "target")?);

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 1);
        assert_eq!(first_artifact_path(&database)?, "target.csv");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respects_repository_limit() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![
            FixtureRepository::new(
                "first",
                vec![FixtureArtifact::new("first.csv", b"smiles\nCCO\n")],
            ),
            FixtureRepository::new(
                "second",
                vec![FixtureArtifact::new("second.csv", b"smiles\nCCO\n")],
            ),
        ]);

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.max_repositories = Some(1);

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(database.database.repository_is_crawled("fixture", "first")?);
        assert!(!database.database.repository_is_crawled("fixture", "second")?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skips_previously_crawled_repositories() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\n")],
        )]);

        let mut database = TestDatabase::new()?;

        // First run completes normally.
        crawl(&source, &mut database.database, &test_config(), &CancellationToken::new()).await?;

        assert!(database.database.repository_is_crawled("fixture", "fixture")?);

        // If the repository is visited again, listing would fail.
        source.repositories[0].listing_error = Some("should not be reached");

        crawl(&source, &mut database.database, &test_config(), &CancellationToken::new()).await?;

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 1);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM failure")?, 0);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recrawl_uses_the_configured_interval() -> Result<(), CrawlerError> {
        use RecrawlPolicy::{Anytime, Days};

        let source = FixtureSource::new(vec![FixtureRepository::new("target", vec![])]);
        let mut database = TestDatabase::new()?;
        let mut config = test_config();
        let token = CancellationToken::new();
        crawl(&source, &mut database.database, &config, &token).await?;
        Connection::open(&database.path)?
            .execute("UPDATE repository SET last_crawled_at = datetime('now', '-8 days')", [])?;

        for (policy, expected) in [(Days(30), 0), (Anytime, 0), (Days(7), 1), (Days(7), 0)] {
            config.recrawl = policy;
            crawl(&source, &mut database.database, &config, &token).await?;
            let sql = "SELECT datasets_crawled FROM crawl_run ORDER BY id DESC LIMIT 1";
            assert_eq!(query_i64(&database, sql)?, expected, "{policy:?}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recrawl_zero_visits_each_id_once_per_run() -> Result<(), CrawlerError> {
        let repo = FixtureRepository::new("target", vec![]);
        let source = FixtureSource::new(vec![repo.clone(), repo]);
        let mut database = TestDatabase::new()?;
        let mut config = test_config();
        config.recrawl = RecrawlPolicy::Days(0);
        let token = CancellationToken::new();

        for _ in 0..2 {
            crawl(&source, &mut database.database, &config, &token).await?;
            let sql = "SELECT datasets_crawled FROM crawl_run ORDER BY id DESC LIMIT 1";
            assert_eq!(query_i64(&database, sql)?, 1);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zero_repository_limit_skips_discovery() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(Vec::new());
        source.discovery_error = Some("discovery should not be called");

        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.max_repositories = Some(0);

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM repository")?, 0);
        assert!(run_finished(&database)?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_before_repository_leaves_it_eligible() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\n")],
        )]);

        let mut database = TestDatabase::new()?;
        let cancellation = CancellationToken::new();

        cancellation.cancel();

        let status = crawl(&source, &mut database.database, &test_config(), &cancellation).await?;

        assert_eq!(status, CrawlStatus::Interrupted);
        assert!(!database.database.repository_is_crawled("fixture", "fixture")?);

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM repository")?, 0);
        assert!(run_finished(&database)?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_json_match_does_not_prevent_low_yield_stop() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![
                FixtureArtifact::new("partial.json", br#"[{"smiles":"CCO"},{"smiles":}]"#),
                FixtureArtifact::new("miss.csv", b"smiles\nC(\n"),
                FixtureArtifact::new("unreached.csv", b"smiles\nCCO\n"),
            ],
        )]);
        let mut database = TestDatabase::new()?;
        let mut config = test_config();
        config.repository_policy.min_artifacts_inspected = 1;
        config.repository_policy.min_match_ratio = 0.5;

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(failures_at_stage(&database, "classify artifact")?, 1);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 2);
        assert_eq!(
            query_i64(&database, "SELECT COUNT(*) FROM artifact WHERE path = 'unreached.csv'")?,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_during_inspection_does_not_persist_partial_repository()
    -> Result<(), CrawlerError> {
        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\n")],
        )]);

        let mut database = TestDatabase::new()?;
        let cancellation = CancellationToken::new();

        let mut source = source;
        source.cancel_on_open = Some(cancellation.clone());

        let status = crawl(&source, &mut database.database, &test_config(), &cancellation).await?;

        assert_eq!(status, CrawlStatus::Interrupted);
        assert!(!database.database.repository_is_crawled("fixture", "fixture")?);

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM repository")?, 0);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM artifact")?, 0);
        assert!(run_finished(&database)?);

        source.cancel_on_open = None;
        let mut config = test_config();
        config.recrawl = RecrawlPolicy::Anytime;
        let retry =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;
        assert_eq!(retry, CrawlStatus::Completed);
        assert!(database.database.repository_is_crawled("fixture", "fixture")?, "retry saved");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_failure_is_propagated_and_run_is_finished() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(Vec::new());
        source.discovery_error = Some("fixture discovery failure");

        let mut database = TestDatabase::new()?;

        let result =
            crawl(&source, &mut database.database, &test_config(), &CancellationToken::new()).await;

        assert!(matches!(
            result,
            Err(CrawlerError::SourceUnavailable("fixture discovery failure"))
        ));

        assert!(run_finished(&database)?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_stream_failure_preserves_prior_results() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact::new("compounds.csv", b"smiles\nCCO\n")],
        )]);

        source.discovery_stream_error = Some("fixture discovery stream failure");

        let mut database = TestDatabase::new()?;

        let result =
            crawl(&source, &mut database.database, &test_config(), &CancellationToken::new()).await;

        assert!(matches!(
            result,
            Err(CrawlerError::SourceUnavailable("fixture discovery stream failure"))
        ));

        // The repository was saved before discovery failed.
        assert!(database.database.repository_is_crawled("fixture", "fixture")?);
        assert!(run_finished(&database)?);

        Ok(())
    }

    #[test]
    fn selects_parquet_without_format_restrictions() {
        let config = test_config();

        assert_eq!(select_file_format("data.parquet", &config), Some(FileFormat::Parquet));
    }

    #[test]
    fn selects_parquet_when_explicitly_requested() {
        let mut config = test_config();
        config.formats = Some(vec![FileFormat::Parquet]);

        assert_eq!(select_file_format("data.parquet", &config), Some(FileFormat::Parquet));

        assert_eq!(select_file_format("data.csv", &config), None);
    }

    #[test]
    fn excludes_parquet_when_not_requested() {
        let mut config = test_config();
        config.formats = Some(vec![FileFormat::Csv]);

        assert_eq!(select_file_format("data.parquet", &config), None);
    }

    #[tokio::test]
    async fn artifact_reader_reads_requested_range() -> Result<(), CrawlerError> {
        let content: &'static [u8] = b"0123456789";

        let source = FixtureSource::new(vec![FixtureRepository::new(
            "fixture",
            vec![FixtureArtifact {
                path: "data.parquet",
                content: bytes::Bytes::from_static(content),
                size_bytes: 10,
                open_error: None,
            }],
        )]);

        let artifact = SourceArtifact { path: "data.parquet".to_owned(), size_bytes: 10 };

        let mut reader =
            ArtifactReader::new(source, "fixture".to_owned(), artifact, Duration::from_secs(1));

        let bytes =
            parquet::arrow::async_reader::AsyncFileReader::get_bytes(&mut reader, 3..7).await?;

        assert_eq!(bytes.as_ref(), b"3456");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn classifies_parquet_through_ranges_offline() -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use arrow_array::{Int32Array, RecordBatch, StringArray};
        use arrow_schema::{Field, Schema};
        use parquet::arrow::ArrowWriter;

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("smiles", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![1, 2, 3])),
                Arc::new(StringArray::from(vec!["CCO", "O", "C("])),
            ],
        )?;
        let mut buffer = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buffer, batch.schema(), None)?;
        writer.write(&batch)?;
        writer.close()?;
        let content = bytes::Bytes::from(buffer);
        let fixture = FixtureArtifact {
            path: "compounds.parquet",
            size_bytes: u64::try_from(content.len())?,
            content,
            open_error: Some("sequential access is forbidden in this test"),
        };
        let source = FixtureSource::new(vec![FixtureRepository::new("fixture", vec![fixture])]);
        let mut database = TestDatabase::new()?;

        let status =
            crawl(&source, &mut database.database, &test_config(), &CancellationToken::new())
                .await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM failure")?, 0);
        assert_eq!(
            query_i64(
                &database,
                "SELECT COUNT(*) FROM classification c JOIN artifact a ON a.id = c.artifact_id
                 WHERE a.format = 'parquet' AND c.location = 'smiles' AND c.content_type = 'smiles'
                 AND c.inspected = 3 AND c.valid = 2",
            )?,
            1
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires network access to Hugging Face"]
    async fn classifies_huggingface_parquet_smiles() -> Result<(), CrawlerError> {
        let source = crate::HuggingFaceSource::new()?;
        let mut database = TestDatabase::new()?;
        let mut config = test_config();

        config.repository_id = Some("eth-sri/smiles-eval".to_owned());
        config.formats = Some(vec![FileFormat::Parquet]);
        config.stall_timeout = Duration::from_secs(60);

        let status =
            crawl(&source, &mut database.database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);

        assert!(
            query_i64(&database, "SELECT COUNT(*) FROM artifact WHERE format = 'parquet'",)? > 0
        );

        assert_eq!(query_i64(&database, "SELECT COUNT(*) FROM failure",)?, 0);

        assert!(
            query_i64(
                &database,
                "SELECT COUNT(*) FROM classification
     WHERE content_type = 'smiles'
     AND location = 'output'
     AND valid > 100",
            )? > 0
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_repo_revisits_without_discovery() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(vec![FixtureRepository::new(
            "target",
            vec![FixtureArtifact::new("first.csv", b"smiles\nCCO\n")],
        )]);
        let mut database = TestDatabase::new()?;
        let mut config = test_config();
        let cancellation = CancellationToken::new();
        crawl(&source, &mut database.database, &config, &cancellation).await?;

        source.discovery_error = Some("direct lookup must bypass discovery");
        source.repositories[0].artifacts =
            vec![FixtureArtifact::new("second.csv", b"smiles\nCCN\n")];
        config.recrawl = RecrawlPolicy::Anytime;
        config.repository_id = Some("target".to_owned());

        let status = crawl(&source, &mut database.database, &config, &cancellation).await?;
        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(
            query_i64(&database, "SELECT COUNT(*) FROM artifact WHERE path = 'second.csv'")?,
            1
        );
        Ok(())
    }
}
