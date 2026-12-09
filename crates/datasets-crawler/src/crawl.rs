use std::time::{Duration, Instant};

use datasets_core::{ArtifactFormat, ArtifactStopReason, ContentType, classify_artifact};
use futures::{TryStreamExt, pin_mut};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::{
    CrawlerError, Failure, RepositoryAssessment,
    artifact::{ArtifactResult, SourceArtifact},
    database::Database,
    repository::{
        RepositoryPolicy, RepositoryResult, RepositoryStop, RepositorySummary,
        Stage::{ClassifyArtifact, ListArtifacts, OpenArtifact},
    },
    source::{DatasetSource, FileFormat},
};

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
pub async fn crawl<S: DatasetSource>(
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

impl<S: DatasetSource> CrawlSession<'_, S> {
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

        if let Some(repository_id) = &self.config.repository_id {
            let repository = self.source.resolve_repository(repository_id)?;

            let Some(result) = self.inspect_repository(&repository).await? else {
                return Ok(CrawlStatus::Interrupted);
            };

            self.database.save_repository(
                run_id,
                self.source.provider(),
                &result,
            )?;

            info!(
                repository = %repository.id,
                artifacts = result.artifacts.len(),
                failures = result.failures.len(),
                stop = ?result.stop,
                "repository saved"
            );

            return Ok(CrawlStatus::Completed);
        }

        let mut repositories_crawled = 0usize;

        let repositories = self.source.discover_datasets()?;
        pin_mut!(repositories);
        while let Some(repository) = tokio::select! {
            biased;

            () = self.cancellation.cancelled() => {
                return Ok(CrawlStatus::Interrupted);
            }

            repository = repositories.try_next() => repository?,
        } {
            if self.database.repository_is_crawled(self.source.provider(), &repository.id)? {
                continue;
            }

            info!(repository = %repository.id, "inspecting repository");

            let Some(result) = self.inspect_repository(&repository).await? else {
                return Ok(CrawlStatus::Interrupted);
            };

            // Persist only after the repository has finished.
            self.database.save_repository(run_id, self.source.provider(), &result)?;

            info!(
                repository = %repository.id,
                artifacts = result.artifacts.len(),
                failures = result.failures.len(),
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

            if let Some(format) = select_artifact_format(&artifact.path, self.config) {
                assessment.artifacts_eligible += 1;

                let Some(artifact_result) =
                    self.inspect_artifact(repository, &artifact, format).await?
                else {
                    return Ok(None);
                };

                if artifact_result.failure.is_none() {
                    assessment.artifacts_inspected += 1;

                    if artifact_result
                        .classifications
                        .iter()
                        .any(|classification| classification.valid() > 0)
                    {
                        assessment.artifacts_matched += 1;
                    }
                }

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
        format: ArtifactFormat,
    ) -> Result<Option<ArtifactResult>, CrawlerError> {
        let started = Instant::now();

        info!(
            repository = %repository.id,
            artifact = %artifact.path,
            size_bytes = artifact.size_bytes,
            "opening artifact"
        );

        let stream = tokio::select! {
            biased;

            () = self.cancellation.cancelled() => {
                return Ok(None);
            }

            result = self.source.open_artifact(&repository.id, artifact) => {
                match result {
                    Ok(stream) => stream,
                    Err(error) => {

                        return Ok(Some(ArtifactResult {
                            path: artifact.path.clone(),
                            format,
                            size_bytes: artifact.size_bytes,
                            classifications: Vec::new(),
                            failure: Some(Failure {
                                stage: OpenArtifact,
                                message: error.to_string(),
                            }),
                        }));
                    }
                }
            }
        };

        let reader = super::reader::BlockingReader::new(
            stream,
            self.cancellation,
            self.config.stall_timeout,
        );

        let result = tokio::task::block_in_place(|| {
            classify_artifact(reader, format, &self.config.content_types)
        });

        if self.cancellation.is_cancelled() {
            return Ok(None);
        }

        info!(
            repository = %repository.id,
            artifact = %artifact.path,
            elapsed_secs = started.elapsed().as_secs(),
            "artifact inspection finished"
        );

        let make_result = |classifications, failure| {
            ArtifactResult {
                path: artifact.path.clone(),
                format,
                size_bytes: artifact.size_bytes,
                classifications,
                failure,
            }
        };

        let failed = |stage, message| make_result(Vec::new(), Some(Failure { stage, message }));

        let result = match result {
            Ok(visit) => {
                let failure = match visit.stop {
                    ArtifactStopReason::EndOfInput | ArtifactStopReason::LowContentYield => None,

                    ArtifactStopReason::Error(error) => {
                        Some(Failure { stage: ClassifyArtifact, message: error })
                    }
                };

                make_result(visit.classifications, failure)
            }
            Err(_) if self.cancellation.is_cancelled() => return Ok(None),
            Err(error) => failed(ClassifyArtifact, error.to_string()),
        };

        Ok(Some(result))
    }
}

/// Selects an artifact format if the file is supported and permitted.
fn select_artifact_format(artifact_path: &str, config: &CrawlConfig) -> Option<ArtifactFormat> {
    let file_format = FileFormat::from_path(artifact_path)?;

    if config.formats.as_ref().is_some_and(|formats| !formats.contains(&file_format)) {
        return None;
    }

    Some(file_format.artifact_format())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use futures::{AsyncRead, Stream, io::Cursor, stream};
    use rusqlite::Connection;

    use super::*;

    /// Deterministic dataset source for offline crawler testing.
    struct TestSource;

    impl DatasetSource for TestSource {
        fn discover_datasets(
            &self,
        ) -> Result<impl Stream<Item = Result<RepositorySummary, CrawlerError>> + Send, CrawlerError>
        {
            Ok(stream::iter(["broken", "good"].map(|id| {
                Ok(RepositorySummary {
                    id: id.to_owned(),
                    url: format!("https://example.com/{id}"),
                })
            })))
        }

        fn list_artifacts<'a>(
            &'a self,
            repository_id: &'a str,
        ) -> impl Stream<Item = Result<SourceArtifact, CrawlerError>> + Send + 'a {
            let paths = if repository_id == "broken" {
                vec!["unavailable.csv", "broken.json", "ignored.zip"]
            } else {
                vec!["compounds.csv"]
            };

            stream::iter(
                paths
                    .into_iter()
                    .map(|path| Ok(SourceArtifact { path: path.to_owned(), size_bytes: 100 })),
            )
        }

        fn open_artifact<'a>(
            &'a self,
            _repository_id: &'a str,
            artifact: &'a SourceArtifact,
        ) -> impl Future<Output = Result<impl AsyncRead + Send + Unpin + 'a, CrawlerError>>
        {
            let data: &[u8] = match artifact.path.as_str() {
                "unavailable.csv" => {
                    return std::future::ready(Err(CrawlerError::Io(std::io::Error::other(
                        "simulated download failure",
                    ))));
                }
                "broken.json" => b"{\"smiles\":}",
                "compounds.csv" => b"smiles\nCCO\nO\n",
                _ => b"",
            };

            std::future::ready(Ok(Cursor::new(data)))
        }

        fn provider(&self) -> &'static str {
            "test"
        }
    }

    /// Creates a predictable configuration for crawler tests.
    fn test_config() -> CrawlConfig {
        CrawlConfig {
            content_types: vec![ContentType::Smiles],
            formats: None,
            max_repositories: None,
            stall_timeout: Duration::from_secs(1),
            repository_policy: RepositoryPolicy {
                min_artifacts_seen: 100,
                min_artifacts_inspected: 20,
                min_match_ratio: 0.05,
            },
            repository_id: None
        },
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continues_crawling_after_artifact_failures() -> Result<(), CrawlerError> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");

        let mut database = Database::open_database(&path)?;
        let cancellation = CancellationToken::new();

        let status = crawl(&TestSource, &mut database, &test_config(), &cancellation).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(database.repository_is_crawled("test", "good")?);
        assert!(!database.repository_is_crawled("test", "broken")?);

        let connection = Connection::open(&path)?;

        let failures: i64 =
            connection.query_row("SELECT COUNT(*) FROM failure", [], |row| row.get(0))?;

        assert_eq!(failures, 2);

        let artifacts: i64 =
            connection.query_row("SELECT COUNT(*) FROM artifact", [], |row| row.get(0))?;

        assert_eq!(artifacts, 3);

        let valid: i64 =
            connection.query_row("SELECT SUM(valid) FROM classification", [], |row| row.get(0))?;

        assert_eq!(valid, 2);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respects_repository_limit() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let cancellation = CancellationToken::new();
        let mut config = test_config();

        config.max_repositories = Some(1);

        let status = crawl(&TestSource, &mut database, &config, &cancellation).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(!database.repository_is_crawled("test", "good")?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respects_crawl_cancellation() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let cancellation = CancellationToken::new();

        cancellation.cancel();

        let status = crawl(&TestSource, &mut database, &test_config(), &cancellation).await?;

        assert_eq!(status, CrawlStatus::Interrupted);

        Ok(())
    }

    struct FixtureSource {
        paths: Vec<&'static str>,
        content: &'static [u8],
        listing_failure: bool,
        discovery_failure: bool,
        discovery_stream_failure: bool,
    }

    impl FixtureSource {
        fn new(paths: Vec<&'static str>, content: &'static [u8]) -> Self {
            Self {
                paths,
                content,
                listing_failure: false,
                discovery_failure: false,
                discovery_stream_failure: false,
            }
        }
    }

    impl DatasetSource for FixtureSource {
        fn discover_datasets(
            &self,
        ) -> Result<impl Stream<Item = Result<RepositorySummary, CrawlerError>> + Send, CrawlerError>
        {
            if self.discovery_failure {
                return Err(CrawlerError::SourceUnavailable("fixture discovery failure"));
            }

            let repositories: Vec<Result<RepositorySummary, CrawlerError>> =
                if self.discovery_stream_failure {
                    vec![Err(CrawlerError::SourceUnavailable("fixture discovery stream failure"))]
                } else {
                    vec![Ok(RepositorySummary {
                        id: "fixture".to_owned(),
                        url: "https://example.com/fixture".to_owned(),
                    })]
                };

            Ok(stream::iter(repositories))
        }

        fn list_artifacts<'a>(
            &'a self,
            _: &'a str,
        ) -> impl Stream<Item = Result<SourceArtifact, CrawlerError>> + Send + 'a {
            let artifacts: Vec<Result<SourceArtifact, CrawlerError>> = if self.listing_failure {
                vec![Err(CrawlerError::SourceUnavailable("fixture listing failure"))]
            } else {
                self.paths
                    .iter()
                    .map(|path| Ok(SourceArtifact { path: (*path).to_owned(), size_bytes: 100 }))
                    .collect()
            };

            stream::iter(artifacts)
        }

        fn open_artifact<'a>(
            &'a self,
            _: &'a str,
            _: &'a SourceArtifact,
        ) -> impl Future<Output = Result<impl AsyncRead + Send + Unpin + 'a, CrawlerError>> + Send + 'a
        {
            std::future::ready(Ok(Cursor::new(self.content)))
        }

        fn provider(&self) -> &'static str {
            "fixture"
        }
    }

    fn run_finished(path: &std::path::Path) -> Result<bool, CrawlerError> {
        let connection = Connection::open(path)?;

        Ok(connection.query_row(
            "SELECT finished_at IS NOT NULL FROM crawl_run ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?)
    }

    fn artifact_count(path: &std::path::Path) -> Result<i64, CrawlerError> {
        let connection = Connection::open(path)?;

        Ok(connection.query_row("SELECT COUNT(*) FROM artifact", [], |row| row.get(0))?)
    }

    #[tokio::test]
    async fn stops_repository_without_eligible_formats() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(
            vec!["a.zip", "b.zip", "c.zip", "should_not_reach.txt"],
            b"ordinary prose\nanother sentence\n",
        );

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let mut config = test_config();
        config.formats = Some(vec![FileFormat::PlainText]);
        config.repository_policy = RepositoryPolicy {
            min_artifacts_seen: 3,
            min_artifacts_inspected: 20,
            min_match_ratio: 0.05,
        };

        let cancellation = CancellationToken::new();

        let status = crawl(&source, &mut database, &config, &cancellation).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(artifact_count(&path)?, 0);
        assert!(!database.repository_is_crawled("fixture", "fixture")?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stops_repository_after_low_content_yield() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(
            vec!["one.txt", "two.txt", "three.txt"],
            b"this is ordinary prose\nand another ordinary sentence\n",
        );

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let mut config = test_config();
        config.formats = Some(vec![FileFormat::PlainText]);
        config.repository_policy = RepositoryPolicy {
            min_artifacts_seen: 100,
            min_artifacts_inspected: 2,
            min_match_ratio: 0.05,
        };

        let cancellation = CancellationToken::new();

        let status = crawl(&source, &mut database, &config, &cancellation).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert_eq!(artifact_count(&path)?, 2);
        assert!(!database.repository_is_crawled("fixture", "fixture")?);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn respects_configured_format_allowlist() -> Result<(), CrawlerError> {
        let source = FixtureSource::new(
            vec!["excluded.csv", "included.txt"],
            b"ordinary prose\nanother sentence\n",
        );

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let mut config = test_config();
        config.formats = Some(vec![FileFormat::PlainText]);

        let cancellation = CancellationToken::new();

        crawl(&source, &mut database, &config, &cancellation).await?;

        assert_eq!(artifact_count(&path)?, 1);

        let connection = Connection::open(&path)?;
        let stored_path: String =
            connection.query_row("SELECT path FROM artifact", [], |row| row.get(0))?;

        assert_eq!(stored_path, "included.txt");
        assert!(database.repository_is_crawled("fixture", "fixture")?);

        Ok(())
    }

    #[tokio::test]
    async fn records_artifact_listing_failure() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(Vec::new(), b"");
        source.listing_failure = true;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let status =
            crawl(&source, &mut database, &test_config(), &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);
        assert!(!database.repository_is_crawled("fixture", "fixture")?);

        let connection = Connection::open(&path)?;
        let stage: String =
            connection.query_row("SELECT stage FROM failure", [], |row| row.get(0))?;

        assert_eq!(stage, "list artifacts");

        Ok(())
    }

    #[tokio::test]
    async fn zero_repository_limit_skips_discovery() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(Vec::new(), b"");
        source.discovery_failure = true;

        let mut config = test_config();
        config.max_repositories = Some(0);

        let mut database = Database::open_database(":memory:")?;

        let status = crawl(&source, &mut database, &config, &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);

        Ok(())
    }

    #[tokio::test]
    async fn discovery_failure_is_propagated_and_run_is_finished() -> Result<(), CrawlerError> {
        let mut source = FixtureSource::new(Vec::new(), b"");
        source.discovery_failure = true;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let result = crawl(&source, &mut database, &test_config(), &CancellationToken::new()).await;

        assert!(matches!(
            result,
            Err(CrawlerError::SourceUnavailable("fixture discovery failure"))
        ));

        assert!(run_finished(&path)?);

        Ok(())
    }

    #[tokio::test]
    async fn discovery_stream_failure_is_propagated_and_run_is_finished() -> Result<(), CrawlerError>
    {
        let mut source = FixtureSource::new(Vec::new(), b"");
        source.discovery_stream_failure = true;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let result = crawl(&source, &mut database, &test_config(), &CancellationToken::new()).await;

        assert!(matches!(
            result,
            Err(CrawlerError::SourceUnavailable("fixture discovery stream failure"))
        ));

        assert!(run_finished(&path)?);

        Ok(())
    }

    #[tokio::test]
    async fn skips_previously_completed_repositories() -> Result<(), CrawlerError> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("test.sqlite");
        let mut database = Database::open_database(&path)?;

        let run_id = database.start_run()?;

        database.save_repository(
            run_id,
            "fixture",
            &RepositoryResult {
                repository: RepositorySummary {
                    id: "fixture".to_owned(),
                    url: "https://example.com/fixture".to_owned(),
                },
                artifacts: Vec::new(),
                failures: Vec::new(),
                stop: RepositoryStop::Exhausted,
            },
        )?;

        database.finish_run(run_id)?;

        let mut source = FixtureSource::new(Vec::new(), b"");
        source.listing_failure = true;

        let status =
            crawl(&source, &mut database, &test_config(), &CancellationToken::new()).await?;

        assert_eq!(status, CrawlStatus::Completed);

        let connection = Connection::open(&path)?;
        let failures: i64 =
            connection.query_row("SELECT COUNT(*) FROM failure", [], |row| row.get(0))?;

        assert_eq!(failures, 0);

        Ok(())
    }
}
