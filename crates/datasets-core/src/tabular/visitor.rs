use std::io::{Cursor, Read};

use csv::{ByteRecord, ReaderBuilder};

use super::{
    super::{
        Classification, CoreError,
        labeler::Labeler,
        visitor::{ArtifactStopReason, Visit, Visitor},
    },
    TabularDialect,
};
use crate::visitor::{MIN_INSPECTED_VALUES, MIN_VALID_VALUES};

/// Number of bytes buffered from start for dialect detection.
const DIALECT_SAMPLE_BYTES: u64 = 64 * 1024;

/// Visits tabular dataset content
pub struct TabularVisitor;

impl TabularVisitor {
    /// Detects dialect, then inspects tabular data by column.
    ///
    /// # Errors
    /// - Returns [`CoreError`] when no record could be read.
    pub(crate) fn visit<R: Read>(
        mut reader: R,
        labelers: &[&dyn Labeler],
    ) -> Result<Visit, CoreError> {
        let mut sample = Vec::new();

        reader.by_ref().take(DIALECT_SAMPLE_BYTES).read_to_end(&mut sample)?;

        let may_be_truncated = u64::try_from(sample.len()) == Ok(DIALECT_SAMPLE_BYTES);

        let dialect = TabularDialect::detect_sample(&sample, may_be_truncated)?;

        Self::visit_with_dialect(Cursor::new(sample).chain(reader), labelers, dialect)
    }
    /// Inspects tabular data using configured labelers and dialect.
    ///
    /// # Errors
    /// - Returns [`CoreError`] when the no record could be read.
    pub(crate) fn visit_with_dialect<R: Read>(
        reader: R,
        labelers: &[&dyn Labeler],
        dialect: TabularDialect,
    ) -> Result<Visit, CoreError> {
        let mut csv_reader = ReaderBuilder::new()
            .delimiter(dialect.delimiter())
            .has_headers(dialect.has_headers())
            .flexible(true)
            .from_reader(reader);

        let column_names: Vec<String> = if dialect.has_headers() {
            csv_reader
                .byte_headers()?
                .iter()
                .map(|name| String::from_utf8_lossy(name).trim().to_owned())
                .collect()
        } else {
            let column_count = csv_reader.byte_headers()?.len();
            (0..column_count).map(|index| format!("column_{index}")).collect()
        };

        let mut stats = vec![vec![ColumnStats::default(); column_names.len()]; labelers.len()];
        let mut record = ByteRecord::new();
        let mut records = 0usize;
        let mut inspected_values = 0usize;
        let mut stop = ArtifactStopReason::EndOfInput;

        loop {
            match csv_reader.read_byte_record(&mut record) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) if records > 0 => {
                    stop = ArtifactStopReason::Error(error.to_string());
                    break;
                }
                Err(error) => return Err(error.into()),
            }
            records += 1;

            let previous = inspected_values;

            for (column_index, cell) in record.iter().enumerate().take(column_names.len()) {
                let Ok(value) = std::str::from_utf8(cell) else {
                    continue;
                };

                let value = value.trim();

                if value.is_empty() {
                    continue;
                }

                inspected_values += 1;

                for (labeler_index, labeler) in labelers.iter().enumerate() {
                    let column_stats = &mut stats[labeler_index][column_index];

                    column_stats.inspected += 1;

                    if labeler.is_valid(value) {
                        column_stats.valid += 1;
                    }
                }
            }

            if previous < MIN_INSPECTED_VALUES
                && inspected_values >= MIN_INSPECTED_VALUES
                && stats.iter().flatten().all(|s| s.valid < MIN_VALID_VALUES)
            {
                stop = ArtifactStopReason::LowContentYield;
                break;
            }
        }

        let mut classifications = Vec::with_capacity(labelers.len() * column_names.len());
        for (labeler_index, labeler) in labelers.iter().enumerate() {
            for (column_index, name) in column_names.iter().enumerate() {
                let column_stats = &stats[labeler_index][column_index];

                classifications.push(Classification::new(
                    labeler.content_type(),
                    name.clone(),
                    column_stats.inspected,
                    column_stats.valid,
                ));
            }
        }

        Ok(Visit { classifications, records, stop })
    }
}

impl<R: Read> Visitor<R> for TabularVisitor {
    fn visit(
        reader: R,
        labelers: &[&dyn Labeler],
    ) -> impl std::future::Future<Output = Result<Visit, CoreError>> {
        std::future::ready(Self::visit(reader, labelers))
    }
}

/// Statistics collected for a single column and labeler.
#[derive(Debug, Default, Clone, Copy)]
struct ColumnStats {
    /// Number of non-empty values inspected.
    inspected: usize,
    /// Number of values accepted by the labeler.
    valid: usize,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use std::cell::Cell;

