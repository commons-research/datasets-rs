#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Classification, ContentType, error::CoreError, labeler::Labeler};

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

/// Evidence collected for one location and content type.
#[derive(Debug, Default, Clone, Copy)]
struct EvidenceStats {
    /// Number of evaluated values.
    inspected: usize,
    /// Number of accepted values.
    valid: usize,
}

impl EvidenceStats {
    /// Records one validation result.
    fn observe(&mut self, valid: bool) {
        self.inspected += 1;
        self.valid += usize::from(valid);
    }

    /// Whether sufficient positive evidence was collected.
    const fn sufficient(self) -> bool {
        self.valid >= MIN_VALID_VALUES
    }
}

/// Evidence for one field in the labeler
#[derive(Clone)]
pub struct FieldEvidence {
    /// One counter per requested labeler
    stats: Vec<EvidenceStats>,
}

impl FieldEvidence {
    /// Creates an empty field with one slot per labeler.
    pub(crate) fn new(labeler_count: usize) -> Self {
        Self { stats: vec![EvidenceStats::default(); labeler_count] }
    }

    /// Evaluates one nonempty value with the supplied labelers
    pub(crate) fn observe<'a>(
        &mut self,
        value: &str,
        labelers: impl IntoIterator<Item = &'a dyn Labeler>,
    ) {
        for (stats, labeler) in self.stats.iter_mut().zip(labelers) {
            stats.observe(labeler.is_valid(value));
        }
    }

    /// Returns whether there is a labeler with sufficient evidence
    pub(crate) fn sufficient(&self) -> bool {
        self.stats.iter().any(|stats| stats.sufficient())
    }

    /// Emits classifications in content type order, then field order.
    pub(crate) fn classifications<'a, F>(
        kinds: impl ExactSizeIterator<Item = ContentType>,
        fields: F,
    ) -> Vec<Classification>
    where
        F: IntoIterator<Item = (&'a String, &'a Self)>,
        F::IntoIter: ExactSizeIterator + Clone,
    {
        let fields = fields.into_iter();
        let mut result = Vec::with_capacity(kinds.len() * fields.len());

        for (index, kind) in kinds.enumerate() {
            for (name, field) in fields.clone() {
                let stats = field.stats[index];

                result.push(Classification::new(kind, name.clone(), stats.inspected, stats.valid));
            }
        }

        result
    }
}

/// Test labeler that counts calls and accepts one exact value.
#[cfg(test)]
pub struct CountingLabeler {
    /// Content type reported by the labeler.
    content_type: ContentType,
    /// Value accepted by the labeler.
    accepted_value: &'static str,
    /// Number of values passed to the labeler.
    calls: AtomicUsize,
}

#[cfg(test)]
impl CountingLabeler {
    /// Creates a labeler with a fresh counter.
    pub(crate) const fn new(content_type: ContentType, accepted_value: &'static str) -> Self {
        Self { content_type, accepted_value, calls: AtomicUsize::new(0) }
    }

    /// Returns the number of values checked by this labeler.
    #[must_use]
    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
impl Labeler for CountingLabeler {
    fn content_type(&self) -> ContentType {
        self.content_type
    }

    fn is_valid(&self, value: &str) -> bool {
        self.calls.fetch_add(1, Ordering::Relaxed);
        value == self.accepted_value
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_panics_doc)]

    use super::{CountingLabeler, EvidenceStats, FieldEvidence, MIN_VALID_VALUES};
    use crate::{
        Classification,
        ContentType::{MolecularFormula, Smiles},
        Labeler,
    };

    #[test]
    fn field_evidence_keeps_labelers_independent() {
        let first = CountingLabeler::new(Smiles, "a");
        let second = CountingLabeler::new(MolecularFormula, "b");

        let labelers: [&dyn Labeler; 2] = [&first, &second];
        let mut field = FieldEvidence::new(labelers.len());

        for _ in 1..MIN_VALID_VALUES {
            field.observe("a", labelers);
        }

        field.observe("b", labelers);

        assert!(!field.sufficient(), "different labelers must not pool their matches");

        field.observe("a", labelers);

        assert!(field.sufficient(), "one labeler has enough evidence");

        let names = ["compound".to_owned(), "empty".to_owned()];
        let fields = [field, FieldEvidence::new(2)];

        let results = FieldEvidence::classifications(
            [Smiles, MolecularFormula].into_iter(),
            names.iter().zip(&fields),
        );

        assert_eq!(
            results,
            vec![
                Classification::new(Smiles, "compound", MIN_VALID_VALUES + 1, MIN_VALID_VALUES),
                Classification::new(Smiles, "empty", 0, 0),
                Classification::new(MolecularFormula, "compound", MIN_VALID_VALUES + 1, 1),
                Classification::new(MolecularFormula, "empty", 0, 0),
            ]
        );
    }

    #[test]
    fn evidence_reaches_the_threshold_on_the_fifth_valid_value() {
        let mut stats = EvidenceStats::default();
        stats.observe(false);
        for _ in 1..MIN_VALID_VALUES {
            stats.observe(true);
        }
        assert!(!stats.sufficient(), "one more valid value is required");
        stats.observe(true);
        assert!(stats.sufficient(), "the threshold itself qualifies");
        assert_eq!(stats.inspected, MIN_VALID_VALUES + 1);
        assert_eq!(stats.valid, MIN_VALID_VALUES);
    }
}
