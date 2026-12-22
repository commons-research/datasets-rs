use std::{fmt, io::Read};

use super::{
    ContentType, CoreError, json::JsonVisitor, parquet::ParquetInput, tabular::TabularVisitor,
    visitor::Visit,
};

/// Structure of an artifact being inspected.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ArtifactFormat {
    /// Tabular data such as CSV.
    Tabular,
    /// JSON data.
    Json,
    /// Apache Parquet columnar data
    Parquet,
}

impl fmt::Display for ArtifactFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tabular => write!(f, "Tabular"),
            Self::Json => write!(f, "Json"),
            Self::Parquet => write!(f, "Parquet"),
        }
    }
}

/// Input supplied to the artifact classifier.
pub enum ArtifactInput<'a, R = std::io::Empty> {
    /// Sequential input for JSON and tabular formats.
    Reader(R),
    /// Decoded Arrow batches for Parquet input.
    Parquet(ParquetInput<'a>),
}

/// Configures artifact classification
#[derive(Debug, Clone)]
pub struct Classifier {
    /// The associated format for this dataset
    format: ArtifactFormat,
    /// All [`ContentType`] that should be sought and classified in the dataset.
    content_types: Vec<ContentType>,
}

impl Classifier {
    /// Creates a classifier for an artifact format
    #[must_use]
    pub const fn new(format: ArtifactFormat) -> Self {
        Self { format, content_types: Vec::new() }
    }

    /// Adds a scientific content type to evaluate
    #[must_use]
    pub fn with(mut self, content_type: ContentType) -> Self {
        if !self.content_types.contains(&content_type) {
            self.content_types.push(content_type);
        }
        self
    }

    /// Classifies artifact data using the configured content types
    ///
    /// # Errors
    /// - Returns [`CoreError`] if the artifact cannot be inspected
    pub async fn classify<R: Read + Send>(
        &self,
        input: ArtifactInput<'_, R>,
    ) -> Result<Visit, CoreError> {
        let labelers = self.content_types.iter().map(ContentType::labeler);

        match (self.format, input) {
            (ArtifactFormat::Tabular, ArtifactInput::Reader(reader)) => {
                TabularVisitor::visit(reader, &labelers.collect::<Vec<_>>())
            }
            (ArtifactFormat::Json, ArtifactInput::Reader(reader)) => {
                JsonVisitor::visit(reader, &labelers.collect::<Vec<_>>())
            }
            (ArtifactFormat::Parquet, ArtifactInput::Parquet(input)) => {
                input.classify(labelers).await
            }
            (format, _) => Err(CoreError::ArtifactInputMismatch { format: format.to_string() }),
        }
    }
}

