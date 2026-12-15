use std::{fmt, str::FromStr};

use strum::VariantArray;

use super::CoreError;
use crate::{
    labeler::Labeler,
    labels::{MolecularFormulaLabeler, SmilesLabeler},
};

/// Scientific content type that may be detected within a dataset.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, VariantArray)]
#[non_exhaustive]
pub enum ContentType {
    /// [SMILES](https://en.wikipedia.org/wiki/Simplified_Molecular_Input_Line_Entry_System) representation
    Smiles,
    /// [Molecular Formula](https://en.wikipedia.org/wiki/Chemical_formula)
    MolecularFormula,
}

impl ContentType {
    /// Returns all supported scientific content types
    #[must_use]
    pub fn all_types() -> Vec<Self> {
        Self::VARIANTS.to_vec()
    }
    /// Returns the `Labeler` implementation associated with the content type.
    #[must_use]
    pub fn labeler(&self) -> &'static dyn Labeler {
        match self {
            Self::MolecularFormula => &MolecularFormulaLabeler,
            Self::Smiles => &SmilesLabeler,
        }
    }
    /// Returns a list of possible headers for header identification
    #[must_use]
    pub const fn header_terms(&self) -> &[&'static str] {
        match self {
            Self::Smiles => smiles_terms(),
            Self::MolecularFormula => molecular_formula_terms(),
        }
    }
    /// Returns regular expressions for additional header identification.
    #[must_use]
    pub const fn header_patterns(&self) -> &[&'static str] {
        match self {
            Self::Smiles => smiles_header_patterns(),
            Self::MolecularFormula => molecular_formula_header_patterns(),
        }
    }
}

/// Returns regex patterns for SMILES headers.
const fn smiles_header_patterns() -> &'static [&'static str] {
    &[
        // Qualified SMILES names with dimensional suffixes.
        r"^(?:canonical|isomeric|standard|standardized|normalized|nonisomeric|connectivity)?smiles(?:2d|3d)$",
        // ChEMBL nested structure field.
        r"^moleculestructurescanonicalsmilesconnectivity$",
    ]
}

/// Returns regex patterns for molecular formula headers.
const fn molecular_formula_header_patterns() -> &'static [&'static str] {
    &[
        // Qualified molecular formula names and common suffix variations.
        r"^(?:molecular|chemical|empirical|sum|gross|hill|elemental|isotopic|monoisotopic)?formula(?:hill|exact|isotopic)$",
    ]
}

/// Returns a list of SMILES header terms.
const fn smiles_terms() -> &'static [&'static str] {
    &[
        "smiles",
        "smi",
        "smiles_string",
        "smiles_notation",
        "smiles_representation",
        "smiles_code",
        "canonical_smiles",
        "smiles_canonical",
        "isomeric_smiles",
        "smiles_isomeric",
        "non_isomeric_smiles",
        "connectivity_smiles",
        "standard_smiles",
        "standardized_smiles",
        "normalized_smiles",
        "canonicalized_smiles",
        "original_smiles",
        "raw_smiles",
        "input_smiles",
        "output_smiles",
        "parent_smiles",
        "neutral_smiles",
        "charged_smiles",
        "tautomer_smiles",
        "kekule_smiles",
        "aromatic_smiles",
        "stereo_smiles",
        "achiral_smiles",
        "chiral_smiles",
        "explicit_smiles",
        "molecule_smiles",
        "molecular_smiles",
        "compound_smiles",
        "chemical_smiles",
        "structure_smiles",
        "structure_smiles_2d",
        "ligand_smiles",
        "ligand_smi",
        "drug_smiles",
        "metabolite_smiles",
        "substrate_smiles",
        "product_smiles",
        "reactant_smiles",
        "fragment_smiles",
        "scaffold_smiles",
        "reference_smiles",
        "predicted_smiles",
        "generated_smiles",
        "annotated_smiles",
        "rdkit_smiles",
        "pubchem_smiles",
        "chembl_smiles",
        "chebi_smiles",
        "hmdb_smiles",
        "simplified_molecular_input_line_entry_system",
    ]
}

/// Returns a list of molecular formula header terms.
const fn molecular_formula_terms() -> &'static [&'static str] {
    &[
        "formula",
        "mol_formula",
        "molformula",
        "molecular_formula",
        "chemical_formula",
        "sum_formula",
        "gross_formula",
        "hill_formula",
        "hill_system_formula",
        "neutral_formula",
        "neutral_molecular_formula",
        "charged_formula",
        "ion_formula",
        "ionic_formula",
        "elemental_formula",
        "elemental_composition",
        "atomic_composition",
        "empirical_formula",
        "exact_formula",
        "isotopic_formula",
        "monoisotopic_formula",
        "canonical_formula",
        "standard_formula",
        "standardized_formula",
        "normalized_formula",
        "original_formula",
        "raw_formula",
        "parent_formula",
        "compound_formula",
        "compound_molecular_formula",
        "structure_formula",
        "structure_molecular_formula",
        "metabolite_formula",
        "ligand_formula",
        "drug_formula",
        "fragment_formula",
        "precursor_formula",
        "substrate_formula",
        "product_formula",
        "reactant_formula",
        "reference_formula",
        "predicted_formula",
        "calculated_formula",
        "computed_formula",
        "annotated_formula",
        "assigned_formula",
        "proposed_formula",
        "full_molformula",
        "pubchem_molecular_formula",
        "chembl_molecular_formula",
        "chebi_formula",
        "hmdb_formula",
    ]
}

impl fmt::Display for ContentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Smiles => f.write_str("smiles"),
            Self::MolecularFormula => f.write_str("molecular formula"),
        }
    }
}

impl FromStr for ContentType {
    type Err = CoreError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smiles" => Ok(Self::Smiles),

            "molecular-formula" | "molecular_formula" | "molecular formula" => {
                Ok(Self::MolecularFormula)
            }

            _ => Err(CoreError::ParseContentTypeError { value: value.to_owned() }),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_panics_doc)]

    use super::ContentType;

    #[test]
    fn parses_content_types() {
        assert!(matches!("smiles".parse::<ContentType>(), Ok(ContentType::Smiles)));

        assert!(matches!(
            "molecular_formula".parse::<ContentType>(),
            Ok(ContentType::MolecularFormula)
        ));

        assert!(
            "bullshit".parse::<ContentType>().is_err(),
            "unsupported content types should fail parsing"
        );
    }

    /// # Errors
    /// - Will return `CoreError` if unable to parse values
    #[test]
    fn content_types_round_trip() -> Result<(), crate::CoreError> {
        for content_type in ContentType::all_types() {
            assert_eq!(content_type.to_string().parse::<ContentType>()?, content_type);
        }

        Ok(())
    }
}
