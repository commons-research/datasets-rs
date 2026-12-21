use std::{collections::BTreeMap, fmt, io::Read};

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess};

use super::{
    CoreError,
    labeler::Labeler,
    visitor::{ArtifactStopReason, Visit, Visitor},
};
use crate::visitor::{FieldEvidence, MIN_INSPECTED_VALUES};

/// Visits JSON dataset content.
pub struct JsonVisitor;

impl JsonVisitor {
    /// Inspects JSON or JSON Lines data using the provided
    /// scientific labelers without loading into memory.
    ///
    /// # Errors
    /// - Returns [`CoreError`] if the input fails before any evidence is
    ///   collected.
    pub(crate) fn visit<R: Read>(reader: R, labelers: &[&dyn Labeler]) -> Result<Visit, CoreError> {
        let mut state = WalkState {
            labelers,
            evidence: BTreeMap::new(),
            path: String::from("$"),
            records: 0,
            inspected_strings: 0,
            stop: None,
        };

        let buffered = std::io::BufReader::new(reader);
        let mut deserializer = serde_json::Deserializer::from_reader(buffered);

        while deserializer.end().is_err() {
            let records_before = state.records;
            let walker = Walker { state: &mut state, depth: 0 };

            if let Err(error) = walker.deserialize(&mut deserializer) {
                if state.stop == Some(ArtifactStopReason::LowContentYield) {
                    break;
                }

                if state.evidence.is_empty() {
                    return Err(error.into());
                }

                state.stop = Some(ArtifactStopReason::Error(error.to_string()));
                break;
            }

            if state.records == records_before {
                state.records += 1;
            }

            state.path.truncate(1);
        }

        Ok(Visit {
            classifications: FieldEvidence::classifications(
                labelers.iter().map(|labeler| labeler.content_type()),
                state.evidence.iter(),
            ),
            records: state.records,
            stop: state.stop.unwrap_or(ArtifactStopReason::EndOfInput),
        })
    }
}

impl<R: Read> Visitor<R> for JsonVisitor {
    fn visit(
        reader: R,
        labelers: &[&dyn Labeler],
    ) -> impl std::future::Future<Output = Result<Visit, CoreError>> {
        std::future::ready(Self::visit(reader, labelers))
    }
}

/// Mutable state shared by every step of the walk.
struct WalkState<'l> {
    /// Labelers applied to every string value.
    labelers: &'l [&'l dyn Labeler],
    /// Evidence per location of the value being visited.
    evidence: BTreeMap<String, FieldEvidence>,
    /// Normalized location of value being visited.
    path: String,
    /// Records completed so far.
    records: usize,
    /// Tracks the total number of inspected strings
    inspected_strings: usize,
    /// Reason inspection ended
    stop: Option<ArtifactStopReason>,
}

impl WalkState<'_> {
    /// Evaluates one string value at the current location.
    fn observe(&mut self, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        self.inspected_strings += 1;

        if !self.evidence.contains_key(self.path.as_str()) {
            self.evidence.insert(self.path.clone(), FieldEvidence::new(self.labelers.len()));
        }

        let Some(field) = self.evidence.get_mut(self.path.as_str()) else {
            return;
        };

        field.observe(value, self.labelers.iter().copied());

        if self.inspected_strings == MIN_INSPECTED_VALUES
            && !self.evidence.values().any(FieldEvidence::sufficient)
        {
            self.stop = Some(ArtifactStopReason::LowContentYield);
        }
    }
}

/// Walks one JSON value as it is parsed, without building it in memory.
struct Walker<'s, 'l> {
    /// State shared across the walk.
    state: &'s mut WalkState<'l>,
    /// Nesting depth of the value being visited; the top-level value is 0.
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Walker<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Walker<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        self.state.observe(value);

        if self.state.stop == Some(ArtifactStopReason::LowContentYield) {
            return Err(E::custom("low content yield"));
        }

        Ok(())
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let parent_len = self.state.path.len();
        self.state.path.push_str("[]");

        loop {
            let element = Walker { state: &mut *self.state, depth: self.depth + 1 };
            if seq.next_element_seed(element)?.is_none() {
                break;
            }

            if self.depth == 0 {
                self.state.records += 1;
            }
        }

        self.state.path.truncate(parent_len);
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let parent_len = self.state.path.len();

