//! The directory that `EPISCIENCE_CLAUDE_WORKDIR` names, in which each
//! `claude -p` call gets its private working directory.
//!
//! Whoever can write to it, or to a directory above it, could put files where
//! the CLI looks for its configuration, or replace a call's directory. So it is
//! used only while nobody but root and the worker's user can.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The variable that names the directory.
pub const WORKDIR_VAR: &str = "EPISCIENCE_CLAUDE_WORKDIR";

/// The check at the worker's start, over the variable's value (`None` or empty
/// is unset, and passes): [`safe_workdir`], and that the worker can create a
/// directory in it. The error names the variable and what is wrong.
pub fn check_at_start(value: Option<String>) -> Result<(), String> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let dir = safe_workdir(Path::new(&value))?;
    // Creating one decides, whatever makes a directory read-only.
    tempfile::Builder::new()
        .prefix("episcience-claude-")
        .tempdir_in(&dir)
        .and_then(tempfile::TempDir::close)
        .map_err(|e| {
            refusal(&format!(
                "the worker cannot write to {}: {e}",
                dir.display()
            ))
        })
}

/// `dir` with its symbolic links resolved, if it is a directory that only root
/// or this process's user can change: it and every directory above it are owned
/// by one of the two and not writable by group or others. A directory above it
/// may be writable by all when root owns it and it is sticky, as `/tmp` is.
///
/// A few `stat` calls, so it runs before each call too.
pub(crate) fn safe_workdir(dir: &Path) -> Result<PathBuf, String> {
    let real = dir
        .canonicalize()
        .map_err(|e| refusal(&format!("cannot open {}: {e}", dir.display())))?;
    let user = rustix::process::geteuid().as_raw();
    for part in real.ancestors() {
        let meta = part
            .metadata()
            .map_err(|e| refusal(&format!("cannot open {}: {e}", part.display())))?;
        if !meta.is_dir() {
            return Err(refusal(&format!("{} is not a directory", part.display())));
        }
        if let Some(fault) = fault(meta.uid(), meta.mode(), user, part != real) {
            return Err(refusal(&format!("{} is {fault}", part.display())));
        }
    }
    Ok(real)
}

/// Why a directory with this owner and mode is not safe for `user`; `above`
/// when it is not the configured one but one above it.
fn fault(owner: u32, mode: u32, user: u32, above: bool) -> Option<String> {
    const STICKY: u32 = 0o1000;
    if owner != 0 && owner != user {
        return Some(format!(
            "owned by user {owner}, neither root nor the worker's user {user}"
        ));
    }
    let shared_by_root = above && owner == 0 && mode & STICKY != 0;
    (mode & 0o022 != 0 && !shared_by_root).then(|| {
        format!(
            "writable by its group or by others (mode {:o})",
            mode & 0o7777
        )
    })
}

fn refusal(what: &str) -> String {
    format!(
        "{WORKDIR_VAR} cannot be used: {what}. It must name an existing directory that the \
         worker can write to and that, with every directory above it, only root or the \
         worker's user can change"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn make(dir: &Path, mode: u32) -> String {
        std::fs::create_dir_all(dir).unwrap();
        chmod(dir, mode);
        dir.display().to_string()
    }

    fn chmod(dir: &Path, mode: u32) {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn check(value: &str) -> Result<(), String> {
        check_at_start(Some(value.to_string()))
    }

    /// Every refused shape, by what the message says; it names the variable.
    #[test]
    fn refuses_a_directory_that_others_can_change() {
        let base = tempfile::tempdir().unwrap();
        // The system's temporary directory above it is root's and sticky.
        let root = base.path().canonicalize().unwrap();
        make(&root, 0o700);
        let file = root.join("file");
        std::fs::write(&file, "").unwrap();
        let open = make(&root.join("open"), 0o777);
        let below = make(&root.join("open/private"), 0o700);
        symlink(&below, root.join("link")).unwrap();
        for (value, want) in [
            (format!("{}/absent", root.display()), "cannot open"),
            (file.display().to_string(), "is not a directory"),
            (open.clone(), "/open is writable by its group or by others"),
            (make(&root.join("group"), 0o770), "(mode 770)"),
            (make(&root.join("others"), 0o702), "(mode 702)"),
            // Sticky helps only above it, not where the calls' directories go.
            (make(&root.join("sticky"), 0o1777), "(mode 1777)"),
            (below, "/open is writable"),
            (root.join("link").display().to_string(), "/open is writable"),
        ] {
            let err = check(&value).expect_err(&value);
            assert!(err.starts_with(WORKDIR_VAR), "{err}");
            assert!(err.contains(want), "{value}: {err}");
        }
        // Root can write to it all the same.
        if !rustix::process::geteuid().is_root() {
            let err = check(&make(&root.join("fixed"), 0o500)).unwrap_err();
            assert!(err.contains("the worker cannot write to"), "{err}");
        }
    }

    #[test]
    fn accepts_a_private_directory_and_an_unset_variable() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        make(&root, 0o755);
        let good = make(&root.join("good"), 0o700);
        symlink(&good, root.join("link")).unwrap();
        let link = root.join("link");
        assert_eq!(check(&good), Ok(()));
        assert_eq!(check(&link.display().to_string()), Ok(()));
        assert_eq!(safe_workdir(&link), Ok(good.clone().into()));
        let left = std::fs::read_dir(&good).unwrap().count();
        assert_eq!(left, 0, "the check leaves nothing behind");
        assert_eq!(check_at_start(None), Ok(()));
        assert_eq!(check(""), Ok(()));
    }

    /// Owners that a test cannot set: 7 is the worker, 8 another user.
    #[test]
    fn only_root_and_the_worker_may_own_a_directory() {
        for (owner, mode, above, ok) in [
            (0, 0o755, true, true),
            (0, 0o755, false, true),
            (7, 0o700, true, true),
            (7, 0o700, false, true),
            (8, 0o700, true, false),
            (8, 0o755, false, false),
            (8, 0o1777, true, false),
            (0, 0o1777, true, true),
            (0, 0o1777, false, false),
            (0, 0o777, true, false),
            (7, 0o1777, true, false),
            (7, 0o1770, true, false),
        ] {
            let found = fault(owner, mode, 7, above);
            assert_eq!(found.is_none(), ok, "{owner} {mode:o} {above}: {found:?}");
        }
    }
}
