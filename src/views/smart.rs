use std::path::{Path, PathBuf};

use crate::smart::ComplianceReport;
use crate::smart::validator::validate_smart_workspace;
use crate::storage::RepoLayout;
use crate::storage::tree::TreeNode;
use crate::views::bids::BidsStandard;
use crate::views::brats::BratsStandard;
use crate::views::dicom::DicomStandard;
use crate::views::projection::project_smart_tree;
use crate::views::traits::{
    ConversionReport, ConvertContext, InternalStandard, InternalViewStandard, ProjectedEntry,
    Standard, StandardId, copy_dir_recursive,
};

pub struct SmartStandard;

impl Standard for SmartStandard {
    fn id(&self) -> StandardId {
        StandardId::Internal(InternalStandard::Smart)
    }

    fn name(&self) -> &str {
        "SMART"
    }

    fn is_on_standard(
        &self,
        workspace_root: &Path,
        candidate_files: &[PathBuf],
    ) -> Result<ComplianceReport, String> {
        Ok(validate_smart_workspace(workspace_root, candidate_files))
    }

    /// SMART -> SMART: preserves uploaded NIfTI versions verbatim (NIfTI-1 stays NIfTI-1, NIfTI-2 stays NIfTI-2).
    fn to_smart(
        &self,
        src_dir: &Path,
        dst_smart_dir: &Path,
        _ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        let count = if src_dir == dst_smart_dir {
            0
        } else {
            copy_dir_recursive(src_dir, dst_smart_dir)
                .map_err(|e| format!("SMART copy failed: {e}"))?
        };
        Ok(ConversionReport {
            from_standard: "SMART".to_string(),
            to_standard: "SMART".to_string(),
            files_written: count,
            skipped_unmaterialized: 0,
            warnings: Vec::new(),
        })
    }

    fn from_smart(
        &self,
        src_smart_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        self.to_smart(src_smart_dir, dst_dir, ctx)
    }

    fn project_paths(
        &self,
        layout: &RepoLayout,
        smart_tree: &TreeNode,
    ) -> Result<Vec<ProjectedEntry>, String> {
        project_smart_tree(layout, smart_tree)
    }
}

impl InternalViewStandard for SmartStandard {
    fn to_dicom(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        DicomStandard.from_smart(src_dir, dst_dir, ctx)
    }

    fn to_bids(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        BidsStandard.from_smart(src_dir, dst_dir, ctx)
    }

    fn to_brats(
        &self,
        src_dir: &Path,
        dst_dir: &Path,
        ctx: &ConvertContext<'_>,
    ) -> Result<ConversionReport, String> {
        BratsStandard.from_smart(src_dir, dst_dir, ctx)
    }
}
