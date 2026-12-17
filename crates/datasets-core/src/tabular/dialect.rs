use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use csv::{ByteRecord, ReaderBuilder};
use regex::RegexSet;

use super::super::{content::ContentType, error::CoreError};

/// Single-byte delimiters supported
const DELIMITERS: [u8; 4] = *b",\t;|";

/// Number of records to use for dialect inference
const SAMPLE_RECORDS: usize = 20;

/// Metadata about the structure of the tabular table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabularDialect {
    /// The delimiter character used for separating columns
    delimiter: u8,
    /// Whether the table includes a header row
    has_headers: bool,
}

/// Evidence collected for one delimiter
#[derive(Debug, Clone, Copy)]
struct CandidateScore {
    /// candidate delimiter
    delimiter: u8,
    /// Most common number of fields per record
    columns: usize,
    /// Number of records with column/field count
    consistent: usize,
    /// Total records sampled
    sampled: usize,
}

impl TabularDialect {
    /// Returns selected delimiter
    #[must_use]
    pub(crate) const fn delimiter(self) -> u8 {
        self.delimiter
    }

    /// Whether first record is a header
    #[must_use]
    pub(crate) const fn has_headers(self) -> bool {
        self.has_headers
    }

    /// Detects the dialect from a potentially truncated sample.
    ///
    /// # Errors
    /// - Returns [`CoreError`] if sampled records cannot be parsed.
    pub(crate) fn detect_sample(data: &[u8], may_be_truncated: bool) -> Result<Self, CoreError> {
        let mut best: Option<CandidateScore> = None;

        for delimiter in DELIMITERS {
            let sample = complete_records(data, delimiter, may_be_truncated)?;

            let Some(candidate) = CandidateScore::sample(sample, delimiter)? else {
                continue;
            };

            if best.is_none_or(|current| candidate.better_than(current)) {
                best = Some(candidate);
            }
        }

        let delimiter = best.map_or(b',', |score| score.delimiter);

        let sample = complete_records(data, delimiter, may_be_truncated)?;

        let has_headers = detect_headers(sample, delimiter)?;

        Ok(Self { delimiter, has_headers })
    }
}

impl CandidateScore {
    /// Evaluates consistency of the candidate delimiter
    ///
    /// # Errors
    /// - Returns [`CoreError`] if the sampled records cannot be parsed
    fn sample(data: &[u8], delimiter: u8) -> Result<Option<Self>, CoreError> {
        let mut reader = ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(data);

        let mut frequencies = BTreeMap::<usize, usize>::new();
        let mut sampled = 0usize;

        for result in reader.byte_records().take(SAMPLE_RECORDS) {
            let record = result?;
            if record.is_empty() {
                continue;
            }
            *frequencies.entry(record.len()).or_default() += 1;
            sampled += 1;
        }

        if sampled < 2 {
            return Ok(None);
        }

        let Some((columns, consistent)) = frequencies
            .into_iter()
            .filter(|(columns, _)| *columns >= 2)
            .max_by_key(|(columns, count)| (*count, *columns))
        else {
            return Ok(None);
        };

        if consistent * 5 < sampled * 4 {
            return Ok(None);
        }
        Ok(Some(Self { delimiter, columns, consistent, sampled }))
    }

    /// Whether current candidate is stronger than another candidate
    #[must_use]
    const fn better_than(self, other: Self) -> bool {
        let ours = self.consistent * other.sampled;
        let theirs = other.consistent * self.sampled;
        ours > theirs || (ours == theirs && self.columns > other.columns)
    }
}

/// Normalizes a header term for evaluation
fn normalize_header(value: &str) -> String {
    value.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// Header terms normalized once for all artifacts.
static HEADER_TERMS: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    ContentType::all_types()
        .iter()
        .flat_map(ContentType::header_terms)
        .map(|term| normalize_header(term))
        .collect()
});

/// Compile the built-in patterns once, preserving regex errors.
static HEADER_PATTERNS: LazyLock<Result<RegexSet, regex::Error>> = LazyLock::new(|| {
    RegexSet::new(ContentType::all_types().iter().flat_map(ContentType::header_patterns).copied())
});

/// Minimum score required to identify a header.
const HEADER_THRESHOLD: usize = 3;
/// Weight assigned to a recognized header term.
const HEADER_TERM_WEIGHT: usize = 3;
/// Weight assigned to a matching header pattern.
const HEADER_PATTERN_WEIGHT: usize = 2;
/// Weight assigned to a textual cell followed by numeric values.
const NUMERIC_COLUMN_WEIGHT: usize = 1;
/// Weight assigned to a scientific datatype transition.
const SCIENTIFIC_COLUMN_WEIGHT: usize = 2;

