//! Policies and abstraction layer for working with a Repository.

use std::fmt;

use super::artifact::ArtifactResult;

/// Metadata describing repository discovered.
#[derive(Debug, Clone)]
pub struct RepositorySummary {
    /// Stable identifier assigned by source
    pub id: String,
    /// URL of the dataset location
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Reason that crawling a specific repository has ceased
pub enum RepositoryStop {
    /// All artifacts have been perused
    Exhausted,
    /// No artifact formats were relevant to the required artifact format type
    NoEligibleFormats,
    /// The number of relevant artifacts with matching content were low
    LowContentYield,
    /// Failed to resolve the repository artifact listings
    ListingFailed,
}

/// Cumulative assessment of a repository.
#[derive(Debug, Default)]
pub struct RepositoryAssessment {
    /// Number of artifacts encountered.
    pub artifacts_seen: u32,
    /// Number of artifacts with eligible formats.
    pub artifacts_eligible: u32,
    /// Number of successfully inspected artifacts.
    pub artifacts_inspected: u32,
    /// Number of inspected artifacts containing target content.
    pub artifacts_matched: u32,
}

impl RepositoryAssessment {
    /// Counts only successful inspections and their matches.
    pub(crate) fn observe(&mut self, artifact: &ArtifactResult) {
        if artifact.failure.is_some() {
            return;
        }

        self.artifacts_inspected += 1;

        if artifact.classifications.iter().any(|c| c.valid() > 0) {
            self.artifacts_matched += 1;
        }
    }
    /// Evaluates whether repository inspection should terminate.
    #[must_use]
    pub fn assess(&self, policy: &RepositoryPolicy) -> Option<RepositoryStop> {
        if self.artifacts_seen >= policy.min_artifacts_seen && self.artifacts_eligible == 0 {
            return Some(RepositoryStop::NoEligibleFormats);
        }

        if self.artifacts_inspected > 0
            && self.artifacts_inspected >= policy.min_artifacts_inspected
        {
            let ratio = f64::from(self.artifacts_matched) / f64::from(self.artifacts_inspected);

            if ratio < policy.min_match_ratio {
                return Some(RepositoryStop::LowContentYield);
            }
        }

        None
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ListArtifacts => write!(f, "list artifacts"),
            Self::OpenArtifact => write!(f, "open artifact"),
            Self::ClassifyArtifact => write!(f, "classify artifact"),
        }
    }
}

/// Results collected while inspecting one repository.
#[derive(Debug, Clone)]
pub struct RepositoryResult {
    /// Repository metadata.
    pub repository: RepositorySummary,
    /// Inspected artifacts.
    pub artifacts: Vec<ArtifactResult>,
    /// Repository-level failures.
    pub failures: Vec<Failure>,
    /// Reason inspection terminated.
    pub stop: RepositoryStop,
}

/// Enum for representing the stage of a Crawl.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Artifacts are being listed from the data source
    ListArtifacts,
    /// An artifact is being opened and streamed
    OpenArtifact,
    /// Classification of an artifact is occurring
    ClassifyArtifact,
}

/// A repository- or artifact-level failure.
#[derive(Debug, Clone)]
pub struct Failure {
    /// Operation that failed.
    pub stage: Stage,
    /// Error description.
    pub message: String,
}

/// Controls when discovery can revisit a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecrawlPolicy {
    /// Skip any repository with a recorded crawl.
    Anytime,
    /// Revisit after this many full days.
    Days(u32),
}

impl std::str::FromStr for RecrawlPolicy {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("anytime") {
            return Ok(Self::Anytime);
        }
        value.parse().map(Self::Days).map_err(|_| "expected non-negative days or 'anytime'")
    }
}

/// Policy governing early repository termination.
#[derive(Debug, Clone)]
pub struct RepositoryPolicy {
    /// Minimum artifacts encountered before format assessment.
    pub min_artifacts_seen: u32,
    /// Minimum successful inspections before content assessment.
    pub min_artifacts_inspected: u32,
    /// Minimum acceptable proportion of matching artifacts.
    pub min_match_ratio: f64,
}

