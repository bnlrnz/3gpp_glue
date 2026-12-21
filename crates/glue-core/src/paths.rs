//! Lexical path containment helpers.
//!
//! These helpers reject traversal and escape attempts before any filesystem
//! access. They are intentionally lexical: symlink containment is the caller's
//! responsibility if a path may traverse untrusted symlinks.

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// Errors from path containment checks.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathError {
    #[error("path must not be empty")]
    EmptyPath,

    #[error("path {0:?} must be relative to its root")]
    AbsoluteNotAllowed(PathBuf),

    #[error("path {0:?} contains a parent-directory (`..`) component")]
    ParentTraversal(PathBuf),

    #[error("path {path:?} is outside root {root:?}")]
    OutsideRoot { path: PathBuf, root: PathBuf },
}

/// Joins a relative candidate below `root`, rejecting absolute paths and any
/// parent-directory (`..`) component.
pub fn contained_join(root: &Path, candidate: &Path) -> Result<PathBuf, PathError> {
    if root.as_os_str().is_empty() || candidate.as_os_str().is_empty() {
        return Err(PathError::EmptyPath);
    }

    if candidate.is_absolute() {
        return Err(PathError::AbsoluteNotAllowed(candidate.to_path_buf()));
    }

    for component in candidate.components() {
        match component {
            Component::ParentDir => {
                return Err(PathError::ParentTraversal(candidate.to_path_buf()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(PathError::AbsoluteNotAllowed(candidate.to_path_buf()));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }

    Ok(root.join(candidate))
}

/// Checks that `path` is lexically contained below `root` and returns it.
///
/// `path` must share the absolute/relative nature of `root`, must not contain
/// any parent-directory (`..`) component, and after stripping `root` must not
/// escape it. Symlinks are not resolved.
pub fn ensure_under(root: &Path, path: &Path) -> Result<PathBuf, PathError> {
    if root.as_os_str().is_empty() || path.as_os_str().is_empty() {
        return Err(PathError::EmptyPath);
    }

    if path.is_absolute() != root.is_absolute() {
        return Err(PathError::OutsideRoot {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }

    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(PathError::ParentTraversal(path.to_path_buf()));
    }

    let relative = path
        .strip_prefix(root)
        .map_err(|_| PathError::OutsideRoot {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        })?;

    // Defense in depth: strip_prefix should already have removed root, but a
    // relative prefix with a parent component must never be accepted.
    if relative.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(PathError::OutsideRoot {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
        });
    }

    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contained_join_allows_nested_relative_path() {
        let root = Path::new("/var/lib/glue/specs");
        assert_eq!(
            contained_join(root, Path::new("archive/33/33.328.pdf")).unwrap(),
            PathBuf::from("/var/lib/glue/specs/archive/33/33.328.pdf")
        );
        assert_eq!(
            contained_join(root, Path::new("./archive/file.pdf")).unwrap(),
            PathBuf::from("/var/lib/glue/specs/./archive/file.pdf")
        );
    }

    #[test]
    fn contained_join_rejects_parent_traversal() {
        let root = Path::new("/var/lib/glue/specs");
        assert_eq!(
            contained_join(root, Path::new("../secret")),
            Err(PathError::ParentTraversal(PathBuf::from("../secret")))
        );
        assert_eq!(
            contained_join(root, Path::new("archive/../../secret")),
            Err(PathError::ParentTraversal(PathBuf::from(
                "archive/../../secret"
            )))
        );
    }

    #[test]
    fn contained_join_rejects_absolute_and_empty_paths() {
        let root = Path::new("/var/lib/glue/specs");
        assert_eq!(
            contained_join(root, Path::new("/etc/passwd")),
            Err(PathError::AbsoluteNotAllowed(PathBuf::from("/etc/passwd")))
        );
        assert_eq!(
            contained_join(root, Path::new("")),
            Err(PathError::EmptyPath)
        );
        assert_eq!(
            contained_join(Path::new(""), Path::new("file")),
            Err(PathError::EmptyPath)
        );
    }

    #[test]
    fn ensure_under_accepts_nested_and_rejects_escapes() {
        let root = Path::new("/var/lib/glue/scas");
        assert_eq!(
            ensure_under(root, Path::new("/var/lib/glue/scas/reports/ais.md")).unwrap(),
            PathBuf::from("/var/lib/glue/scas/reports/ais.md")
        );
        assert_eq!(
            ensure_under(root, Path::new("/var/lib/glue/scas/../scas.db")),
            Err(PathError::ParentTraversal(PathBuf::from(
                "/var/lib/glue/scas/../scas.db"
            )))
        );
        assert_eq!(
            ensure_under(root, Path::new("/var/lib/glue/other/scas.db")),
            Err(PathError::OutsideRoot {
                path: PathBuf::from("/var/lib/glue/other/scas.db"),
                root: root.to_path_buf(),
            })
        );
        assert_eq!(
            ensure_under(root, Path::new("/var/lib/glue/scas-extra/file")),
            Err(PathError::OutsideRoot {
                path: PathBuf::from("/var/lib/glue/scas-extra/file"),
                root: root.to_path_buf(),
            })
        );
        assert_eq!(
            ensure_under(root, Path::new("relative/file")),
            Err(PathError::OutsideRoot {
                path: PathBuf::from("relative/file"),
                root: root.to_path_buf(),
            })
        );
    }
}
