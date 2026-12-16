//! Core library for working with datasets

/// Module for classifying data
mod classification;
/// Classifies an artifact
mod classifier;
/// Module for handling dataset content
mod content;
/// Error handling
mod error;
/// JSON data traversal and inspection.
mod json;
/// Labeling dataset item requirements
mod labeler;
/// Built-in scientific content labelers.
mod labels;
/// Parquet data traversal and inspection.
mod parquet;
/// Tabular data traversal and inspection.
mod tabular;
/// Defines visitor functionality
mod visitor;

pub use classification::Classification;
pub use classifier::{ArtifactFormat, ArtifactInput, Classifier, classify_artifact};
pub use content::ContentType;
pub use error::CoreError;
pub use labeler::Labeler;
pub use parquet::{ParquetInput, ParquetVisitor};
pub use visitor::{ArtifactStopReason, Visit, Visitor};
