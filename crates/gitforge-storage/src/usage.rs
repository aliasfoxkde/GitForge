//! Disk-usage accounting for storage roots.
//!
//! G1 (hill-climb) exports per-root bytes so operators can see how much disk
//! each storage surface (artifacts, cache, job logs, workspaces) consumes and
//! so G3's retention caps have a measurable signal. The walk is metadata-only
//! — it never reads file contents — and skips symlinks so a link loop or a
//! link into another filesystem cannot inflate the count or hang the walk.
//!
//! Callers that run on an async runtime should do the walk inside
//! `spawn_blocking`: a large root means many `stat` calls, and a periodic
//! gauge refresh must not stall a worker thread.

use std::path::Path;

/// Sum the sizes of every regular file under `root`, in bytes.
///
/// Returns `0` when `root` does not exist or cannot be read. Symlinks are not
/// followed (neither the link itself nor its target is counted); directories
/// contribute `0`. An unreadable entry is skipped rather than aborting the
/// walk, so one permission-denied subtree cannot blank the whole gauge.
pub fn disk_usage_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // A missing or unreadable directory contributes nothing; the gauge
        // simply reports the bytes that are reachable.
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            // `file_type` reads the dirent type without an extra stat and
            // without following symlinks, which is exactly the guard we need.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn sums_files_across_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_file(&root.join("a.bin"), 100);
        write_file(&root.join("sub/b.bin"), 250);
        write_file(&root.join("sub/deep/c.bin"), 50);
        // Directories themselves contribute nothing.
        assert_eq!(disk_usage_bytes(root), 400);
    }

    #[test]
    fn missing_root_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert_eq!(disk_usage_bytes(&missing), 0);
    }

    #[test]
    fn empty_root_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(disk_usage_bytes(dir.path()), 0);
    }

    #[test]
    fn symlinks_are_not_followed_or_counted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_file(&root.join("real.bin"), 100);
        // A symlink to the real file must not double-count it, and a symlink
        // loop must not hang the walk.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("real.bin"), root.join("link.bin")).unwrap();
            std::os::unix::fs::symlink(root, root.join("loop")).unwrap();
        }
        #[cfg(not(unix))]
        {
            // Without symlink support the walk still must not panic.
            let _ = fs::remove_dir_all(root);
        }
        #[cfg(unix)]
        assert_eq!(disk_usage_bytes(root), 100);
    }
}