    use super::*;
    use crate::{
        ContentType,
        ContentType::{MolecularFormula, Smiles},
        labels::{MolecularFormulaLabeler, SmilesLabeler},
    };

    /// Test labeler that counts the number of values inspected.
    struct CountingLabeler {
        /// Content type reported by the labeler.
        content_type: ContentType,
        /// Value accepted by the labeler.
        accepted_value: &'static str,
        /// Number of values passed to the labeler.
        calls: Cell<usize>,
    }

    impl Labeler for CountingLabeler {
        fn content_type(&self) -> ContentType {
            self.content_type
        }

        fn is_valid(&self, value: &str) -> bool {
            self.calls.set(self.calls.get() + 1);
            value == self.accepted_value
        }
    }

    #[test]
    fn visits_each_tabular_column_with_smiles_labeler() -> Result<(), CoreError> {
        let csv = "\
name,smiles,canonical_smiles
ethanol,CCO,CCO
acetic acid,CC(=O)O,CC(=O)O
broken,garbage,C(
";

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        let expected = vec![
            Classification::new(Smiles, "name", 3, 0),
            Classification::new(Smiles, "smiles", 3, 2),
            Classification::new(Smiles, "canonical_smiles", 3, 2),
        ];

        assert_eq!(visit.classifications, expected);

        Ok(())
    }

    #[test]
    fn visits_tabular_columns_with_formula_labeler() -> Result<(), CoreError> {
        let csv = "\
label,formula,alternate_formula
sample_one,C6H12O6,C6H12O6
sample_two,H2O,H2O
sample_three,garbage,C(
";

        let labelers: [&dyn Labeler; 1] = [&MolecularFormulaLabeler];

        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        let expected = vec![
            Classification::new(MolecularFormula, "label", 3, 0),
            Classification::new(MolecularFormula, "formula", 3, 2),
            Classification::new(MolecularFormula, "alternate_formula", 3, 2),
        ];

        assert_eq!(visit.classifications, expected);

        Ok(())
    }

    #[test]
    fn visits_each_non_empty_cell_with_every_labeler() -> Result<(), CoreError> {
        let csv = "\
smiles,formula
alpha,
beta,gamma
";

        let smiles_labeler =
            CountingLabeler { content_type: Smiles, accepted_value: "alpha", calls: Cell::new(0) };

        let formula_labeler = CountingLabeler {
            content_type: MolecularFormula,
            accepted_value: "gamma",
            calls: Cell::new(0),
        };

        let labelers: [&dyn Labeler; 2] = [&smiles_labeler, &formula_labeler];

        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        let expected = vec![
            Classification::new(Smiles, "smiles", 2, 1),
            Classification::new(Smiles, "formula", 1, 0),
            Classification::new(MolecularFormula, "smiles", 2, 0),
            Classification::new(MolecularFormula, "formula", 1, 1),
        ];

        assert_eq!(visit.classifications, expected);

        assert_eq!(smiles_labeler.calls.get(), 3);
        assert_eq!(formula_labeler.calls.get(), 3);

        Ok(())
    }

    #[test]
    fn visits_multiple_labelers_with_detected_semicolon_dialect() -> Result<(), CoreError> {
        let data = "\
name;smiles;formula
ethanol;CCO;C2H6O
water;O;H2O
";

        let dialect = TabularDialect::detect_sample(data.as_bytes(), false)?;

        assert_eq!(dialect.delimiter(), b';');

        let labelers: [&dyn Labeler; 2] = [&SmilesLabeler, &MolecularFormulaLabeler];

        let visit = TabularVisitor::visit_with_dialect(data.as_bytes(), &labelers, dialect)?;

        assert_eq!(visit.classifications.len(), 6);

        assert!(
            visit.classifications.iter().any(|classification| {
                classification.content_type() == Smiles
                    && classification.location() == "smiles"
                    && classification.inspected() == 2
                    && classification.valid() == 2
            }),
            "SMILES classification should contain the expected evidence"
        );

        assert!(
            visit.classifications.iter().any(|classification| {
                classification.content_type() == MolecularFormula
                    && classification.location() == "formula"
                    && classification.inspected() == 2
                    && classification.valid() == 2
            }),
            "molecular formula classification should contain the expected evidence"
        );

        Ok(())
    }

    #[test]
    fn tolerates_ragged_rows_and_invalid_utf8() -> Result<(), CoreError> {
        let csv = b"name,smiles\na,CCO,extra,cells\nb\n\xff\xfe,O\n";

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = TabularVisitor::visit(&csv[..], &labelers)?;

        assert_eq!(visit.records, 3, "every row should be read");
        assert_eq!(
            visit.stop,
            ArtifactStopReason::EndOfInput,
            "ragged rows should not end the visit"
        );
        assert!(
            visit.classifications.contains(&Classification::new(Smiles, "smiles", 2, 2)),
            "valid cells in ragged rows should still be counted"
        );

        Ok(())
    }

    #[test]
    fn inspects_single_column_file_with_header() -> Result<(), CoreError> {
        let csv = "smiles\nCCO\nO\nCC\n";

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "smiles", 3, 3)],
            "a single-column file should keep its header as the location"
        );

