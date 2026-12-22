//! Outlines requirements for implementing labeling for dataset fields

use super::ContentType;

/// Trait for labeling and returning data types
pub trait Labeler: Sync {
    /// Scientific content detected by this labeler
    fn content_type(&self) -> ContentType;
    /// Returns whether value is valid instance of content type
    fn is_valid(&self, value: &str) -> bool;
}