        while let Some(key) = map.next_key::<String>()? {
            self.state.path.push('.');
            self.state.path.push_str(&key);

            map.next_value_seed(Walker { state: &mut *self.state, depth: self.depth + 1 })?;

            self.state.path.truncate(parent_len);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use super::*;
    use crate::{
        Classification,
        ContentType::{MolecularFormula, Smiles},
        labels::{MolecularFormulaLabeler, SmilesLabeler},
        visitor::MIN_VALID_VALUES,
    };

    #[test]
    fn visits_json_string_locations() -> Result<(), CoreError> {
        let json = r#"
        {
            "compounds": [
                {"name": "ethanol", "smiles": "CCO"},
                {"name": "acetic acid", "smiles": "CC(=O)O"},
                {"name": "broken", "smiles": "garbage"}
            ],
             "canonical_smiles": ["CCO", "CC(=O)O", "C("]
        }
        "#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        let expected = vec![
            Classification::new(Smiles, "$.canonical_smiles[]", 3, 2),
            Classification::new(Smiles, "$.compounds[].name", 3, 0),
            Classification::new(Smiles, "$.compounds[].smiles", 3, 2),
        ];

        assert_eq!(visit.classifications, expected);
        assert_eq!(visit.records, 1);
        assert!(matches!(visit.stop, ArtifactStopReason::EndOfInput));

        Ok(())
    }

