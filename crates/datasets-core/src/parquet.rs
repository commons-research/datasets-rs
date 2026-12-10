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
    /// Names of columns in their original schema order.
    column_names: Vec<String>,
    /// Evidence collected by column and labeler.
    evidence: Vec<Vec<ColumnStats>>,
    /// Number of records processed.
    records: usize,
    /// Total number of non-empty values inspected.
    inspected_values: usize,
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
            labelers,
            column_names: Vec::new(),
            evidence: Vec::new(),
            records: 0,
            inspected_values: 0,
            stop: None,
        }
    }

    /// Inspects one Arrow record batch.
    pub fn visit_batch(&mut self, batch: &RecordBatch) -> bool {
        if self.stop.is_some() {
            return true;
        }

        if self.column_names.is_empty() {
            self.column_names =
                batch.schema().fields().iter().map(|field| field.name().clone()).collect();

            self.evidence =
                vec![vec![ColumnStats::default(); self.labelers.len()]; self.column_names.len()];
        }

        'rows: for row in 0..batch.num_rows() {
            self.records += 1;

            for (column_index, column) in batch.columns().iter().enumerate() {
                let Some(value) = string_value(column.as_ref(), row) else {
                    continue;
                };

                let value = value.trim();

                if value.is_empty() {
                    continue;
                }

                self.inspected_values += 1;

                for (labeler, stats) in self.labelers.iter().zip(&mut self.evidence[column_index]) {
                    stats.inspected += 1;

                    if labeler.is_valid(value) {
                        stats.valid += 1;
                    }
                }

                if self.inspected_values == MIN_INSPECTED_VALUES
                    && self.evidence.iter().flatten().all(|stats| stats.valid < MIN_VALID_VALUES)
                {
                    self.stop = Some(ArtifactStopReason::LowContentYield);
                    break 'rows;
                }
            }
        }

        self.stop.is_some()
    }

    /// Finalizes the visit and returns its classification evidence.
    #[must_use]
    pub fn finish(self) -> Visit {
        let mut classifications = Vec::with_capacity(self.labelers.len() * self.column_names.len());

        for (labeler_index, labeler) in self.labelers.iter().enumerate() {
            for (column_index, location) in self.column_names.iter().enumerate() {
                let stats = &self.evidence[column_index][labeler_index];

                classifications.push(Classification::new(
                    labeler.content_type(),
                    location.clone(),
                    stats.inspected,
                    stats.valid,
                ));
            }
        }

        Visit {
            classifications,
            records: self.records,
            stop: self.stop.unwrap_or(ArtifactStopReason::EndOfInput),
        }
    }
}

/// Returns a string value from a supported Arrow string array.
fn string_value(column: &dyn Array, row: usize) -> Option<&str> {
    if let Some(values) = column.as_any().downcast_ref::<StringArray>() {
        if values.is_null(row) {
            return None;
        }

        Some(values.value(row))
    } else if let Some(values) = column.as_any().downcast_ref::<LargeStringArray>() {
        if values.is_null(row) {
            return None;
        }

        Some(values.value(row))
    } else if let Some(values) = column.as_any().downcast_ref::<StringViewArray>() {
        if values.is_null(row) {
            return None;
        }

        Some(values.value(row))
    } else {
        None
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
    fn preserves_column_order() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("z_column", DataType::Utf8, true),
            Field::new("a_column", DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec![Some("CCO")])),
                Arc::new(StringArray::from(vec![Some("CCN")])),
            ],
        )?;

        let mut visitor = ParquetVisitor::new(&[ContentType::Smiles]);

        visitor.visit_batch(&batch);

        let visit = visitor.finish();

        assert_eq!(
            visit.classifications,
            vec![
                Classification::new(ContentType::Smiles, "z_column", 1, 1),
                Classification::new(ContentType::Smiles, "a_column", 1, 1),
            ]
        );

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
        assert_eq!(visit.records, MIN_INSPECTED_VALUES);

        Ok(())
    }

    #[test]
    fn evaluates_content_yield_independently_per_column() -> Result<(), Box<dyn std::error::Error>>
    {
        let row_count = MIN_INSPECTED_VALUES / 2;

        let schema = Arc::new(Schema::new(vec![
            Field::new("first", DataType::Utf8, true),
            Field::new("second", DataType::Utf8, true),
        ]));

        let mut first = vec![Some("C("); row_count];
        let mut second = vec![Some("C("); row_count];

        first[..3].fill(Some("CCO"));
        second[..2].fill(Some("CCO"));

        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(first)), Arc::new(StringArray::from(second))],
        )?;

        let mut visitor = ParquetVisitor::new(&[ContentType::Smiles]);

        assert!(visitor.visit_batch(&batch));

        let visit = visitor.finish();

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield);
        assert_eq!(visit.records, row_count);

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::Smiles,
            "first",
            row_count,
            3,
        )));

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::Smiles,
            "second",
            row_count,
            2,
        )));

        Ok(())
    }

    #[test]
    fn counts_only_rows_reached_before_early_stop() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![Field::new("description", DataType::Utf8, true)]));

        let values = vec![Some("ordinary prose"); MIN_INSPECTED_VALUES + 1];

        let batch = RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(values))])?;

        let mut visitor = ParquetVisitor::new(&[ContentType::Smiles]);

        assert!(visitor.visit_batch(&batch));

        let visit = visitor.finish();

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield);
        assert_eq!(visit.records, MIN_INSPECTED_VALUES);

        Ok(())
    }
}