        Ok(())
    }

    #[test]
    fn preserves_first_record_in_headerless_smiles_data() -> Result<(), CoreError> {
        let data = "CCO\nCCN\nO\n";
        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = TabularVisitor::visit(data.as_bytes(), &labelers)?;

        assert_eq!(visit.records, 3, "all three SMILES values should be inspected");

        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "column_0", 3, 3)],
            "the first SMILES must not become a column name"
        );

        Ok(())
    }

#[test]
fn tabular_finishes_the_threshold_row_in_either_column_order()
    -> Result<(), CoreError>
{
    for target in [0, 200] {
        let mut cells = vec!["C("; 201];
        cells[target] = "CCO";

        let csv = format!("{}\n", cells.join(",")).repeat(6);

        let visit =
            TabularVisitor::visit(csv.as_bytes(), &[&SmilesLabeler])?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 6);
        assert_eq!(visit.classifications[target].valid(), 6);
        assert_eq!(visit.classifications[1].inspected(), 6);
    }

    Ok(())
}

    #[test]
    fn stops_tabular_with_low_content_yield() -> Result<(), CoreError> {
        let csv = "0\n".repeat(MIN_INSPECTED_VALUES + 1);

        let labeler =
            CountingLabeler { content_type: Smiles, accepted_value: "1", calls: Cell::new(0) };

        let visit = TabularVisitor::visit(csv.as_bytes(), &[&labeler])?;

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield);
        assert_eq!(visit.records, MIN_INSPECTED_VALUES);
        assert_eq!(labeler.calls.get(), MIN_INSPECTED_VALUES);

        Ok(())
    }

    #[test]
    fn continues_tabular_without_duplicate_inspection() -> Result<(), CoreError> {
        let csv = "1\n".repeat(MIN_VALID_VALUES) + &"0\n".repeat(MIN_INSPECTED_VALUES);

        let labeler =
            CountingLabeler { content_type: Smiles, accepted_value: "1", calls: Cell::new(0) };

        let visit = TabularVisitor::visit(csv.as_bytes(), &[&labeler])?;

        let total = MIN_VALID_VALUES + MIN_INSPECTED_VALUES;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, total);
        assert_eq!(labeler.calls.get(), total);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "column_0", total, MIN_VALID_VALUES,)]
        );

        Ok(())
    }

    #[test]
    fn handles_quoted_multiline_fields() -> Result<(), CoreError> {
        let csv = concat!(
            "description,smiles\r\n",
            "\"ethanol, an alcohol\",CCO\r\n",
            "\"water\nsecond line\",O\r\n"
        );

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 2);

        assert!(
            visit.classifications.contains(&Classification::new(Smiles, "smiles", 2, 2)),
            "quoted fields must not shift column positions"
        );

        Ok(())
    }

    /// Reader that always returns an I/O error.
    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated stream failure"))
        }
    }

    #[test]
    fn preserves_tabular_evidence_after_io_failure() -> Result<(), CoreError> {
        let sample = b"smiles\nCCO\nO\n";
        let dialect = TabularDialect::detect_sample(sample, false)?;

        let reader = std::io::Cursor::new(sample).chain(FailingReader);
        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = TabularVisitor::visit_with_dialect(reader, &labelers, dialect)?;

        assert!(
            matches!(visit.stop, ArtifactStopReason::Error(_)),
            "I/O failure should be recorded"
        );

        assert_eq!(visit.records, 2);
        assert_eq!(visit.classifications, vec![Classification::new(Smiles, "smiles", 2, 2)]);

        Ok(())
    }

    #[test]
    fn returns_error_when_tabular_inspection_fails_before_data() -> Result<(), CoreError> {
        let sample = b"smiles\nCCO\nO\n";
        let dialect = TabularDialect::detect_sample(sample, false)?;

        let reader = std::io::Cursor::new(b"smiles\n").chain(FailingReader);
        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        assert!(
            TabularVisitor::visit_with_dialect(reader, &labelers, dialect).is_err(),
            "failure before inspecting data should return an error"
        );

        Ok(())
    }

    #[test]
    fn preserves_records_across_dialect_sample_boundary() -> Result<(), CoreError> {
        let records = 20_000;
        let csv = format!("smiles\n{}", "CCO\n".repeat(records));

        assert!(
            u64::try_from(csv.len()).is_ok_and(|len| len > DIALECT_SAMPLE_BYTES),
            "fixture must exceed dialect sample size"
        );

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = TabularVisitor::visit(csv.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, records);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "smiles", records, records,)]
        );

        Ok(())
    }
}