/// Estimates whether the first record contains column names.
///
/// # Errors
/// - Returns [`CoreError`] if sampled records cannot be parsed.
fn detect_headers(data: &[u8], delimiter: u8) -> Result<bool, CoreError> {
    let mut reader = ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(data);

    let mut records = reader.byte_records();

    let Some(first) = records.next().transpose()? else {
        return Ok(false);
    };

    let subsequent = records.take(SAMPLE_RECORDS - 1).collect::<Result<Vec<_>, _>>()?;

    if subsequent.is_empty() {
        return Ok(false);
    }

    let content_types = ContentType::all_types();

    let header_patterns = HEADER_PATTERNS.as_ref().map_err(Clone::clone)?;

    let mut seen = BTreeSet::new();
    let mut score: usize = 0;

    for (index, cell) in first.iter().enumerate() {
        let Ok(cell) = std::str::from_utf8(cell) else {
            return Ok(false);
        };

        let cell = cell.trim();

        if cell.is_empty() || cell.parse::<f64>().is_ok() || !seen.insert(cell.to_ascii_lowercase())
        {
            return Ok(false);
        }

        let normalized = normalize_header(cell);

        if HEADER_TERMS.contains(&normalized) {
            score += HEADER_TERM_WEIGHT;
            continue;
        }

        if header_patterns.is_match(&normalized) {
            score += HEADER_PATTERN_WEIGHT;
        }

        let values: Vec<&str> = subsequent
            .iter()
            .filter_map(|record| record.get(index))
            .filter_map(|value| std::str::from_utf8(value).ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect();

        if values.len() < 2 {
            continue;
        }

        if values.iter().all(|value| value.parse::<f64>().is_ok()) {
            score += NUMERIC_COLUMN_WEIGHT;
            continue;
        }

        if content_types.iter().any(|content_type| {
            let labeler = content_type.labeler();
            !labeler.is_valid(cell) && values.iter().all(|value| labeler.is_valid(value))
        }) {
            score += SCIENTIFIC_COLUMN_WEIGHT;
        }
    }

    Ok(score >= HEADER_THRESHOLD)
}

/// Returns complete-record prefix of a potentially truncated sample.
///
/// # Errors
/// - Returns [`CoreError`] if sample cannot be parsed.
fn complete_records(
    data: &[u8],
    delimiter: u8,
    may_be_truncated: bool,
) -> Result<&[u8], CoreError> {
    if !may_be_truncated {
        return Ok(data);
    }
    let mut reader = ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(data);

    let mut record = ByteRecord::new();
    let mut complete_end = 0;
    while reader.read_byte_record(&mut record)? {
        let end = usize::try_from(reader.position().byte()).unwrap_or(data.len());
        if end == data.len() {
            break;
        }
        complete_end = end;
    }
    Ok(&data[..complete_end])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use super::*;

    #[test]
    fn detects_named_columns_as_headers() -> Result<(), CoreError> {
        let data = b"smiles,formula\nCCO,C2H6O\nO,H2O\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert_eq!(dialect.delimiter(), b',');
        assert!(dialect.has_headers());
        Ok(())
    }

    #[test]
    fn detects_semicolon_separated_headers() -> Result<(), CoreError> {
        let data = b"name;smiles;formula\nethanol;CCO;C2H6O\nwater;O;H2O\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert_eq!(dialect.delimiter(), b';');
        assert!(dialect.has_headers());
        Ok(())
    }

    #[test]
    fn detects_single_column_header() -> Result<(), CoreError> {
        let data = b"smiles\nCCO\nCCN\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert!(dialect.has_headers());
        Ok(())
    }

    #[test]
    fn detects_numeric_data_without_headers() -> Result<(), CoreError> {
        let data = b"12,34\n56,78\n90,12\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert!(!dialect.has_headers());
        Ok(())
    }

    #[test]
    fn does_not_treat_smiles_values_as_column_headers() -> Result<(), CoreError> {
        let data = b"CCO,C2H6O\nCCN,C2H7N\nO,H2O\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert!(!dialect.has_headers(), "first row contains data, not column names");
        Ok(())
    }

    #[test]
    fn does_not_treat_single_column_smiles_as_header() -> Result<(), CoreError> {
        let data = b"CCO\nCCN\nC1CCCCC1\n";
        let dialect = TabularDialect::detect_sample(data, false)?;

        assert!(!dialect.has_headers(), "first SMILES value is not a header");
        Ok(())
    }

    #[test]
    fn does_not_treat_license_text_as_header() -> Result<(), CoreError> {
        let data = b"Copyright 2026, Example Institute\n\
Permission is hereby granted, free of charge\n\
The software is provided without warranty\n";

        let dialect = TabularDialect::detect_sample(data, false)?;

        assert!(!dialect.has_headers(), "ordinary prose should not be a header");
        Ok(())
    }
    /// Creates CSV data with the specified number of numeric columns.
    fn numeric_columns_csv(columns: usize) -> String {
        let headers =
            (0..columns).map(|index| format!("measurement_{index}")).collect::<Vec<_>>().join(",");

        let values = (0..columns).map(|_| "1").collect::<Vec<_>>().join(",");

        format!("{headers}\n{values}\n{values}\n")
    }

    #[test]
    fn detects_headers_when_score_reaches_threshold() -> Result<(), CoreError> {
        let columns = HEADER_THRESHOLD.div_ceil(NUMERIC_COLUMN_WEIGHT);
        let data = numeric_columns_csv(columns);

        assert!(detect_headers(data.as_bytes(), b',')?);

        Ok(())
    }

    #[test]
    fn does_not_detect_headers_when_score_is_below_threshold() -> Result<(), CoreError> {
        let columns = (HEADER_THRESHOLD - 1) / NUMERIC_COLUMN_WEIGHT;
        let data = numeric_columns_csv(columns);

        assert!(!detect_headers(data.as_bytes(), b',')?);

        Ok(())
    }

    #[test]
    fn detects_headers_using_regex_patterns() -> Result<(), CoreError> {
        let data = b"canonical_smiles_2d\nCCO\nCCN\n";

        assert!(detect_headers(data, b',')?);

        Ok(())
    }

    #[test]
    fn cached_headers_keep_per_artifact_decisions_independent() -> Result<(), CoreError> {
        for _ in 0..2 {
            assert!(detect_headers(b"Canonical-SMILES\nCCO\nCCN\n", b',')?, "term missed");
            assert!(detect_headers(b"canonical_smiles_2d\nCCO\nCCN\n", b',')?, "pattern missed");
            assert!(!detect_headers(b"CCO\nCCN\nO\n", b',')?, "data became a header");
        }
        Ok(())
    }

    #[test]
    fn does_not_match_unrelated_column_names() -> Result<(), CoreError> {
        let data = b"smiles_similarity\n0.9\n0.8\n";

        assert!(!detect_headers(data, b',')?);

        Ok(())
    }

    #[test]
    fn detects_remaining_supported_delimiters() -> Result<(), CoreError> {
        for delimiter in *b"\t|" {
            let separator = char::from(delimiter);

            let data = format!("name{separator}smiles\nethanol{separator}CCO\nwater{separator}O\n");

            let dialect = TabularDialect::detect_sample(data.as_bytes(), false)?;

            assert_eq!(dialect.delimiter(), delimiter);
            assert!(dialect.has_headers());
        }

        Ok(())
    }

    #[test]
    fn recognizes_normalized_header_variations() -> Result<(), CoreError> {
        for header in
            ["CanonicalSMILES", "CANONICAL_SMILES", "canonical-smiles", "Canonical SMILES"]
        {
            let data = format!("{header}\nCCO\nCCN\n");

            assert!(detect_headers(data.as_bytes(), b',')?, "failed to recognize header: {header}");
        }

        Ok(())
    }

    #[test]
    fn handles_empty_dialect_sample() -> Result<(), CoreError> {
        let dialect = TabularDialect::detect_sample(b"", false)?;

        assert_eq!(dialect.delimiter(), b',');
        assert!(!dialect.has_headers());

        Ok(())
    }

    #[test]
    fn preserves_single_record_without_header() -> Result<(), CoreError> {
        let dialect = TabularDialect::detect_sample(b"CCO", false)?;

        assert!(!dialect.has_headers());

        Ok(())
    }

    #[test]
    fn prefers_more_consistent_delimiter() {
        let consistent =
            CandidateScore { delimiter: b',', columns: 3, consistent: 10, sampled: 10 };

        let inconsistent =
            CandidateScore { delimiter: b';', columns: 5, consistent: 8, sampled: 10 };

        assert!(consistent.better_than(inconsistent));
        assert!(!inconsistent.better_than(consistent));
    }

    #[test]
    fn prefers_more_columns_when_consistency_is_equal() {
        let narrow = CandidateScore { delimiter: b',', columns: 2, consistent: 5, sampled: 5 };

        let wide = CandidateScore { delimiter: b';', columns: 4, consistent: 10, sampled: 10 };

        assert!(wide.better_than(narrow));
        assert!(!narrow.better_than(wide));
        assert!(!wide.better_than(wide));
    }

    #[test]
    fn rejects_invalid_utf8_in_header() -> Result<(), CoreError> {
        let data = b"smiles,\xff\xfe\nCCO,1\nCCN,2\n";

        assert!(!detect_headers(data, b',')?);

        Ok(())
    }
}
