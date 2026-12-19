//! Path and filesystem helpers.
//!
//! Everything that operates on a path lives here: path syntax and resolution,
//! symlink-safe opening and writing, and the tree operations used to move a
//! session between workspaces. The policy decides lexically, then asks where
//! the filesystem would really act. The helpers keep the platform's own path
//! syntax: a Windows path carries a drive or UNC prefix and separates
//! components with `\`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};

use crate::constants::policy::MAX_SYMLINK_HOPS;

/// Convert `/` to the native separator on Windows.
///
/// Module paths always spell separators as `/`. On Windows this also keeps a
/// verbatim path (`\\?\C:\dir`) meaningful; on other platforms `path` is
/// returned unchanged.
pub fn native_separators(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.replace('/', "\\"))
    } else {
        PathBuf::from(path)
    }
}

/// Resolve `path` against `base` when it is relative.
///
/// Absolute paths pass through unchanged.
pub fn resolve_relative(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    }
}

/// Return whether `name` is one file name, not a path or traversal.
///
/// A bare name has one normal component and no `/` or `\` on any platform.
/// A Windows drive-relative name such as `C:foo` is refused; a colon in a
/// Unix file name stays valid.
pub fn is_bare_file_name(name: &str) -> bool {
    if name.contains(['/', '\\']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Fold a path name the way a case-insensitive volume compares it.
///
/// Case and the invisible characters HFS+ skips are removed. Characters such
/// as `ſ`, the Kelvin sign, and ligatures are folded to the letters they
/// compare with.
pub fn name_folded(path: &Path) -> PathBuf {
    // A volume that keeps such spellings apart has `.Cargo` refused although
    // it is not `.cargo` there: the accepted cost of deciding without asking
    // the volume.
    let folded = path.to_string_lossy().to_uppercase().to_lowercase();
    let skipped_by_hfs = |c| {
        matches!(
            c,
            '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'
        )
    };
    PathBuf::from(folded.replace(skipped_by_hfs, ""))
}

/// Resolve symlinks, preserving native prefixes and a missing tail.
///
/// A link target must resolve as the filesystem would: a component it treats
/// as a directory (by `..`, a trailing separator, or `.`) must be one. A `..`
/// in `path` itself is lexical, so a missing tail still resolves.
///
/// # Returns
///
/// `None` when a symlink cannot be read or the hop limit is exceeded.
pub fn resolve_symlinks(path: &Path) -> Option<PathBuf> {
    let mut hops = 0usize;
    // How many components at the front of the queue a link target supplied.
    let mut linked = 0usize;
    let mut resolved = PathBuf::new();
    let mut queue: VecDeque<_> = path
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    while let Some(component) = queue.pop_front() {
        let from_link = linked > 0;
        linked = linked.saturating_sub(1);
        if component.is_empty() {
            // The end of a link target spelled as a directory.
            if !resolved.is_dir() {
                return None;
            }
            continue;
        }
        match Path::new(&component).components().next()? {
            Component::ParentDir => {
                // Nothing opens the directory a `..` leaves again, so the
                // system is asked here: it may exist and still refuse the
                // lookup. `is_dir` first, since Windows folds `dir\..`
                // before looking.
                let crossable =
                    || resolved.is_dir() && resolved.join(&component).metadata().is_ok();
                if from_link && !crossable() {
                    return None;
                }
                resolved.pop();
                continue;
            }
            Component::CurDir => continue,
            Component::Prefix(_) | Component::RootDir => {
                // Native push semantics preserve the drive for rooted link targets
                // and replace it when the target includes its own prefix.
                resolved.push(&component);
                continue;
            }
            Component::Normal(_) => {}
        }
        let candidate = resolved.join(&component);
        // A missing tail component is ordinary (the caller may be creating it).
        // Any other stat failure means the walk cannot tell a link from a
        // directory, so it fails closed instead of treating the entry as plain.
        let is_symlink = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata.file_type().is_symlink(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => return None,
        };
        if is_symlink {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                return None;
            }
            let target = std::fs::read_link(&candidate).ok()?;
            let queued = queue.len();
            if names_directory(&target) {
                queue.push_front(OsString::new());
            }
            for piece in target.components().rev() {
                queue.push_front(piece.as_os_str().to_owned());
            }
            linked += queue.len() - queued;
            continue;
        }
        resolved = candidate;
    }
    Some(resolved)
}

/// Whether `path` is spelled as only a directory can be: it ends in a
/// separator, `.` or `..` instead of in its file name.
fn names_directory(path: &Path) -> bool {
    let spelled = path.as_os_str().as_encoded_bytes();
    !path
        .file_name()
        .is_some_and(|name| spelled.ends_with(name.as_encoded_bytes()))
}

fn is_anchor(component: &Component) -> bool {
    matches!(component, Component::Prefix(_) | Component::RootDir)
}

/// Get the root a walk of `path` starts from.
///
/// This is `/` on Unix, or a drive or UNC prefix such as `C:\` or
/// `\\server\share\` on Windows.
pub fn anchor(path: &Path) -> PathBuf {
    path.components()
        .take_while(is_anchor)
        .map(Component::as_os_str)
        .collect()
}

/// Open a path's parent without following symlinks in any component.
///
/// `rel` names a file below `root`; the directory holding it is opened
/// without following a symlink on the way. The walk starts at the path's own
/// anchor, so drive and UNC prefixes survive. With `create`, missing
/// directories below `root` are made on the way.
///
/// # Returns
///
/// The opened directory and `rel`'s file name.
///
/// # Errors
///
/// When `rel` names no file, a component is a symlink or cannot be opened,
/// or a missing directory cannot be created.
pub fn open_parent_nofollow<'a>(
    root: &Path,
    rel: &'a Path,
    create: bool,
) -> io::Result<(Dir, &'a Path)> {
    let (parent, leaf) = rel
        .parent()
        .zip(rel.file_name())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path names no file"))?;
    let mut dir = Dir::open_ambient_dir(anchor(root), ambient_authority())?;
    for part in root.components().skip_while(is_anchor) {
        dir = dir.open_dir_nofollow(part)?;
    }
    for part in parent.components() {
        dir = match dir.open_dir_nofollow(part) {
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match dir.create_dir(part) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error)
                    }
                    _ => dir.open_dir_nofollow(part),
                }
            }
            opened => opened,
        }?;
    }
    Ok((dir, Path::new(leaf)))
}

