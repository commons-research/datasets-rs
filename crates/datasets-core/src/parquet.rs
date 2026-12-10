use std::collections::BTreeMap;

use arrow_array::{Array, LargeStringArray, RecordBatch, StringArray, StringViewArray};

use super::{
    Classification, ContentType,
    labeler::Labeler,
    visitor::{ArtifactStopReason, Visit},
};
use crate::visitor::{MIN_INSPECTED_VALUES, MIN_VALID_VALUES};

/// Visits Arrow record batches produced from Parquet artifacts.
pub struct ParquetVisitor {
    /// Scientific content labelers being applied.
    labelers: Vec<&'static dyn Labeler>,
    /// Evidence collected by column and content type.
    evidence: BTreeMap<String, Vec<ColumnStats>>,
    /// Number of records processed.
    records: usize,
    /// Total number of non-empty values inspected.
    inspected_values: usize,
    /// Valid values found for each labeler.
    valid_values: Vec<usize>,
    /// Reason inspection stopped, if stopped early.
    stop: Option<ArtifactStopReason>,
}

impl ParquetVisitor {
    /// Creates a visitor for the requested scientific content types.
    #[must_use]
    pub fn new(content_types: &[ContentType]) -> Self {
        let labelers: Vec<&'static dyn Labeler> =
            content_types.iter().map(ContentType::labeler).collect();

        Self {
            valid_values: vec![0; labelers.len()],
            labelers,
            evidence: BTreeMap::new(),
            records: 0,
            inspected_values: 0,
            stop: None,
        }
    }

    /// Inspects one Arrow record batch.
    ///
    /// Returns `true` when the visitor has reached an early-stop condition.
    pub fn visit_batch(&mut self, batch: &RecordBatch) -> bool {
        if self.stop.is_some() {
            return true;
        }

        self.records += batch.num_rows();

        for (field, column) in batch.schema().fields().iter().zip(batch.columns()) {
            if self.stop.is_some() {
                break;
            }

            if let Some(values) = column.as_any().downcast_ref::<StringArray>() {
                self.inspect_values(field.name(), values.iter());
            } else if let Some(values) = column.as_any().downcast_ref::<LargeStringArray>() {
                self.inspect_values(field.name(), values.iter());
            } else if let Some(values) = column.as_any().downcast_ref::<StringViewArray>() {
                self.inspect_values(field.name(), values.iter());
            }
        }

        self.stop.is_some()
    }

    /// Inspects string values belonging to one column.
    fn inspect_values<'a>(&mut self, name: &str, values: impl Iterator<Item = Option<&'a str>>) {
        let labelers = &self.labelers;
        let valid_values = &mut self.valid_values;
        let inspected_values = &mut self.inspected_values;
        let stop = &mut self.stop;

        let stats = self
            .evidence
            .entry(name.to_owned())
            .or_insert_with(|| vec![ColumnStats::default(); labelers.len()]);

        for value in values.flatten() {
            let value = value.trim();

            if value.is_empty() {
                continue;
            }

            *inspected_values += 1;

            for (index, (labeler, column_stats)) in
                labelers.iter().zip(stats.iter_mut()).enumerate()
            {
                column_stats.inspected += 1;

                if labeler.is_valid(value) {
                    column_stats.valid += 1;
                    valid_values[index] += 1;
                }
            }

            if *inspected_values == MIN_INSPECTED_VALUES
                && !valid_values.is_empty()
                && valid_values.iter().all(|count| *count < MIN_VALID_VALUES)
            {
                *stop = Some(ArtifactStopReason::LowContentYield);
                break;
            }
        }
    }

    /// Finalizes the visit and returns its classification evidence.
    #[must_use]
    pub fn finish(self) -> Visit {
        let mut classifications = Vec::with_capacity(self.labelers.len() * self.evidence.len());

        for (labeler_index, labeler) in self.labelers.iter().enumerate() {
            for (location, stats) in &self.evidence {
                if let Some(stats) = stats.get(labeler_index) {
                    classifications.push(Classification::new(
                        labeler.content_type(),
                        location.clone(),
                        stats.inspected,
                        stats.valid,
                    ));
                }
            }
        }

        Visit {
            classifications,
            records: self.records,
            stop: self.stop.unwrap_or(ArtifactStopReason::EndOfInput),
        }
    }
}

/// Statistics collected for one column and labeler.
#[derive(Debug, Default, Clone, Copy)]
struct ColumnStats {
    /// Number of values inspected.
    inspected: usize,
    /// Number of valid values found.
    valid: usize,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use std::sync::Arc;

    use arrow_array::StringArray;
    use arrow_schema::{DataType, Field, Schema};

    use super::*;

    #[test]
    fn classifies_multiple_string_columns() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("smiles", DataType::Utf8, true),
            Field::new("formula", DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![Some("CCO"), Some("C(")])),
                Arc::new(StringArray::from(vec![Some("C2H6O"), Some("garbage")])),
            ],
        )?;

        let mut visitor =
            ParquetVisitor::new(&[ContentType::Smiles, ContentType::MolecularFormula]);

        visitor.visit_batch(&batch);

        let visit = visitor.finish();

        assert_eq!(visit.records, 2);

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::Smiles,
            "smiles",
            2,
            1
        )));

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::MolecularFormula,
            "formula",
            2,
            1,
        )));

        Ok(())
    }

    #[test]
    fn preserves_evidence_across_batches() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![Field::new("smiles", DataType::Utf8, true)]));

        let first = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(StringArray::from(vec![Some("CCO")]))],
        )?;

        let second =
            RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec![Some("CCN")]))])?;

        let mut visitor = ParquetVisitor::new(&[ContentType::Smiles]);

        visitor.visit_batch(&first);
        visitor.visit_batch(&second);

        let visit = visitor.finish();

        assert_eq!(visit.records, 2);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(ContentType::Smiles, "smiles", 2, 2)]
        );

        Ok(())
    }

    #[test]
    fn stops_after_insufficient_content_evidence() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![Field::new("description", DataType::Utf8, true)]));

        let values = vec![Some("ordinary prose"); MIN_INSPECTED_VALUES];

        let batch = RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(values))])?;

        let mut visitor = ParquetVisitor::new(&[ContentType::Smiles]);

        assert!(visitor.visit_batch(&batch));

        let visit = visitor.finish();

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield);

        Ok(())
    }
}