/// Classifies an artifact for the requested scientific content types.
///
/// # Errors
/// - Returns [`CoreError`] if nothing in the artifact could be inspected.
pub async fn classify_artifact<R: Read + Send>(
    input: ArtifactInput<'_, R>,
    format: ArtifactFormat,
    content_types: &[ContentType],
) -> Result<Visit, CoreError> {
    content_types
        .iter()
        .copied()
        .fold(Classifier::new(format), Classifier::with)
        .classify(input)
        .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]
    use super::{super::tabular::TabularDialect, *};

    fn classify_reader<R: Read + Send>(
        reader: R,
        format: ArtifactFormat,
        content_types: &[ContentType],
    ) -> Result<Visit, CoreError> {
        futures::executor::block_on(classify_artifact(
            ArtifactInput::Reader(reader),
            format,
            content_types,
        ))
    }

    #[test]
    fn classifies_tabular_artifact_for_requested_content_types() -> Result<(), CoreError> {
        let csv = "\
name,structure,formula
ethanol,CCO,C2H6O
water,O,H2O
broken,C(,garbage
";

        let classifications = classify_reader(
            csv.as_bytes(),
            ArtifactFormat::Tabular,
            &[ContentType::Smiles, ContentType::MolecularFormula],
        )?
        .classifications;

        assert!(
            classifications.iter().any(|classification| {
                classification.content_type() == ContentType::Smiles
                    && classification.location() == "structure"
                    && classification.inspected() == 3
                    && classification.valid() == 2
            }),
            "structure column should contain SMILES evidence"
        );

        assert!(
            classifications.iter().any(|classification| {
                classification.content_type() == ContentType::MolecularFormula
                    && classification.location() == "formula"
                    && classification.inspected() == 3
                    && classification.valid() == 2
            }),
            "formula column should contain molecular formula evidence"
        );

        Ok(())
    }

    #[test]
    fn classifies_only_requested_content_types() -> Result<(), CoreError> {
        let csv = "\
name,structure,formula
ethanol,CCO,C2H6O
water,O,H2O
";

        let classifications =
            classify_reader(csv.as_bytes(), ArtifactFormat::Tabular, &[ContentType::Smiles])?
                .classifications;

        assert!(
            classifications
                .iter()
                .all(|classification| classification.content_type() == ContentType::Smiles),
            "classifier should only evaluate requested content types"
        );

        Ok(())
    }

    #[test]
    fn builder_classifies_multiple_content_types() -> Result<(), CoreError> {
        let csv = "\
name,structure,formula
ethanol,CCO,C2H6O
water,O,H2O
broken,C(,garbage
";

        let classifications = futures::executor::block_on(
            Classifier::new(ArtifactFormat::Tabular)
                .with(ContentType::Smiles)
                .with(ContentType::MolecularFormula)
                .classify(ArtifactInput::Reader(csv.as_bytes())),
        )?
        .classifications;

        assert!(
            classifications.iter().any(|classification| {
                classification.content_type() == ContentType::Smiles
                    && classification.location() == "structure"
                    && classification.inspected() == 3
                    && classification.valid() == 2
            }),
            "builder should classify SMILES content"
        );

        assert!(
            classifications.iter().any(|classification| {
                classification.content_type() == ContentType::MolecularFormula
                    && classification.location() == "formula"
                    && classification.inspected() == 3
                    && classification.valid() == 2
            }),
            "builder should classify molecular formula content"
        );

        Ok(())
    }

    #[test]
    fn builder_classifies_only_requested_content_type() -> Result<(), CoreError> {
        let json = r#"
        {
            "records": [
                {"smiles": "CCO", "formula": "C2H6O"},
                {"smiles": "C(", "formula": "garbage"}
            ]
        }
        "#;

        let classifications = futures::executor::block_on(
            Classifier::new(ArtifactFormat::Json)
                .with(ContentType::Smiles)
                .classify(ArtifactInput::Reader(json.as_bytes())),
        )?
        .classifications;

        assert!(
            classifications.iter().any(|classification| {
                classification.content_type() == ContentType::Smiles
                    && classification.location() == "$.records[].smiles"
                    && classification.inspected() == 2
                    && classification.valid() == 1
            }),
            "builder should classify SMILES at the normalized JSON location"
        );

        assert!(
            classifications
                .iter()
                .all(|classification| classification.content_type() == ContentType::Smiles),
            "builder should not classify unrequested content types"
        );

        Ok(())
    }

    #[test]
    fn detects_dialect_with_incomplete_final_record() -> Result<(), CoreError> {
        let sample = b"name;smiles;formula\n\
ethanol;CCO;C2H6O\n\
water;O;H2O\n\
broken;\"unfinished quoted field\n\
still inside the quoted field";

        let dialect = TabularDialect::detect_sample(sample, true)?;

        assert_eq!(dialect.delimiter(), b';');
        assert!(dialect.has_headers());

        Ok(())
    }

    #[test]
    fn detects_dialect_with_truncated_utf8() -> Result<(), CoreError> {
        let sample = b"name;smiles;formula\n\
ethanol;CCO;C2H6O\n\
water;O;H2O\n\
broken;\xC3";

        let dialect = TabularDialect::detect_sample(sample, true)?;

        assert_eq!(dialect.delimiter(), b';');
        assert!(dialect.has_headers());

        Ok(())
    }

    #[test]
    fn detects_complete_sample_without_trailing_newline() -> Result<(), CoreError> {
        let sample = b"name;smiles\nethanol;CCO\nwater;O";

        let dialect = TabularDialect::detect_sample(sample, false)?;

        assert_eq!(dialect.delimiter(), b';');
        assert!(dialect.has_headers());

        Ok(())
    }

    #[test]
    fn standalone_classifier_deduplicates_content_types() -> Result<(), CoreError> {
        let visit = futures::executor::block_on(classify_artifact(
            ArtifactInput::Reader(b"smiles\nCCO\n".as_slice()),
            ArtifactFormat::Tabular,
            &[ContentType::Smiles, ContentType::Smiles],
        ))?;

        assert_eq!(visit.classifications.len(), 1);

        Ok(())
    }
}
