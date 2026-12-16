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

/// Policy governing early repository termination.
#[derive(Debug, Default, Clone)]
pub struct RepositoryPolicy {
    /// Minimum artifacts encountered before format assessment.
    pub min_artifacts_seen: u32,
    /// Minimum successful inspections before content assessment.
    pub min_artifacts_inspected: u32,
    /// Minimum acceptable proportion of matching artifacts.
    pub min_match_ratio: f64,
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
}