    #[test]
    fn visits_json_with_multiple_labelers() -> Result<(), CoreError> {
        let json = r#"
        {
            "records": [
                {"smiles": "CCO", "formula": "C2H6O"},
                {"smiles": "C(", "formula": "garbage"}
            ]
        }
        "#;

        let labelers: [&dyn Labeler; 2] = [&SmilesLabeler, &MolecularFormulaLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert!(
            visit.classifications.iter().any(|classification| {
                classification.content_type() == Smiles
                    && classification.location() == "$.records[].smiles"
                    && classification.inspected() == 2
                    && classification.valid() == 1
            }),
            "SMILES labeler should identify the valid SMILES value"
        );

        assert!(
            visit.classifications.iter().any(|classification| {
                classification.content_type() == MolecularFormula
                    && classification.location() == "$.records[].formula"
                    && classification.inspected() == 2
                    && classification.valid() == 1
            }),
            "formula labeler should identify the valid molecular formula"
        );

        assert_eq!(visit.classifications.len(), 4);
        assert_eq!(visit.records, 1);
        assert!(matches!(visit.stop, ArtifactStopReason::EndOfInput));

        Ok(())
    }

    #[test]
    fn stops_at_record_limit() -> Result<(), CoreError> {
        let json = r#"
        [
            {"smiles": "CCO"},
            {"smiles": "O"},
            {"smiles": "C("}
        ]
        "#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        let expected = vec![Classification::new(Smiles, "$[].smiles", 3, 2)];

        assert_eq!(visit.classifications, expected);
        assert_eq!(visit.records, 3);

        Ok(())
    }

    #[test]
    fn returns_partial_evidence_on_parse_error() -> Result<(), CoreError> {
        let json = r#"
        [
            {"smiles": "CCO"},
            {"smiles": }
        ]
        "#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        let expected = vec![Classification::new(Smiles, "$[].smiles", 1, 1)];

        assert_eq!(visit.classifications, expected);
        assert_eq!(visit.records, 1);
        assert!(matches!(visit.stop, ArtifactStopReason::Error(_)));

        Ok(())
    }

    #[test]
    fn visits_json_lines_one_record_per_line() -> Result<(), CoreError> {
        let jsonl = "{\"smiles\": \"CCO\"}\n{\"smiles\": \"O\"}\n{\"smiles\": \"C(\"}\n";

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = JsonVisitor::visit(jsonl.as_bytes(), &labelers)?;

        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "$.smiles", 3, 2)],
            "every line should contribute to the same location"
        );
        assert_eq!(visit.records, 3, "each line is one record");

        Ok(())
    }

    #[test]
    fn keeps_evidence_when_json_is_cut_short() -> Result<(), CoreError> {
        let json = r#"[{"smiles": "CCO"}, {"smiles": "O"}, {"smi"#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "$[].smiles", 2, 2)],
            "evidence collected before the failure should be kept"
        );
        assert!(
            matches!(visit.stop, ArtifactStopReason::Error(_)),
            "the failure should be reported as the stop reason"
        );

        Ok(())
    }

    #[test]
    fn does_not_report_false_eof_for_large_json() -> Result<(), CoreError> {
        let padding = " ".repeat(64 * 1024);
        let json = format!(r#"["CCO", "C({padding}"]"#);

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 2);
        assert_eq!(visit.classifications, vec![Classification::new(Smiles, "$[]", 2, 1)]);

        Ok(())
    }

    #[test]
    fn stops_nested_json_with_low_content_yield() -> Result<(), CoreError> {
        let invalid = r#","C(""#.repeat(MIN_INSPECTED_VALUES);
        let json = format!(r#"{{"values":["CCO"{invalid}]}}"#);

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::LowContentYield);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "$.values[]", MIN_INSPECTED_VALUES, 1,)]
        );

        Ok(())
    }

    #[test]
    fn continues_jsonl_with_sufficient_evidence() -> Result<(), CoreError> {
        let valid = "{\"smiles\":\"CCO\"}\n".repeat(MIN_VALID_VALUES);
        let invalid = "{\"smiles\":\"C(\"}\n".repeat(MIN_INSPECTED_VALUES);
        let jsonl = valid + &invalid;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(jsonl.as_bytes(), &labelers)?;

        let total = MIN_VALID_VALUES + MIN_INSPECTED_VALUES;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, total);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "$.smiles", total, MIN_VALID_VALUES,)]
        );

        Ok(())
    }

    #[test]
    fn rejects_excessively_nested_json() -> Result<(), CoreError> {
        let depth = 256;
        let json =
            format!("{{\"smiles\":\"CCO\"}}\n{}\"CCO\"{}", "[".repeat(depth), "]".repeat(depth));

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert!(
            matches!(visit.stop, ArtifactStopReason::Error(_)),
            "excessive nesting should return an error"
        );
        assert_eq!(visit.classifications, vec![Classification::new(Smiles, "$.smiles", 1, 1)]);

        Ok(())
    }

    #[test]
    fn handles_large_json_string() -> Result<(), CoreError> {
        let value = "fn example() { let value = 42; }\n".repeat(65_536);
        let json = serde_json::to_string(&value)?;

        let labelers: [&dyn Labeler; 2] = [&SmilesLabeler, &MolecularFormulaLabeler];

        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 1);
        assert_eq!(visit.classifications.len(), 2);

        assert!(
            visit.classifications.iter().all(|c| c.inspected() == 1),
            "both labelers should inspect the complete string once"
        );

        Ok(())
    }

    #[test]
    fn processes_large_jsonl_stream() -> Result<(), CoreError> {
        let records = 100_000;
        let jsonl = "{\"smiles\":\"CCO\"}\n".repeat(records);

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(jsonl.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, records);
        assert_eq!(
            visit.classifications,
            vec![Classification::new(Smiles, "$.smiles", records, records,)]
        );

        Ok(())
    }

    #[test]
    fn rejects_malformed_json_without_evidence() {
        let json = b"{\"smiles\":}";
        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];

        assert!(
            JsonVisitor::visit(&json[..], &labelers).is_err(),
            "malformed input without evidence should return an error"
        );
    }

    #[test]
    fn ignores_non_string_json_values() -> Result<(), CoreError> {
        let json = r#"{
        "smiles": "CCO",
        "boolean": true,
        "negative_integer": -42,
        "positive_integer": 42,
        "float": 3.14,
        "null": null
    }"#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 1);
        assert_eq!(visit.classifications, vec![Classification::new(Smiles, "$.smiles", 1, 1)]);

        Ok(())
    }

    #[test]
    fn ignores_empty_and_whitespace_json_strings() -> Result<(), CoreError> {
        let json = r#"["", " ", "\t", "\n", "CCO", " O "]"#;

        let labelers: [&dyn Labeler; 1] = [&SmilesLabeler];
        let visit = JsonVisitor::visit(json.as_bytes(), &labelers)?;

        assert_eq!(visit.stop, ArtifactStopReason::EndOfInput);
        assert_eq!(visit.records, 6);
        assert_eq!(visit.classifications, vec![Classification::new(Smiles, "$[]", 2, 2)]);

        Ok(())
    }

        #[test]
    #[ignore = "requires DATASETS_JSONL and DATASETS_MODE"]
    fn replay_local_jsonl_slice() -> Result<(), Box<dyn std::error::Error>> {
        use crate::visitor::CountingLabeler;

        let path = std::env::var("DATASETS_JSONL")?;
        let mode = std::env::var("DATASETS_MODE")?;
        let input = std::fs::File::open(path)?;
        let counter = CountingLabeler::new(Smiles, "__probe__");

        let visit = match mode.as_str() {
            "count" => JsonVisitor::visit(input, &[&counter])?,
            "smiles" => JsonVisitor::visit(input, &[&SmilesLabeler])?,
            "formula" => JsonVisitor::visit(input, &[&MolecularFormulaLabeler])?,
            "both" => JsonVisitor::visit(input, &[&SmilesLabeler, &MolecularFormulaLabeler])?,
            _ => return Err("use count, smiles, formula or both".into()),
        };

        assert_eq!(
            visit.stop,
            ArtifactStopReason::EndOfInput,
            "{mode} did not reach EOF after {} records",
            visit.records
        );
        assert!(
            visit.classifications.iter().any(|result| result.inspected() > 0),
            "{mode} inspected no strings in the supplied slice"
        );
        if mode == "count" {
            assert!(counter.calls() > 0, "the control labeler was never called");
        }

        Ok(())
    }
}
