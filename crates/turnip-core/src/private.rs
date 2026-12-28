//! Private state-directory and state-file creation helpers.
//!
//! Session files, prompt history, transcripts, and command-output spills may
//! contain source code, commands, or secrets. On Unix their directories are
//! created `0700` and files `0600`, with existing targets tightened on use so
//! state written by older versions migrates to private permissions.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(unix)]
fn set_dir_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(unix)]
fn set_file_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// Create `path` and any missing parents with private permissions. Existing
/// turnip state directories are tightened to `0700` as they are used.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        set_dir_mode(path);
        if let Some(root) = crate::config::state_dir()
            && path.starts_with(&root)
        {
            let mut current = Some(path);
            while let Some(dir) = current {
                set_dir_mode(dir);
                if dir == root {
                    break;
                }
                current = dir.parent();
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Create a parent directory for a user-chosen path: new components get
/// private permissions, but an existing directory outside turnip state is
/// left untouched.
pub(crate) fn ensure_private_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    let under_state = crate::config::state_dir().is_some_and(|root| parent.starts_with(root));
    if under_state {
        return ensure_private_dir(parent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)
    }
}

fn private_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.mode(0o600);
        options
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
    }
}

/// Open `path` for appending, creating it `0600` and tightening an existing
/// file to `0600`.
pub(crate) fn open_private_append(path: &Path) -> io::Result<File> {
    let file = private_options().create(true).append(true).open(path)?;
    #[cfg(unix)]
    set_file_mode(path);
    Ok(file)
}

/// Create or truncate `path` as a private `0600` file and open it for writing.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    let file = private_options()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    #[cfg(unix)]
    set_file_mode(path);
    Ok(file)
}

/// Create or truncate `path` as a private `0600` file opened for read/write.
pub(crate) fn create_private_read_write(path: &Path) -> io::Result<File> {
    let file = private_options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    #[cfg(unix)]
    set_file_mode(path);
    Ok(file)
}
