use super::{Classification, error::CoreError, labeler::Labeler};

/// Reason the artifact's inspection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactStopReason {
    /// Entire artifact was successfully read.
    EndOfInput,
    /// Reading or parsing failed after some evidence was collected.
    Error(String),
    /// The desired content type was not readily identified.
    LowContentYield,
}

/// Evidence collected while visiting one artifact.
#[derive(Debug)]
pub struct Visit {
    /// Evidence collected per content type and location.
    pub classifications: Vec<Classification>,
    /// Number of records inspected.
    pub records: usize,
    /// Reason the visitor stopped.
    pub stop: ArtifactStopReason,
}

/// Visits structured dataset content and produces classification evidence.
#[allow(async_fn_in_trait)]
pub trait Visitor<I> {
    /// Inspects structured dataset content.
    ///
    /// # Parameters
    /// - `reader`: Input containing the dataset content.
    /// - `labelers`: Scientific labelers used to evaluate the content.
    ///
    /// # Errors
    /// - Returns an error if nothing could be inspected. A failure after some
    ///   evidence was collected is reported through [`Visit::stop`] instead.
    async fn visit(input: I, labelers: &[&dyn Labeler]) -> Result<Visit, CoreError>;
}

/// Minimum number of values inspected before assessing suitability.
pub const MIN_INSPECTED_VALUES: usize = 1000;

/// Minimum number of valid values required at a location.
pub const MIN_VALID_VALUES: usize = 5;
