use std::{fmt, pin::Pin};

use arrow_array::{Array, LargeStringArray, RecordBatch, StringArray, StringViewArray};
use futures::{Stream, StreamExt};

use super::{
    Classification, ContentType, CoreError,
    labeler::Labeler,
    visitor::{ArtifactStopReason, Visit, Visitor},
};
use crate::visitor::{MIN_INSPECTED_VALUES, MIN_VALID_VALUES};

/// Input containing the schema names and decoded Parquet batches.
///
/// Column names must correspond to the order of columns in each batch.
pub struct ParquetInput<'a> {
    /// Names of the projected columns in their original order.
    column_names: Vec<String>,
    /// Asynchronous stream of decoded Arrow record batches.
    batches: Pin<Box<dyn Stream<Item = Result<RecordBatch, CoreError>> + Send + 'a>>,
}

impl<'a> ParquetInput<'a> {
    /// Creates input from column names and an Arrow batch stream.
    pub fn new<S, E>(column_names: Vec<String>, batches: S) -> Self
    where
        S: Stream<Item = Result<RecordBatch, E>> + Send + 'a,
        E: fmt::Display + Send + 'a,
    {
        let batches = batches
            .map(|result| result.map_err(|error| CoreError::ParquetStream(error.to_string())));

        Self { column_names, batches: Box::pin(batches) }
    }

    /// Classifies the decoded Parquet batches.
    ///
    /// # Errors
    /// Returns an error if inspection fails before reading records.
    pub(crate) async fn classify(
        mut self,
        content_types: &[ContentType],
    ) -> Result<Visit, CoreError> {
        let mut visitor = ParquetVisitor::new(self.column_names, content_types);

        while let Some(result) = self.batches.next().await {
            match result.and_then(|batch| visitor.visit_batch(&batch)) {
                Ok(false) => {}
                Ok(true) => break,
                Err(error) if visitor.records == 0 => return Err(error),
                Err(error) => {
                    visitor.stop = Some(ArtifactStopReason::Error(error.to_string()));
                    break;
                }
            }
        }

        Ok(visitor.finish())
    }
}

/// Visits Arrow record batches produced from Parquet artifacts.
pub struct ParquetVisitor {
    /// Requested scientific content types.
    content_types: Vec<ContentType>,
    /// Names of columns in their original schema order.
    column_names: Vec<String>,
    /// Evidence collected by column and content type.
    evidence: Vec<Vec<ColumnStats>>,
    /// Columns retained after initial evaluation.
    active_columns: Vec<bool>,
    /// Number of records processed.
    records: usize,
    /// Number of non-empty values inspected during sampling.
    inspected_values: usize,
    /// Whether initial sampling has finished.
    sampling_complete: bool,
    /// Reason inspection stopped, if stopped early.
    stop: Option<ArtifactStopReason>,
}

impl ParquetVisitor {
    /// Creates a visitor for the requested content types and columns.
    #[must_use]
    pub fn new(column_names: Vec<String>, content_types: &[ContentType]) -> Self {
        let evidence = vec![vec![ColumnStats::default(); content_types.len()]; column_names.len()];

        Self {
            content_types: content_types.to_vec(),
            active_columns: vec![true; column_names.len()],
            column_names,
            evidence,
            records: 0,
            inspected_values: 0,
            sampling_complete: false,
            stop: None,
        }
    }

    /// Inspects one Arrow record batch.
    ///
    /// Returns true when inspection should stop.
    ///
    /// # Errors
    /// - Returns an error when the batch does not match the supplied columns.
    pub fn visit_batch(&mut self, batch: &RecordBatch) -> Result<bool, CoreError> {
        if self.stop.is_some() {
            return Ok(true);
        }

        if batch.num_columns() != self.column_names.len() {
            return Err(CoreError::ParquetColumnCountMismatch {
                expected: self.column_names.len(),
                actual: batch.num_columns(),
            });
        }

        for row in 0..batch.num_rows() {
            self.records += 1;

            for (index, column) in batch.columns().iter().enumerate() {
                if !self.active_columns[index] {
                    continue;
                }

                let Some(value) = string_value(column.as_ref(), row) else {
                    continue;
                };

                let value = value.trim();

                if value.is_empty() {
                    continue;
                }

                if !self.sampling_complete {
                    self.inspected_values += 1;
                }

                for (kind, stats) in self.content_types.iter().zip(&mut self.evidence[index]) {
                    stats.inspected += 1;

                    if kind.labeler().is_valid(value) {
                        stats.valid += 1;
                    }
                }
            }

            // Finish the row before deciding which columns to keep.
            if !self.sampling_complete && self.inspected_values >= MIN_INSPECTED_VALUES {
                self.active_columns = self
                    .evidence
                    .iter()
                    .map(|column| column.iter().any(|stats| stats.valid >= MIN_VALID_VALUES))
                    .collect();

                self.sampling_complete = true;

                if !self.active_columns.iter().any(|active| *active) {
                    self.stop = Some(ArtifactStopReason::LowContentYield);
                    break;
                }
            }
        }

        Ok(self.stop.is_some())
    }