/// Open a regular file for reading without following symlinks.
///
/// No component of `path`, including the leaf, may be a symlink; only a
/// regular file is accepted.
///
/// # Errors
///
/// When a component is a symlink, the path is not a regular file, or the
/// open fails.
pub fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    let root = anchor(path);
    let rel = path.strip_prefix(&root).unwrap_or(path);
    let (dir, leaf) = open_parent_nofollow(&root, rel, false)?;
    let refused = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "only regular files can be read",
        )
    };
    let regular = |meta: cap_std::fs::Metadata| meta.is_file().then_some(()).ok_or_else(refused);
    // Before the open: opening a FIFO wakes a waiting writer, and closing it
    // again breaks the writer's pipe.
    regular(dir.symlink_metadata(leaf)?)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    // The leaf can be replaced after that check: a FIFO with no writer would
    // block in open(2), and a tty would become the controlling terminal.
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK | libc::O_NOCTTY);
    let file = dir.open_with(leaf, &options)?;
    // Again on the handle, which is the file that was really opened.
    regular(file.metadata()?)?;
    Ok(file.into_std())
}

/// Atomically write `content` to `rel` under `dir`, keeping its permissions.
///
/// A replacement keeps an existing file's permissions, so an executable does
/// not lose that bit. Every path is resolved from `dir`, so the write cannot
/// escape it.
///
/// # Errors
///
/// When the parent cannot be created or the file cannot be replaced.
pub fn write_atomic_in_dir(dir: &Dir, rel: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(parent) = rel.parent() {
        if !parent.as_os_str().is_empty() {
            dir.create_dir_all(parent)?;
        }
    }
    let permissions = dir.metadata(rel).ok().map(|meta| meta.permissions());
    let tmp = temp_sibling_rel(rel);
    let mut file = dir.open_with(&tmp, &atomic_temp_options(permissions.is_some()))?;
    let write = || -> io::Result<()> {
        file.write_all(content)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        // Windows cannot rename a file that is still open.
        drop(file);
        dir.rename(&tmp, dir, rel)
    };
    if let Err(error) = write() {
        let _ = dir.remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

fn atomic_temp_options(_replacing: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    // Exclusive, so a name planted at the temp path is refused, not written through.
    options.write(true).create_new(true);
    #[cfg(unix)]
    if _replacing {
        use cap_std::fs::OpenOptionsExt as _;

        // A replacement may contain private data. Write it with owner-only
        // permissions, then restore the destination's mode before renaming.
        options.mode(0o600);
    }
    options
}

/// A hidden temp path beside `rel`, sharing its parent so the rename is on
/// one filesystem. A random nonce keeps concurrent writers from colliding.
/// The name leaves `rel`'s out, so a target at the volume's name limit
/// still has a temp sibling.
fn temp_sibling_rel(rel: &Path) -> PathBuf {
    let nonce: u64 = rand::random();
    let tmp = format!(".sakana-{nonce:x}.tmp");
    match rel.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp),
        _ => PathBuf::from(tmp),
    }
}

