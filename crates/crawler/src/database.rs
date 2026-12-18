//! Sqlite database initialization for crawler results.
use std::path::Path;

use datasets_core::ContentType;
use rusqlite::{Connection, Transaction, params};

use super::{CrawlerError, Failure, RecrawlPolicy, RepositoryResult, artifact::ArtifactResult};

/// Manages database storage of crawler results.
pub struct Database {
    /// Sqlite connection used to persist crawl results.
    connection: Connection,
}

impl Database {
    /// Opens the database and creates its tables if they do not exist.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or initialized.
    pub fn open_database(path: impl AsRef<Path>) -> Result<Self, CrawlerError> {
        let connection = Connection::open(path)?;

        connection.execute_batch(
            "
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS crawl_run (
            id                  INTEGER PRIMARY KEY,
            started_at          TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            finished_at         TEXT,
            datasets_crawled    INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS repository (
            id          INTEGER PRIMARY KEY,
            provider      TEXT NOT NULL,
            external_id   TEXT NOT NULL,
            url         TEXT NOT NULL,
            last_crawled_at TEXT,
            UNIQUE (provider, external_id)
        );

        CREATE TABLE IF NOT EXISTS artifact (
            id                  INTEGER PRIMARY KEY,
            repository_id       INTEGER NOT NULL REFERENCES repository(id),
            path                TEXT NOT NULL,
            format              TEXT NOT NULL,
            size_bytes          INTEGER NOT NULL,
            UNIQUE (repository_id, path)
        );

        CREATE TABLE IF NOT EXISTS classification (
            artifact_id     INTEGER NOT NULL REFERENCES artifact(id),
            content_type    TEXT NOT NULL,
            location        TEXT NOT NULL,
            inspected       INTEGER NOT NULL,
            valid           INTEGER NOT NULL,
            PRIMARY KEY (artifact_id, content_type, location)
        );

        CREATE TABLE IF NOT EXISTS failure (
            id              INTEGER PRIMARY KEY,
            repository_id   INTEGER NOT NULL REFERENCES repository(id),
            artifact_id     INTEGER REFERENCES artifact(id),
            stage           TEXT NOT NULL,
            message         TEXT NOT NULL,
            failed_at       TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        ",
        )?;

        Ok(Self { connection })
    }

    /// Starts a new crawl run and returns its database ID.
    ///
    /// # Errors
    /// - Returns an error if the run cannot be inserted.
    pub fn start_run(&self) -> Result<i64, CrawlerError> {
        self.connection.execute("INSERT INTO crawl_run DEFAULT VALUES", [])?;

        Ok(self.connection.last_insert_rowid())
    }

    /// Marks a crawl run as finished.
    ///
    /// # Errors
    /// - Returns an error if the run cannot be updated.
    pub fn finish_run(&self, run_id: i64) -> Result<(), CrawlerError> {
        self.connection.execute(
            "UPDATE crawl_run SET finished_at = CURRENT_TIMESTAMP WHERE id = ?1",
            [run_id],
        )?;

        Ok(())
    }

    /// Verifies whether a given repository has already been visited.
    ///
    /// # Errors
    /// - Returns an error when failing to work with database.
    pub fn repository_is_crawled(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Result<bool, CrawlerError> {
        self.should_skip_repository(provider, external_id, RecrawlPolicy::Anytime)
    }

    /// Returns whether a recorded visit should suppress discovery.
    ///
    /// # Errors
    /// Returns an error if the repository lookup fails.
    pub(crate) fn should_skip_repository(
        &self,
        provider: &str,
        external_id: &str,
        policy: RecrawlPolicy,
    ) -> Result<bool, CrawlerError> {
        let days = match policy {
            RecrawlPolicy::Anytime => None,
            RecrawlPolicy::Days(days) => Some(days),
        };
        let skip = self.connection.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM repository
                 WHERE provider = ?1 AND external_id = ?2
                   AND last_crawled_at IS NOT NULL
                   AND (?3 IS NULL OR
                        unixepoch('now') - unixepoch(last_crawled_at) < ?3 * 86400)
             )",
            params![provider, external_id, days],
            |row| row.get(0),
        )?;
        Ok(skip)
    }

    /// Saves repository crawl results to the database.
    ///
    /// # Errors
    /// - Returns an error if a database operation fails.
    pub fn save_repository(
        &mut self,
        run_id: i64,
        provider: &str,
        result: &RepositoryResult,
        requested: &[ContentType],
    ) -> Result<(), CrawlerError> {
        let tx = self.connection.transaction()?;

        let repository_id = insert_and_return_repository_id(
            &tx,
            provider,
            &result.repository.id,
            &result.repository.url,
        )?;

        for artifact in &result.artifacts {
            save_artifact(&tx, repository_id, artifact, requested)?;
        }

        for failure in &result.failures {
            insert_failure(&tx, repository_id, None, failure)?;
        }

        tx.execute(
            "
            UPDATE repository
            SET last_crawled_at = CURRENT_TIMESTAMP
            WHERE id = ?1
            ",
            [repository_id],
        )?;

        // Count this repository in the current crawl run.
        tx.execute(
            "
        UPDATE crawl_run
        SET datasets_crawled = datasets_crawled + 1
        WHERE id = ?1
        ",
            [run_id],
        )?;

        tx.commit()?;

        Ok(())
    }
}

/// Saves an artifact and its classification results.
///
/// # Errors
/// - Returns an error if a database operation fails.
fn save_artifact(
    tx: &Transaction<'_>,
    repository_id: i64,
    artifact: &ArtifactResult,
    requested: &[ContentType],
) -> Result<(), CrawlerError> {
    let artifact_id = insert_and_return_artifact_id(
        tx,
        repository_id,
        &artifact.path,
        &artifact.format.to_string(),
        artifact.size_bytes,
    )?;

    if let Some(failure) = &artifact.failure {
        return insert_failure(tx, repository_id, Some(artifact_id), failure);
    }

    for content_type in requested {
        tx.execute(
            "DELETE FROM classification
         WHERE artifact_id = ?1 AND content_type = ?2",
            params![artifact_id, content_type.to_string()],
        )?;
    }

    for classification in artifact.classifications.iter().filter(|classification| {
        classification.valid() > 0 && requested.contains(&classification.content_type())
    }) {
        tx.execute(
            "
            INSERT INTO classification
                (artifact_id, content_type, location, inspected, valid)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ",
            params![
                artifact_id,
                classification.content_type().to_string(),
                classification.location(),
                i64::try_from(classification.inspected())?,
                i64::try_from(classification.valid())?,
            ],
        )?;
    }

    Ok(())
}

/// Records a repository-level or artifact-level failure.
///
/// # Errors
/// - Returns an error if the insertion fails.
fn insert_failure(
    tx: &Transaction<'_>,
    repository_id: i64,
    artifact_id: Option<i64>,
    failure: &Failure,
) -> Result<(), CrawlerError> {
    tx.execute(
        "
        INSERT INTO failure
            (repository_id, artifact_id, stage, message)
        VALUES (?1, ?2, ?3, ?4)
        ",
        params![repository_id, artifact_id, failure.stage.to_string(), &failure.message,],
    )?;

    Ok(())
}

/// Creates and retrieves the repository's ID
///
/// # Errors
/// - Returns a [`CrawlerError`] if insertion fails.
fn insert_and_return_repository_id(
    tx: &Transaction<'_>,
    provider: &str,
    repo_id: &str,
    url: &str,
) -> Result<i64, CrawlerError> {
    let repository_id: i64 = tx.query_row(
        "
        INSERT INTO repository (provider, external_id, url)
        VALUES (?1, ?2, ?3)
        ON CONFLICT (provider, external_id)
        DO UPDATE SET url = excluded.url
        RETURNING id
        ",
        params![provider, &repo_id, &url],
        |row| row.get(0),
    )?;
    Ok(repository_id)
}

/// Creates and retrieves the artifact's ID
///
/// # Errors
/// - Returns [`CrawlerError`] if insertion fails.
fn insert_and_return_artifact_id(
    tx: &Transaction<'_>,
    repo_id: i64,
    path: &str,
    format: &str,
    size_bytes: u64,
) -> Result<i64, CrawlerError> {
    let artifact_id: i64 = tx.query_row(
        "
            INSERT INTO artifact (repository_id, path, format, size_bytes)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT (repository_id, path)
            DO UPDATE SET
                format = excluded.format,
                size_bytes = excluded.size_bytes
            RETURNING id
            ",
        params![repo_id, path, format, i64::try_from(size_bytes)?,],
        |row| row.get(0),
    )?;
    Ok(artifact_id)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use datasets_core::{Classification, ContentType};

    use super::*;
    use crate::{
        repository::{RepositoryStop, RepositorySummary, Stage},
        source::FileFormat,
    };

    /// Creates a repository result for database testing.
    fn repository_result() -> RepositoryResult {
        RepositoryResult {
            repository: RepositorySummary {
                id: "123".to_owned(),
                url: "https://example.com/123".to_owned(),
            },
            artifacts: vec![ArtifactResult {
                path: "compounds.csv".to_owned(),
                format: FileFormat::Csv,
                size_bytes: 100,
                classifications: vec![Classification::new(ContentType::Smiles, "smiles", 10, 8)],
                failure: None,
            }],
            failures: Vec::new(),
            stop: RepositoryStop::Exhausted,
        }
    }

    #[test]
    fn recrawl_checks_age_and_provider() -> Result<(), CrawlerError> {
        use RecrawlPolicy::{Anytime, Days};

        let db = Database::open_database(":memory:")?;
        let skip = |policy| db.should_skip_repository("test", "123", policy);
        assert!(!skip(Anytime)?, "new repository");
        db.connection.execute(
            "INSERT INTO repository (provider, external_id, url) VALUES ('test', '123', 'url')",
            [],
        )?;
        assert!(!skip(Anytime)?, "no completed crawl");

        for (age, expected) in [(0, true), (29, true), (30, false), (31, false)] {
            db.connection.execute(
                "UPDATE repository SET last_crawled_at = datetime('now', ?1)",
                [format!("-{age} days")],
            )?;
            assert_eq!(skip(Days(30))?, expected, "age {age}");
            assert!(skip(Anytime)?, "previously crawled");
            assert!(!skip(Days(0))?, "zero days permits another run");
        }
        assert!(!db.should_skip_repository("other", "123", Anytime)?, "different provider");
        Ok(())
    }

    #[test]
    fn saves_completed_repository() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;

        database.save_repository(run_id, "test", &repository_result(), &[ContentType::Smiles])?;

        assert!(database.repository_is_crawled("test", "123")?);
        assert!(!database.repository_is_crawled("other", "123")?);

        let format: String =
            database.connection.query_row("SELECT format FROM artifact", [], |row| row.get(0))?;

        assert_eq!(format, "csv");

        Ok(())
    }