    /// Finalizes the visit and returns its classification evidence.
    #[must_use]
    pub fn finish(self) -> Visit {
        let mut classifications =
            Vec::with_capacity(self.content_types.len() * self.column_names.len());

        for (labeler_index, content_type) in self.content_types.iter().enumerate() {
            for (column_index, location) in self.column_names.iter().enumerate() {
                let stats = &self.evidence[column_index][labeler_index];

                classifications.push(Classification::new(
                    *content_type,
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

impl<'a> Visitor<ParquetInput<'a>> for ParquetVisitor {
    fn visit(
        input: ParquetInput<'a>,
        labelers: &[&dyn Labeler],
    ) -> impl std::future::Future<Output = Result<Visit, CoreError>> {
        let content_types: Vec<ContentType> =
            labelers.iter().map(|labeler| labeler.content_type()).collect();

        async move {
            let mut visitor = Self::new(input.column_names, &content_types);

            let mut batches = input.batches;

            while let Some(result) = batches.next().await {
                let batch = match result {
                    Ok(batch) => batch,
                    Err(error) => {
                        if visitor.records == 0 {
                            return Err(error);
                        }

                        visitor.stop = Some(ArtifactStopReason::Error(error.to_string()));

                        break;
                    }
                };

                match visitor.visit_batch(&batch) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => {
                        if visitor.records == 0 {
                            return Err(error);
                        }

                        visitor.stop = Some(ArtifactStopReason::Error(error.to_string()));

                        break;
                    }
                }
            }

            Ok(visitor.finish())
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

/// Statistics collected for one column and content type.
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
    use crate::labels::SmilesLabeler;

    #[test]
    fn parquet_finishes_the_threshold_row_in_either_column_order()
    -> Result<(), Box<dyn std::error::Error>> {
        for target in [0, 200] {
            let names: Vec<_> = (0..201).map(|i| format!("column_{i}")).collect();

            let fields: Vec<_> =
                names.iter().map(|name| Field::new(name.as_str(), DataType::Utf8, false)).collect();

            let columns = (0..201)
                .map(|i| -> arrow_array::ArrayRef {
                    let value = if i == target { "CCO" } else { "C(" };
                    Arc::new(StringArray::from(vec![value; 6]))
                })
                .collect();

            let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)?;

            let mut visitor = ParquetVisitor::new(names, &[ContentType::Smiles]);

            assert!(!visitor.visit_batch(&batch)?, "stopped with target at {target}");

            let visit = visitor.finish();

            assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
            assert_eq!(visit.records, 6);
            assert_eq!(visit.classifications[target].valid(), 6);
            assert_eq!(visit.classifications[1].inspected(), 5);
        }

        Ok(())
    }

    #[test]
    fn narrows_evaluation_to_matching_columns() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("smiles", DataType::Utf8, true),
            Field::new("description", DataType::Utf8, true),
        ]));

        let smiles: Vec<&str> =
            (0..500).map(|index| if index < 5 { "CCO" } else { "C(" }).collect();

        let descriptions = vec!["ordinary prose"; 500];

        let first = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(StringArray::from(smiles)), Arc::new(StringArray::from(descriptions))],
        )?;

        let second = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(vec!["CCO"; 10])),
                Arc::new(StringArray::from(vec!["CCO"; 10])),
            ],
        )?;

        let mut visitor = ParquetVisitor::new(
            vec!["smiles".to_owned(), "description".to_owned()],
            &[ContentType::Smiles],
        );

        assert!(!visitor.visit_batch(&first)?);
        assert!(!visitor.visit_batch(&second)?);

        let visit = visitor.finish();

        assert_eq!(visit.records, 510);

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::Smiles,
            "smiles",
            510,
            15,
        )));

        assert!(visit.classifications.contains(&Classification::new(
            ContentType::Smiles,
            "description",
            500,
            0,
        )));

        Ok(())
    }

    #[test]
    fn stops_when_no_columns_have_sufficient_evidence() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![Field::new("description", DataType::Utf8, true)]));

        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec!["ordinary prose"; MIN_INSPECTED_VALUES]))],
        )?;

        let mut visitor =
            ParquetVisitor::new(vec!["description".to_owned()], &[ContentType::Smiles]);

        assert!(visitor.visit_batch(&batch)?);

        let visit = visitor.finish();

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield,);

        assert_eq!(visit.records, MIN_INSPECTED_VALUES);

        Ok(())
    }

    #[test]
    fn preserves_evidence_across_batches() -> Result<(), Box<dyn std::error::Error>> {
        let schema = Arc::new(Schema::new(vec![Field::new("smiles", DataType::Utf8, true)]));

        let first =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(StringArray::from(vec!["CCO"]))])?;

        let second = RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec!["CCN"]))])?;

        let mut visitor = ParquetVisitor::new(vec!["smiles".to_owned()], &[ContentType::Smiles]);

        visitor.visit_batch(&first)?;
        visitor.visit_batch(&second)?;

        let visit = visitor.finish();

        assert_eq!(visit.records, 2);

        assert_eq!(
            visit.classifications,
            vec![Classification::new(ContentType::Smiles, "smiles", 2, 2,)]
        );

        Ok(())
    }

    #[test]
    fn visitor_trait_consumes_parquet_stream() -> Result<(), CoreError> {
        let schema = Arc::new(Schema::new(vec![Field::new("smiles", DataType::Utf8, true)]));

        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(vec!["CCO", "CCN"]))])
                .map_err(|error| CoreError::ParquetStream(error.to_string()))?;

        let input = ParquetInput::new(
            vec!["smiles".to_owned()],
            futures::stream::iter(vec![Ok::<_, std::io::Error>(batch)]),
        );

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = futures::executor::block_on(
            <ParquetVisitor as Visitor<ParquetInput<'_>>>::visit(input, &labelers),
        )?;

        assert_eq!(visit.records, 2);

        assert_eq!(
            visit.classifications,
            vec![Classification::new(ContentType::Smiles, "smiles", 2, 2,)]
        );

        Ok(())
    }
}
