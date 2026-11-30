//! Recursive ReFS directory walk.
//!
//! `FSCTL_ENUM_USN_DATA` is unsupported on ReFS, so a full build enumerates the
//! directory tree with `FileIdExtdDirectoryInfo`, which yields the 128-bit
//! `FILE_ID_128` for every entry. The USN journal is then used only to catch up
//! changes that happened while the walk was running.

use crate::win32_ntfs::{DirectoryHandle, FileId128, NtfsError};

/// Walks `drive` from its root, invoking `on_entry(id, parent_id, name, is_dir)`.
///
/// Reparse-point directories are reported but not descended into, so junctions
/// and symlinks cannot create cycles. Access-denied subdirectories are skipped.
pub fn walk<F>(drive: char, mut on_entry: F) -> Result<(), NtfsError>
where
    F: FnMut(FileId128, FileId128, &str, bool),
{
    let root_path = format!("{drive}:\\");
    let root_id = DirectoryHandle::open(&root_path)?.file_id()?;
    let mut stack = vec![(root_path, root_id)];
    let mut buf = vec![0u8; 64 * 1024];

    while let Some((path, dir_id)) = stack.pop() {
        let dir = match DirectoryHandle::open(&path) {
            Ok(dir) => dir,
            // Some system directories deny listing even to administrators.
            Err(NtfsError::AccessDenied(_)) => continue,
            Err(e) => return Err(e),
        };

        while let Some(entries) = dir.read_directory_batch(&mut buf)? {
            for entry in entries {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                let is_dir = entry.is_dir();
                on_entry(entry.file_id, dir_id, &entry.name, is_dir);

                if is_dir && !entry.is_reparse_point() {
                    stack.push((format!("{path}\\{}", entry.name), entry.file_id));
                }
            }
        }
    }

    Ok(())
}