    #[test]
    fn recrawl_preserves_unrequested_and_previous_successful_evidence() -> Result<(), CrawlerError>
    {
        use ContentType::{MolecularFormula, Smiles};

        let mut database = Database::open_database(":memory:")?;
        let mut result = repository_result();
        result.artifacts[0].classifications.push(Classification::new(
            MolecularFormula,
            "formula",
            10,
            7,
        ));

        let first = database.start_run()?;
        database.save_repository(first, "test", &result, &[Smiles, MolecularFormula])?;
        database.finish_run(first)?;

        result.artifacts[0].failure =
            Some(Failure { stage: Stage::OpenArtifact, message: "offline".to_owned() });
        result.artifacts[0].classifications.clear();
        let retry = database.start_run()?;
        database.save_repository(retry, "test", &result, &[Smiles])?;
        database.finish_run(retry)?;

        let total: i64 =
            database
                .connection
                .query_row("SELECT SUM(valid) FROM classification", [], |row| row.get(0))?;
        assert_eq!(total, 15);

        result.artifacts[0].failure = None;
        let last = database.start_run()?;
        database.save_repository(last, "test", &result, &[Smiles])?;
        database.finish_run(last)?;
        let remaining: (i64, i64) = database.connection.query_row(
            "SELECT COUNT(*), SUM(valid) FROM classification",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(remaining, (1, 7));
        Ok(())
    }

    #[test]
    fn failed_repository_attempt_is_marked_crawled_and_failure_is_recorded()
    -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;
        let mut result = repository_result();

        result.artifacts[0].failure =
            Some(Failure { stage: Stage::OpenArtifact, message: "simulated failure".to_owned() });

        database.save_repository(run_id, "test", &result, &[ContentType::Smiles])?;

        assert!(database.repository_is_crawled("test", "123")?);

        let failures: i64 =
            database.connection.query_row("SELECT COUNT(*) FROM failure", [], |row| row.get(0))?;

        assert_eq!(failures, 1);

        Ok(())
    }

