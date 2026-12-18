use clap::{Parser, ValueEnum};
use crawler::{FileFormat, RecrawlPolicy};
use datasets_core::ContentType;

/// CLI configuration for the dataset crawler.
#[derive(Debug, Parser)]
#[command(
    name = "dataset-crawler",
    version,
    about = "Discover and classify scientific datasets on public repositories",
    arg_required_else_help = true
)]
pub struct Args {
    /// Use the built-in configuration for unspecified arguments.
    #[arg(long)]
    default: bool,

    /// Dataset source to search.
    #[arg(long, value_enum, required_unless_present = "default", env = "DATASETS_CRAWLER_SOURCE")]
    source: Option<SourceArg>,

    /// Scientific content types to seek, comma separated.
    #[arg(
        long,
        value_delimiter = ',',
        required_unless_present = "default",
        env = "DATASETS_CRAWLER_CONTENT_TYPES"
    )]
    content_types: Vec<ContentType>,

    /// Physical file formats to inspect, comma separated.
    #[arg(long, value_delimiter = ',', env = "DATASETS_CRAWLER_FORMATS")]
    formats: Vec<FileFormat>,

    /// Maximum number of unique repositories to inspect.
    #[arg(long, env = "DATASETS_CRAWLER_MAX_REPOSITORIES")]
    max_repositories: Option<usize>,

    /// Days before revisiting a repository, or "anytime" to skip all prior
    /// crawls.
    #[arg(long, default_value = "30")]
    recrawl: RecrawlPolicy,

    /// Inspect a specific repo instead of discovering repos
    #[arg(long, requires = "source")]
    repo: Option<String>,
}

/// Fully resolved CLI configuration.
pub struct ResolvedArgs {
    /// Selected dataset source.
    pub source: SourceArg,
    /// Scientific content types to classify.
    pub content_types: Vec<ContentType>,
    /// Optional file-format restrictions.
    pub formats: Option<Vec<FileFormat>>,
    /// Maximum number of repositories to inspect.
    pub max_repositories: Option<usize>,
    /// Recrawl rule for discovered repositories.
    pub recrawl: RecrawlPolicy,
    /// Optional repository to inspect
    pub repo: Option<String>,
}

impl Args {
    /// Parses and resolves crawler configuration.
    #[must_use]
    pub(super) fn parse_args() -> ResolvedArgs {
        Self::parse().resolve()
    }

    /// Resolves explicitly supplied arguments and optional defaults.
    fn resolve(self) -> ResolvedArgs {
        let source = self.source.unwrap_or(SourceArg::HuggingFace);

        let content_types = if self.content_types.is_empty() {
            ContentType::all_types()
        } else {
            self.content_types
        };

        let formats = if self.formats.is_empty() { None } else { Some(self.formats) };

        ResolvedArgs {
            source,
            content_types,
            formats,
            max_repositories: self.max_repositories,
            recrawl: self.recrawl,
            repo: self.repo,
        }
    }
}

/// Dataset source selected by the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SourceArg {
    /// Hugging Face Hub.
    #[value(name = "hf")]
    HuggingFace,
    /// Zenodo Open Science data hosting platform
    #[value(name = "zenodo")]
    Zenodo,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_panics_doc)]
    #![allow(clippy::expect_used)]
    use clap::Parser;
    use crawler::FileFormat;
    use datasets_core::ContentType;

    use super::{Args, SourceArg};

    #[test]
    fn resolves_default_configuration() {
        let args = Args::try_parse_from(["dataset-crawler", "--default"])
            .expect("default arguments should parse");

        let resolved = args.resolve();

        assert_eq!(resolved.source, SourceArg::HuggingFace);
        assert_eq!(
            resolved.content_types,
            vec![ContentType::Smiles, ContentType::MolecularFormula]
        );
        assert_eq!(resolved.formats, None);
        assert_eq!(resolved.max_repositories, None);
    }

    #[test]
    fn recrawl_parses_days_and_anytime() {
        use crawler::RecrawlPolicy;

        let args = Args::try_parse_from(["dataset-crawler", "--default"]).expect("valid defaults");
        assert_eq!(args.resolve().recrawl, RecrawlPolicy::Days(30));

        for (value, expected) in [
            ("7", RecrawlPolicy::Days(7)),
            ("0", RecrawlPolicy::Days(0)),
            ("anytime", RecrawlPolicy::Anytime),
        ] {
            let args = Args::try_parse_from(["dataset-crawler", "--default", "--recrawl", value])
                .expect("valid recrawl policy");
            assert_eq!(args.resolve().recrawl, expected);
        }

        for bad in ["--recrawl=-1", "--recrawl=later", "--recrawl=1.5"] {
            assert!(
                Args::try_parse_from(["dataset-crawler", "--default", bad]).is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn resolves_explicit_configuration() {
        let args = Args::try_parse_from([
            "dataset-crawler",
            "--source",
            "zenodo",
            "--content-types",
            "smiles,molecular-formula",
            "--formats",
            "csv,json",
            "--max-repositories",
            "12",
        ])
        .expect("explicit arguments should parse");

        let resolved = args.resolve();

        assert_eq!(resolved.source, SourceArg::Zenodo);
        assert_eq!(
            resolved.content_types,
            vec![ContentType::Smiles, ContentType::MolecularFormula]
        );
        assert_eq!(resolved.formats, Some(vec![FileFormat::Csv, FileFormat::Json]));
        assert_eq!(resolved.max_repositories, Some(12));
    }

    #[test]
    fn rejects_invalid_arguments() {
        assert!(
            Args::try_parse_from(["dataset-crawler", "--default", "--formats", "not-a-format",])
                .is_err()
        );

        assert!(
            Args::try_parse_from([
                "dataset-crawler",
                "--default",
                "--content-types",
                "not-a-content-type",
            ])
            .is_err()
        );
    }

    #[test]
    fn accepts_parquet_format() {
        let args = Args::try_parse_from(["dataset-crawler", "--default", "--formats", "parquet"])
            .expect("Parquet should be a supported format");

        assert_eq!(args.resolve().formats, Some(vec![FileFormat::Parquet]));
    }

    #[test]
    fn accepts_parquet_with_other_formats() {
        let args =
            Args::try_parse_from(["dataset-crawler", "--default", "--formats", "csv,json,parquet"])
                .expect("multiple supported formats should parse");

        assert_eq!(
            args.resolve().formats,
            Some(vec![FileFormat::Csv, FileFormat::Json, FileFormat::Parquet,])
        );
    }

    #[test]
    fn repository_requires_explicit_source() {
        assert!(Args::try_parse_from(["dataset-crawler", "--default", "--repo", "123",]).is_err());
    }

    #[test]
    fn repository_accepts_explicit_source() {
        let args = Args::try_parse_from([
            "dataset-crawler",
            "--default",
            "--source",
            "zenodo",
            "--repo",
            "123",
        ])
        .expect("explicit source should satisfy repository requirement");

        let resolved = args.resolve();

        assert_eq!(resolved.source, SourceArg::Zenodo);
        assert_eq!(resolved.repo.as_deref(), Some("123"));
    }
}
