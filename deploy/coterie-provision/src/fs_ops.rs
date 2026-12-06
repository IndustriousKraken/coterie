use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub trait FileSystem {
    fn read_to_string(&self, path: &Path) -> Result<String>;
    fn write(&self, path: &Path, contents: &[u8]) -> Result<()>;
    fn append(&self, path: &Path, contents: &[u8]) -> Result<()>;
    fn create_dir_all(&self, path: &Path) -> Result<()>;
    fn chmod(&self, path: &Path, mode: u32) -> Result<()>;
    fn chown(&self, path: &Path, user: &str, group: &str) -> Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn is_file(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether `path` itself is a symbolic link. [`is_file`](Self::is_file)
    /// and [`is_dir`](Self::is_dir) answer for what a link points at.
    fn is_symlink(&self, path: &Path) -> bool;
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    fn remove_file(&self, path: &Path) -> Result<()>;
    fn remove_dir_all(&self, path: &Path) -> Result<()>;
    /// Copy a single file's contents (and permission bits) from `from`
    /// to `to`. Unlike [`rename`](Self::rename) this works across
    /// filesystems/mount points — the update flow stages downloads in a
    /// temp dir that may be on a different device than `/opt/coterie`.
    ///
    /// `to` is replaced, never written through: if a symlink is sitting
    /// at that name, the link is what gets replaced and its target is
    /// left alone. The update runs as root over a tree that an earlier
    /// release left writable by the service account.
    fn copy_file(&self, from: &Path, to: &Path) -> Result<()>;
    /// Recursively copy a directory tree from `from` into `to`,
    /// creating `to` if needed.
    fn copy_dir_all(&self, from: &Path, to: &Path) -> Result<()>;
    /// The immediate children of `path` as full paths, sorted. Callers
    /// guard with [`is_dir`](Self::is_dir) — a missing or unreadable
    /// directory is an error, not an empty listing.
    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>>;
}

pub struct RealFs;

impl RealFs {
    pub fn new() -> Self {
        Self
    }
}

impl Default for RealFs {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSystem for RealFs {
    fn read_to_string(&self, path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
    }

    fn write(&self, path: &Path, contents: &[u8]) -> Result<()> {
        std::fs::write(path, contents)
            .with_context(|| format!("failed to write {}", path.display()))
    }

    fn append(&self, path: &Path, contents: &[u8]) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .with_context(|| format!("failed to open {} for append", path.display()))?;
        f.write_all(contents)
            .with_context(|| format!("failed to append to {}", path.display()))?;
        Ok(())
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        std::fs::create_dir_all(path)
            .with_context(|| format!("failed to create directory {}", path.display()))
    }

    fn chmod(&self, path: &Path, mode: u32) -> Result<()> {
        let perms = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(path, perms)
            .with_context(|| format!("failed to chmod {}", path.display()))
    }

    fn chown(&self, path: &Path, user: &str, group: &str) -> Result<()> {
        // Shell out to chown to avoid a nix dependency. -h: when the
        // path is (or the tree holds) a symlink, the link changes hands
        // and what it points at does not.
        let spec = format!("{user}:{group}");
        let status = Command::new("chown")
            .arg("-hR")
            .arg(&spec)
            .arg(path)
            .status()
            .with_context(|| format!("failed to spawn chown for {}", path.display()))?;
        if !status.success() {
            anyhow::bail!("chown {spec} {} failed", path.display());
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_symlink(&self, path: &Path) -> bool {
        path.symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::rename(from, to)
            .with_context(|| format!("failed to rename {} -> {}", from.display(), to.display()))
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        std::fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("failed to remove dir {}", path.display()))
    }

    fn copy_file(&self, from: &Path, to: &Path) -> Result<()> {
        // Into a new, exclusively-created file beside the destination,
        // then renamed over it. `std::fs::copy` opens the destination and
        // so follows a symlink planted there.
        let copy = || -> std::io::Result<()> {
            let dir = to.parent().unwrap_or_else(|| Path::new("."));
            let mut staged = tempfile::Builder::new()
                .prefix(".coterie-copy-")
                .tempfile_in(dir)?;
            let mut source = std::fs::File::open(from)?;
            std::io::copy(&mut source, staged.as_file_mut())?;
            staged
                .as_file()
                .set_permissions(source.metadata()?.permissions())?;
            staged.persist(to).map_err(|e| e.error)?;
            Ok(())
        };
        copy().with_context(|| format!("failed to copy {} -> {}", from.display(), to.display()))
    }

    fn copy_dir_all(&self, from: &Path, to: &Path) -> Result<()> {
        fn copy_into(from: &Path, to: &Path) -> std::io::Result<()> {
            std::fs::create_dir_all(to)?;
            for entry in std::fs::read_dir(from)? {
                let entry = entry?;
                let dest = to.join(entry.file_name());
                if entry.file_type()?.is_dir() {
                    copy_into(&entry.path(), &dest)?;
                } else {
                    std::fs::copy(entry.path(), &dest)?;
                }
            }
            Ok(())
        }
        copy_into(from, to)
            .with_context(|| format!("failed to copy dir {} -> {}", from.display(), to.display()))
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for entry in
            std::fs::read_dir(path).with_context(|| format!("failed to list {}", path.display()))?
        {
            out.push(
                entry
                    .with_context(|| format!("failed to list {}", path.display()))?
                    .path(),
            );
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn copy_file_replaces_a_symlink_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let victim = dir.path().join("victim");
        let dest = dir.path().join("dest");
        std::fs::write(&source, "from the release").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&victim, "somewhere else on the host").unwrap();
        symlink(&victim, &dest).unwrap();

        let fs = RealFs::new();
        assert!(fs.is_symlink(&dest));
        fs.copy_file(&source, &dest).unwrap();

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "somewhere else on the host",
            "the link's target must not be written"
        );
        assert!(!fs.is_symlink(&dest), "the link itself is replaced");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "from the release");
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "permission bits come from the source");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().starts_with(".coterie-copy-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn copy_file_overwrites_a_plain_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let dest = dir.path().join("dest");
        std::fs::write(&source, "new").unwrap();
        std::fs::write(&dest, "old").unwrap();

        RealFs::new().copy_file(&source, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    }
}