    #[test]
    fn adaptive_and_listing_stops_mark_repository_crawled() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;
        let mut result = repository_result();

        for stop in [
            RepositoryStop::NoEligibleFormats,
            RepositoryStop::LowContentYield,
            RepositoryStop::ListingFailed,
        ] {
            result.stop = stop;

            if stop == RepositoryStop::ListingFailed {
                result.failures.push(Failure {
                    stage: Stage::ListArtifacts,
                    message: "simulated listing failure".to_owned(),
                });
            }

            database.save_repository(run_id, "test", &result, &[ContentType::Smiles])?;

            assert!(
                database.repository_is_crawled("test", "123")?,
                "repository should be marked crawled after {stop:?}"
            );
        }

        let failures: i64 =
            database.connection.query_row("SELECT COUNT(*) FROM failure", [], |row| row.get(0))?;

        assert_eq!(failures, 1);

        Ok(())
    }

    #[test]
    fn repeated_save_replaces_classification_evidence() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;
        let mut result = repository_result();

        database.save_repository(run_id, "test", &result, &[ContentType::Smiles])?;

        result.artifacts[0].classifications =
            vec![Classification::new(ContentType::Smiles, "smiles", 20, 15)];

        database.save_repository(run_id, "test", &result, &[ContentType::Smiles])?;

        let (count, valid): (i64, i64) = database.connection.query_row(
            "SELECT COUNT(*), SUM(valid) FROM classification",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        assert_eq!(count, 1);
        assert_eq!(valid, 15);

        Ok(())
    }

    #[test]
    fn does_not_store_zero_valid_classifications() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;
        let mut result = repository_result();

        result.artifacts[0].classifications.push(Classification::new(
            ContentType::Smiles,
            "description",
            10,
            0,
        ));

        database.save_repository(run_id, "test", &result, &[ContentType::Smiles])?;

        let count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM classification", [], |row| row.get(0))?;

        assert_eq!(count, 1);

        Ok(())
    }

    #[test]
    fn failed_transaction_rolls_back_repository() -> Result<(), CrawlerError> {
        let mut database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;
        let mut result = repository_result();

        let mut invalid_artifact = result.artifacts[0].clone();

        invalid_artifact.path = "invalid.csv".to_owned();
        invalid_artifact.size_bytes = u64::MAX;

        result.artifacts.push(invalid_artifact);

        assert!(
            database.save_repository(run_id, "test", &result, &[ContentType::Smiles]).is_err(),
            "an unrepresentable SQLite integer should cause an error"
        );

        let count: i64 =
            database
                .connection
                .query_row("SELECT COUNT(*) FROM repository", [], |row| row.get(0))?;

        assert_eq!(count, 0);

        Ok(())
    }

    #[test]
    fn records_crawl_run_completion() -> Result<(), CrawlerError> {
        let database = Database::open_database(":memory:")?;
        let run_id = database.start_run()?;

        database.finish_run(run_id)?;

        let finished: bool = database.connection.query_row(
            "SELECT finished_at IS NOT NULL FROM crawl_run WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )?;

        assert!(finished);

        Ok(())
    }
}