/// Copy a file or directory tree, refusing symlinks at every level.
#[allow(
    clippy::create_dir,
    reason = "the parent exists and an existing target must not be merged"
)]
pub fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    let kind = std::fs::symlink_metadata(source)?.file_type();
    if kind.is_dir() {
        std::fs::create_dir(target)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &target.join(entry.file_name()))?;
        }
        flush_dir(target)?;
    } else {
        if !kind.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported file type: {}", source.display()),
            ));
        }
        let mut input = std::fs::File::open(source)?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    }
    Ok(())
}

/// Whether two trees have the same shape, names, sizes and contents.
pub fn same_tree(source: &Path, target: &Path) -> io::Result<bool> {
    let kind = std::fs::symlink_metadata(source)?.file_type();
    if kind.is_dir() {
        if !target.is_dir() {
            return Ok(false);
        }
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            if !same_tree(&entry.path(), &target.join(entry.file_name()))? {
                return Ok(false);
            }
        }
        Ok(true)
    } else if kind.is_file() && target.is_file() {
        let mut source = std::fs::File::open(source)?;
        let mut target = std::fs::File::open(target)?;
        if source.metadata()?.len() != target.metadata()?.len() {
            return Ok(false);
        }
        let mut left = [0; 65536];
        let mut right = [0; 65536];
        loop {
            let count = source.read(&mut left)?;
            if count == 0 {
                return Ok(true);
            }
            target.read_exact(&mut right[..count])?;
            if left[..count] != right[..count] {
                return Ok(false);
            }
        }
    } else {
        Ok(false)
    }
}

/// Remove a file or directory tree without following a symlink leaf.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.file_type().is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

