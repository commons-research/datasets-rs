//! Integration tests for the public classification API.

#![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

use datasets_core::{
    ArtifactFormat, ArtifactInput, ArtifactStopReason, Classification, Classifier, ContentType,
    CoreError, classify_artifact,
};

#[test]
fn classifies_equivalent_data_across_formats() -> Result<(), CoreError> {
    let fixtures = [
        (ArtifactFormat::Tabular, "smiles\nCCO\nO\nC(\n", "smiles"),
        (
            ArtifactFormat::Json,
            r#"[{"smiles":"CCO"},{"smiles":"O"},{"smiles":"C("}]"#,
            "$[].smiles",
        ),
        (
            ArtifactFormat::Json,
            "{\"smiles\":\"CCO\"}\n{\"smiles\":\"O\"}\n{\"smiles\":\"C(\"}\n",
            "$.smiles",
        ),
    ];

    for (format, data, location) in fixtures {
        let visit = futures::executor::block_on(classify_artifact(
            ArtifactInput::Reader(data.as_bytes()),
            format,
            &[ContentType::Smiles],
        ))?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 3);

        assert_eq!(
            visit.classifications,
            vec![Classification::new(ContentType::Smiles, location, 3, 2,)]
        );
    }

    Ok(())
}

#[test]
fn classifier_builder_deduplicates_content_types() -> Result<(), CoreError> {
    let visit = futures::executor::block_on(
        Classifier::new(ArtifactFormat::Json)
            .with(ContentType::Smiles)
            .with(ContentType::Smiles)
            .classify(ArtifactInput::Reader(br#"{"smiles":"CCO"}"#.as_slice())),
    )?;

    assert_eq!(
        visit.classifications,
        vec![Classification::new(ContentType::Smiles, "$.smiles", 1, 1,)]
    );

    Ok(())
}

#[test]
fn classifies_empty_artifacts() -> Result<(), CoreError> {
    for format in [ArtifactFormat::Json, ArtifactFormat::Tabular] {
        let visit = futures::executor::block_on(classify_artifact(
            ArtifactInput::Reader(&b""[..]),
            format,
            &[ContentType::Smiles],
        ))?;

        assert_eq!(visit.records, 0);
        assert_eq!(visit.classifications, [] as [datasets_core::Classification; 0]);
        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
    }

    Ok(())
}

#[test]
fn classification_ratios_are_consistent() {
    let empty = Classification::new(ContentType::Smiles, "smiles", 0, 0);
    let partial = Classification::new(ContentType::Smiles, "smiles", 4, 2);
    let complete = Classification::new(ContentType::Smiles, "smiles", 4, 4);

    assert_eq!(empty.valid_ratio(), None);
    assert_eq!(partial.valid_ratio(), Some(0.5));
    assert_eq!(complete.valid_ratio(), Some(1.0));
}
