//! SMART v0.1.0-rc specification engine: path schema, hierarchical metadata inheritance,
//! cross-level relations, `+1D` segmentation & PL0 composite algebra, validation, DICOM UIDs,
//! and multi-source mixing/harmonization.

pub mod meta;
pub mod mix;
pub mod pl0;
pub mod relations;
pub mod schema;
pub mod segmentation;
pub mod uid;
pub mod validator;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// A single structured compliance violation returned by `is_on_standard`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComplianceViolation {
    pub code: String,
    pub path: PathBuf,
    pub rule: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ComplianceViolation {
    pub fn new(
        code: impl Into<String>,
        path: impl Into<PathBuf>,
        rule: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            path: path.into(),
            rule: rule.into(),
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Result of running `Standard::is_on_standard` against candidate files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComplianceReport {
    pub standard: String,
    pub compliant: bool,
    pub violations: Vec<ComplianceViolation>,
    #[serde(default)]
    pub warnings: Vec<ComplianceViolation>,
    pub checked_files: usize,
}

impl ComplianceReport {
    pub fn ok(standard: impl Into<String>, checked_files: usize) -> Self {
        Self {
            standard: standard.into(),
            compliant: true,
            violations: Vec::new(),
            warnings: Vec::new(),
            checked_files,
        }
    }

    pub fn from_violations(
        standard: impl Into<String>,
        checked_files: usize,
        violations: Vec<ComplianceViolation>,
        warnings: Vec<ComplianceViolation>,
    ) -> Self {
        let compliant = violations.is_empty();
        Self {
            standard: standard.into(),
            compliant,
            violations,
            warnings,
            checked_files,
        }
    }

    /// Format a clear human-readable violation report explaining every reason staging failed.
    pub fn format_human(&self) -> String {
        if self.compliant {
            return format!(
                "Standard '{}' check passed ({} files checked).",
                self.standard, self.checked_files
            );
        }
        let mut out = format!(
            "Standard '{}' compliance check FAILED ({} violation(s) across {} checked file(s)):\n",
            self.standard,
            self.violations.len(),
            self.checked_files
        );
        for (i, v) in self.violations.iter().enumerate() {
            out.push_str(&format!(
                "  {}. [{}] {} — {} ({})\n",
                i + 1,
                v.code,
                v.path.display(),
                v.message,
                v.rule
            ));
            if let Some(ref hint) = v.hint {
                out.push_str(&format!("     Hint: {hint}\n"));
            }
        }
        out
    }
}

impl fmt::Display for ComplianceReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_human())
    }
}
