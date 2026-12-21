use std::path::{Path, PathBuf};

use crate::infra::error::{CaduceusError, CaduceusResult};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Lexically normalize an absolute path: resolve `.` and `..`
/// components without touching the filesystem. Returns `None` for
/// relative paths or paths that attempt to escape above the root.
pub(super) fn lexical_normalize(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // Tried to escape above the root.
                    return None;
                }
            }
            Component::Normal(_) => out.push(comp.as_os_str()),
        }
    }
    Some(out)
}

/// Reject two daemon-declared host paths that are equal or nested
/// (either direction). `left`/`right` are human-readable labels used
/// in the conflict detail.
pub(super) fn check_disjoint(
    left: &Path,
    right: &Path,
    left_label: &str,
    right_label: &str,
) -> CaduceusResult<()> {
    if left == right || left.starts_with(right) || right.starts_with(left) {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "{left_label} {} and {right_label} {} must be disjoint host \
                 paths (the old double-RW mount bug: each mount needs a \
                 distinct host path)",
                left.display(),
                right.display(),
            ),
        });
    }
    Ok(())
}