impl Default for RepositoryPolicy {
    fn default() -> Self {
        Self { min_artifacts_seen: 100, min_artifacts_inspected: 20, min_match_ratio: 0.05 }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_panics_doc)]

    use super::*;

    /// Repository policy used for boundary testing.
    const POLICY: RepositoryPolicy = RepositoryPolicy {
        min_artifacts_seen: 100,
        min_artifacts_inspected: 20,
        min_match_ratio: 0.05,
    };

    #[test]
    fn default_policy_matches_documented_thresholds() {
        let policy = RepositoryPolicy::default();
        assert_eq!(policy.min_artifacts_seen, POLICY.min_artifacts_seen);
        assert_eq!(policy.min_artifacts_inspected, POLICY.min_artifacts_inspected);
        assert_eq!(policy.min_match_ratio.to_bits(), POLICY.min_match_ratio.to_bits());
    }

    #[test]
    fn continues_before_format_threshold() {
        let assessment = RepositoryAssessment {
            artifacts_seen: POLICY.min_artifacts_seen - 1,
            ..Default::default()
        };

        assert_eq!(assessment.assess(&POLICY), None);
    }

    #[test]
    fn stops_when_no_formats_are_eligible() {
        let assessment = RepositoryAssessment {
            artifacts_seen: POLICY.min_artifacts_seen,
            ..Default::default()
        };

        assert_eq!(assessment.assess(&POLICY), Some(RepositoryStop::NoEligibleFormats));
    }

    #[test]
    fn continues_before_content_threshold() {
        let inspected = POLICY.min_artifacts_inspected - 1;

        let assessment = RepositoryAssessment {
            artifacts_seen: inspected,
            artifacts_eligible: inspected,
            artifacts_inspected: inspected,
            artifacts_matched: 0,
        };

        assert_eq!(assessment.assess(&POLICY), None);
    }

    #[test]
    fn stops_on_low_content_yield() {
        let assessment = RepositoryAssessment {
            artifacts_seen: 20,
            artifacts_eligible: 20,
            artifacts_inspected: 20,
            artifacts_matched: 0,
        };

        assert_eq!(assessment.assess(&POLICY), Some(RepositoryStop::LowContentYield));
    }

    #[test]
    fn continues_at_exact_match_threshold() {
        let assessment = RepositoryAssessment {
            artifacts_seen: 20,
            artifacts_eligible: 20,
            artifacts_inspected: 20,
            artifacts_matched: 1,
        };

        assert_eq!(assessment.assess(&POLICY), None);
    }

    #[test]
    fn failed_inspections_do_not_trigger_content_threshold() {
        let assessment = RepositoryAssessment {
            artifacts_seen: 100,
            artifacts_eligible: 100,
            artifacts_inspected: 0,
            artifacts_matched: 0,
        };

        assert_eq!(assessment.assess(&POLICY), None);
    }

    #[test]
    fn displays_failure_stages() {
        assert_eq!(Stage::ListArtifacts.to_string(), "list artifacts");
        assert_eq!(Stage::OpenArtifact.to_string(), "open artifact");
        assert_eq!(Stage::ClassifyArtifact.to_string(), "classify artifact");
    }

    #[test]
    fn partial_evidence_never_inflates_the_match_ratio() {
        use datasets_core::{Classification, ContentType};

        let mut assessment = RepositoryAssessment::default();

        let mut artifact = ArtifactResult {
            path: "partial.json".to_owned(),
            format: crate::FileFormat::Json,
            size_bytes: 42,
            classifications: vec![Classification::new(ContentType::Smiles, "$.smiles", 1, 1)],
            failure: Some(Failure {
                stage: Stage::ClassifyArtifact,
                message: "truncated input".to_owned(),
            }),
        };

        // A failed inspection contains valid partial evidence.
        assessment.observe(&artifact);

        assert_eq!(assessment.artifacts_inspected, 0);
        assert_eq!(assessment.artifacts_matched, 0);

        // A successful inspection of the same content.
        let failure = artifact.failure.take();

        assessment.observe(&artifact);

        assert_eq!(assessment.artifacts_inspected, 1);
        assert_eq!(assessment.artifacts_matched, 1);

        // Another failed inspection must not inflate the ratio.
        artifact.failure = failure;

        assessment.observe(&artifact);

        assert_eq!(assessment.artifacts_inspected, 1);
        assert_eq!(assessment.artifacts_matched, 1);

        assert!(
            assessment.artifacts_matched <= assessment.artifacts_inspected,
            "failed inspections must never push the match ratio above 100%"
        );
    }
}
