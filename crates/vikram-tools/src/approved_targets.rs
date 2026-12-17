use crate::fs::{lexical_normalize, resolve_workspace_path};
use std::path::{Path, PathBuf};
use vikram_loop::ToolError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedWriteTarget {
    raw_path: String,
    canonical_workspace_root: PathBuf,
    canonical_target: PathBuf,
}

impl ApprovedWriteTarget {
    pub fn bind(raw_path: &str, workspace_root: &Path) -> Result<Self, ToolError> {
        let canonical_workspace_root = canonical_workspace_root(workspace_root);
        let canonical_target = resolve_workspace_path(raw_path, &canonical_workspace_root)?;
        Ok(Self {
            raw_path: raw_path.to_owned(),
            canonical_workspace_root,
            canonical_target,
        })
    }

    pub fn raw_path(&self) -> &str {
        &self.raw_path
    }

    pub fn canonical_target(&self) -> &Path {
        &self.canonical_target
    }

    pub fn revalidate(&self, workspace_root: &Path) -> Result<PathBuf, ToolError> {
        let current_workspace_root = canonical_workspace_root(workspace_root);
        if current_workspace_root != self.canonical_workspace_root {
            return Err(changed_after_approval(format!(
                "workspace root changed from `{}` to `{}`",
                self.canonical_workspace_root.display(),
                current_workspace_root.display()
            )));
        }

        let current_target = resolve_workspace_path(&self.raw_path, workspace_root)
            .map_err(|err| changed_after_approval(err.to_string()))?;
        if current_target != self.canonical_target {
            return Err(changed_after_approval(format!(
                "`{}` changed from `{}` to `{}`",
                self.raw_path,
                self.canonical_target.display(),
                current_target.display()
            )));
        }

        Ok(current_target)
    }
}

fn canonical_workspace_root(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root).unwrap_or_else(|_| lexical_normalize(workspace_root))
}

fn changed_after_approval(reason: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments(format!(
        "approved write target changed after approval: {}",
        reason.into()
    ))
}