/// Flush a directory's entries to disk; a no-op where the platform cannot.
pub fn flush_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    /// Resolve a temporary directory to the path its filesystem walk starts from.
    ///
    /// The walk never follows a component, so the platform's own aliases in the
    /// temp path (`/var -> /private/var` on macOS) must be gone before it runs.
    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn bare_file_names_refuse_paths_and_traversal() {
        assert!(is_bare_file_name("tool"));
        assert!(is_bare_file_name("tool.exe"));
        assert!(!is_bare_file_name(""));
        assert!(!is_bare_file_name("."));
        assert!(!is_bare_file_name(".."));
        assert!(!is_bare_file_name("dir/tool"));
        assert!(!is_bare_file_name(r"dir\tool"));
        #[cfg(windows)]
        assert!(!is_bare_file_name("C:tool"));
    }

    #[test]
    fn resolve_relative_joins_only_relative_paths() {
        let base = Path::new("base");
        let absolute = std::env::temp_dir().join("manifest.toml");

        assert_eq!(
            resolve_relative(base, Path::new("manifest.toml")),
            base.join("manifest.toml")
        );
        assert_eq!(resolve_relative(base, &absolute), absolute);
    }

    #[test]
    fn name_folded_ignores_case_and_invisible_characters() {
        assert_eq!(name_folded(Path::new(".Cargo")), PathBuf::from(".cargo"));
        assert_eq!(
            name_folded(Path::new(".car\u{200c}go")),
            PathBuf::from(".cargo")
        );
    }

    /// Preserve the native root while normalizing a path that does not exist yet.
    #[test]
    fn resolve_symlinks_preserves_missing_tail() {
        let (_dir, root) = canonical_tempdir();
        assert_eq!(
            resolve_symlinks(&root.join("missing/./nested/../file.txt")),
            Some(root.join("missing/file.txt"))
        );
    }

    /// Preserve drive, UNC, and verbatim prefixes without turning them into Unix paths.
    #[cfg(windows)]
    #[test]
    fn resolve_symlinks_preserves_windows_prefixes() {
        for (input, expected) in [
            (r"C:\", r"C:\"),
            (r"C:\..\..", r"C:\"),
            (
                r"C:\__sakana_missing__\nested\..\file.txt",
                r"C:\__sakana_missing__\file.txt",
            ),
            (
                "C:/__sakana_missing__/nested/../file.txt",
                r"C:\__sakana_missing__\file.txt",
            ),
            (
                r"\\?\C:\__sakana_missing__\nested\..\file.txt",
                r"\\?\C:\__sakana_missing__\file.txt",
            ),
            (r"\\server\share\", r"\\server\share\"),
            (r"\\?\UNC\server\share\", r"\\?\UNC\server\share\"),
        ] {
            assert_eq!(
                resolve_symlinks(Path::new(input)),
                Some(PathBuf::from(expected)),
                "{input}"
            );
        }
    }

    /// Follow relative and absolute link chains before processing parent components.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_follows_link_chains_before_parents() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real/nested")).unwrap();
        std::os::unix::fs::symlink("real/nested", root.join("relative")).unwrap();
        std::os::unix::fs::symlink(root.join("relative"), root.join("absolute")).unwrap();
        for link in ["relative", "absolute"] {
            assert_eq!(
                resolve_symlinks(&root.join(link).join("../missing/file.txt")),
                Some(root.join("real/missing/file.txt"))
            );
        }
        std::os::unix::fs::symlink("missing/target", root.join("dangling")).unwrap();
        assert_eq!(
            resolve_symlinks(&root.join("dangling/file.txt")),
            Some(root.join("missing/target/file.txt"))
        );
        // What a link target treats as a directory must be one, where the
        // target ends and not only where the walk does.
        for (link, target, path, expected) in [
            ("slash", "real/", "slash/file.txt", Some("real/file.txt")),
            ("dot", "real/.", "dot", Some("real")),
            ("up", "real/nested/..", "up/file.txt", Some("real/file.txt")),
            ("no-slash", "gone/", "no-slash/file.txt", None),
            ("no-dot", "gone/.", "no-dot", None),
            ("no-up", "gone/a/..", "no-up", None),
            ("past-missing", "gone/../file.txt", "past-missing", None),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
            let expected = expected.map(|rel| root.join(rel));
            assert_eq!(resolve_symlinks(&root.join(path)), expected, "{link}");
        }
    }

    /// Reject link chains beyond the hop cap without rejecting a chain exactly at the cap.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_enforces_hop_cap() {
        let (_dir, root) = canonical_tempdir();
        for hop in 0..=MAX_SYMLINK_HOPS {
            std::os::unix::fs::symlink(
                format!("link-{}", hop + 1),
                root.join(format!("link-{hop}")),
            )
            .unwrap();
        }
        assert_eq!(resolve_symlinks(&root.join("link-0")), None);
        assert_eq!(
            resolve_symlinks(&root.join("link-1")),
            Some(root.join(format!("link-{}", MAX_SYMLINK_HOPS + 1)))
        );
    }

    /// Preserve filenames that cannot be represented as UTF-8.
    #[cfg(unix)]
    #[test]
    fn resolve_symlinks_preserves_non_utf8_names() {
        let (_dir, root) = canonical_tempdir();
        let path = root.join(std::ffi::OsStr::from_bytes(b"file-\xff.txt"));
        assert_eq!(resolve_symlinks(&path), Some(path));
    }

    /// A component the walk cannot stat is not assumed to be an ordinary one.
    /// `child` under a regular file fails with `ENOTDIR`, which is not a
    /// missing tail, so the answer is a refusal rather than a lexical path.
    #[test]
    fn resolve_symlinks_fails_closed_when_a_component_cannot_be_stat() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("file.txt"), "x").unwrap();

        assert_eq!(resolve_symlinks(&root.join("file.txt/child")), None);
        // A genuinely missing tail still resolves: callers create those.
        assert_eq!(
            resolve_symlinks(&root.join("missing/child")),
            Some(root.join("missing/child"))
        );
    }

    /// Read a regular file through the walk, drive prefix and separators intact.
    #[test]
    fn open_nofollow_reads_a_regular_file() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("note.txt"), "hello").unwrap();

        let mut file = open_nofollow(&root.join("note.txt")).unwrap();
        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "hello");
    }

    /// Refuse a parent that is a symlink instead of walking through it.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_refuses_symlinked_parents() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/note.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();

        assert!(open_nofollow(&root.join("alias/note.txt")).is_err());
    }

    /// Refuse a leaf that is a symlink, so a read cannot be redirected after the checks.
    #[cfg(unix)]
    #[test]
    fn open_nofollow_refuses_symlinked_leaves() {
        let (_dir, root) = canonical_tempdir();
        std::fs::write(root.join("note.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("note.txt", root.join("link.txt")).unwrap();

        assert!(open_nofollow(&root.join("link.txt")).is_err());
    }

    /// The walk to a write's parent creates what is missing below the root and
    /// refuses a component that turned into a symlink after the policy check.
    #[cfg(unix)]
    #[test]
    fn open_parent_nofollow_creates_directories_and_refuses_symlinks() {
        let (_dir, root) = canonical_tempdir();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();

        let (dir, leaf) = open_parent_nofollow(&root, Path::new("a/b/c.txt"), true).unwrap();
        dir.write(leaf, "hi").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a/b/c.txt")).unwrap(),
            "hi"
        );

        assert!(open_parent_nofollow(&root, Path::new("missing/c.txt"), false).is_err());
        assert!(open_parent_nofollow(&root, Path::new("alias/c.txt"), true).is_err());
        assert!(open_parent_nofollow(&root.join("alias"), Path::new("c.txt"), true).is_err());
        assert!(open_parent_nofollow(&root, Path::new(""), true).is_err());
    }

    /// Missing parents are created, an existing mode survives the rewrite,
    /// and no temp file is left beside the target.
    #[cfg(unix)]
    #[test]
    fn write_atomic_in_dir_keeps_mode_and_leaves_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let script = root.join("a/b/run.sh");

        write_atomic_in_dir(&dir, Path::new("a/b/run.sh"), b"#!/bin/sh\nold\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic_in_dir(&dir, Path::new("a/b/run.sh"), b"#!/bin/sh\nnew\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\nnew\n"
        );
        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let names: Vec<_> = std::fs::read_dir(root.join("a/b"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["run.sh"]);
    }

    /// A name at the volume's limit leaves no room for a temp name built on it.
    #[cfg(unix)]
    #[test]
    fn write_atomic_in_dir_takes_the_longest_file_name() {
        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let name = "a".repeat(255);
        write_atomic_in_dir(&dir, Path::new(&name), b"whole").unwrap();
        assert_eq!(std::fs::read(root.join(&name)).unwrap(), b"whole");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_temp_creation_is_private_only_for_replacements() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = canonical_tempdir();
        let dir = Dir::open_ambient_dir(&root, ambient_authority()).unwrap();
        let mode_of = |name: &str| {
            std::fs::metadata(root.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        dir.open_with("replacement", &atomic_temp_options(true))
            .unwrap();
        assert_eq!(mode_of("replacement") & 0o077, 0);

        dir.open_with("new", &atomic_temp_options(false)).unwrap();
        std::fs::File::create(root.join("default")).unwrap();
        assert_eq!(mode_of("new"), mode_of("default"));
    }
}
