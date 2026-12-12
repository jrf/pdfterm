use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const PDFIUM_BYTES: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/", env!("PDFIUM_LIBRARY_NAME")));
const PDFIUM_REVISION: &str = env!("PDFIUM_REVISION");
const PDFIUM_LIBRARY_NAME: &str = env!("PDFIUM_LIBRARY_NAME");

/// Extracts the embedded library to the first usable private location and
/// passes its path to `load`.
///
/// Home caches are often on NFS, where inherited ACLs, ID mapping, or a
/// `noexec` mount can make the location unusable. Local runtime and temporary
/// directories are tried next, so the viewer still starts there.
pub fn load<T>(load: impl FnMut(&Path) -> Result<T, String>) -> Result<T, String> {
    load_from(&candidate_roots(), load)
}

fn candidate_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(cache) = crate::config::xdg_dir("XDG_CACHE_HOME", ".cache") {
        roots.push(cache.join("pdfterm-private"));
    }
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        roots.push(runtime.join("pdfterm-private"));
    }
    roots.push(std::env::temp_dir().join(format!("pdfterm-{}", effective_uid())));
    roots.dedup();
    roots
}

fn load_from<T>(
    roots: &[PathBuf],
    mut load: impl FnMut(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let mut failures = Vec::new();
    for root in roots {
        let library = match prepare(root) {
            Ok(library) => library,
            Err(error) => {
                failures.push(format!("{}: {error}", root.display()));
                continue;
            }
        };
        match load(&library) {
            Ok(value) => return Ok(value),
            Err(error) => failures.push(error),
        }
    }
    Err(format!(
        "could not extract and load embedded PDFium; tried {}",
        failures.join("; ")
    ))
}

fn prepare(root: &Path) -> io::Result<PathBuf> {
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent)?;
    }
    materialize_in(root)
}

fn materialize_in(cache_root: &Path) -> io::Result<PathBuf> {
    crate::ipc::private_dir(cache_root)?;
    let directory = cache_root.join(format!(
        "pdfium-{PDFIUM_REVISION}-{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    crate::ipc::private_dir(&directory)?;
    let library = directory.join(PDFIUM_LIBRARY_NAME);
    let invalid = match inspect(&library)? {
        Inspection::Valid => return Ok(library),
        Inspection::Missing => None,
        Inspection::Invalid(problems) => Some(problems),
    };
    let temporary = directory.join(format!(".{PDFIUM_LIBRARY_NAME}.{}.tmp", unique_suffix()?));
    let installed = install(&temporary, &library, invalid.as_deref());
    let cleanup = fs::remove_file(&temporary);
    installed?;
    cleanup?;
    Ok(library)
}

fn install(temporary: &Path, library: &Path, invalid: Option<&str>) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temporary)?;
    file.write_all(PDFIUM_BYTES)?;
    file.sync_all()?;
    drop(file);
    // NFSv4 ACL inheritance or ID mapping can give every new file unsafe
    // ownership or permissions; then this location cannot be used at all.
    if let Some(problems) = problems(&fs::symlink_metadata(temporary)?) {
        return Err(io::Error::other(format!(
            "new files here are unsafe ({problems})"
        )));
    }
    if let Some(problems) = invalid {
        // Move the bad copy aside rather than unlinking it: another NFS client
        // may still have it mapped, and removing the file would leave that
        // client with a stale handle.
        let stale =
            library.with_file_name(format!(".{PDFIUM_LIBRARY_NAME}.{}.stale", unique_suffix()?));
        match fs::rename(library, &stale) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "cannot replace unsafe PDFium cache file {} ({problems}): {error}",
                        library.display()
                    ),
                ));
            }
        }
    }
    // Unlike rename, hard_link cannot overwrite another process's result.
    match fs::hard_link(temporary, library) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => match inspect(library)? {
            Inspection::Valid => Ok(()),
            Inspection::Missing => Err(error),
            Inspection::Invalid(problems) => Err(unsafe_file(library, &problems)),
        },
        Err(error) => Err(error),
    }
}

enum Inspection {
    Missing,
    Valid,
    Invalid(String),
}

fn inspect(path: &Path) -> io::Result<Inspection> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Inspection::Missing),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        // Only this user can write the private directory, so refuse a link or
        // special file planted there instead of replacing it.
        return Err(unsafe_file(path, "not a regular file"));
    }
    Ok(match problems(&metadata) {
        None => Inspection::Valid,
        Some(problems) => Inspection::Invalid(problems),
    })
}

fn problems(metadata: &fs::Metadata) -> Option<String> {
    let uid = effective_uid();
    let mut problems = Vec::new();
    if metadata.uid() != uid {
        problems.push(format!("owned by uid {}, not {uid}", metadata.uid()));
    }
    if metadata.mode() & 0o022 != 0 {
        problems.push(format!(
            "mode {:04o} is group- or world-writable",
            metadata.mode() & 0o7777
        ));
    }
    if metadata.len() != PDFIUM_BYTES.len() as u64 {
        problems.push(format!(
            "{} bytes, expected {}",
            metadata.len(),
            PDFIUM_BYTES.len()
        ));
    }
    (!problems.is_empty()).then(|| problems.join(", "))
}

fn unsafe_file(path: &Path, problems: &str) -> io::Error {
    io::Error::other(format!(
        "unsafe PDFium cache file {} ({problems})",
        path.display()
    ))
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no failure mode.
    unsafe { libc::geteuid() }
}

/// Process IDs repeat across the hosts that share an NFS cache.
fn unique_suffix() -> io::Result<String> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn stale_inodes(directory: &Path) -> Vec<u64> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".stale"))
            .map(|entry| entry.metadata().unwrap().ino())
            .collect()
    }

    #[test]
    fn reuses_verified_library_and_replaces_unsafe_copies_without_unlinking() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("private");
        let first = materialize_in(&cache).unwrap();
        let directory = first.parent().unwrap().to_path_buf();
        let original = first.metadata().unwrap().ino();
        assert_eq!(
            materialize_in(&cache).unwrap().metadata().unwrap().ino(),
            original
        );

        // A group-writable copy may have been modified, so it is replaced
        // rather than trusted after a chmod.
        fs::set_permissions(&first, fs::Permissions::from_mode(0o620)).unwrap();
        let healed = materialize_in(&cache).unwrap();
        let replacement = healed.metadata().unwrap();
        assert_eq!(healed, first);
        assert_ne!(replacement.ino(), original);
        assert_eq!(replacement.mode() & 0o777, 0o600);
        // The old inode survives under a new name for clients still using it.
        assert_eq!(stale_inodes(&directory), [original]);

        let mut file = OpenOptions::new().write(true).open(&healed).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[0]).unwrap();
        drop(file);
        let healed = materialize_in(&cache).unwrap();
        assert_eq!(healed.metadata().unwrap().len(), PDFIUM_BYTES.len() as u64);
        assert_eq!(stale_inodes(&directory).len(), 2);
        assert!(fs::read_dir(&directory).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn rejects_symlink_library_without_modifying_target() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("private");
        let library = materialize_in(&cache).unwrap();
        fs::remove_file(&library).unwrap();
        let target = root.path().join("unrelated");
        fs::write(&target, "untouched").unwrap();
        symlink(&target, &library).unwrap();
        let error = materialize_in(&cache).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    }

    #[test]
    fn describes_each_failed_check() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("library");
        fs::write(&path, b"short").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        let problems = problems(&fs::metadata(&path).unwrap()).unwrap();
        assert!(problems.contains("mode 0666 is group- or world-writable"));
        assert!(problems.contains(&format!("5 bytes, expected {}", PDFIUM_BYTES.len())));
        assert!(!problems.contains("owned by"));
    }

    #[test]
    fn falls_back_to_the_next_usable_location() {
        let root = tempfile::tempdir().unwrap();
        let public = root.path().join("public");
        fs::create_dir(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        let noexec = root.path().join("noexec");
        let local = root.path().join("nested/local");
        let roots = [public.clone(), noexec.clone(), local.clone()];

        let loaded = load_from(&roots, |library| {
            if library.starts_with(&noexec) {
                Err(format!("could not load PDFium from {}", library.display()))
            } else {
                Ok(library.to_path_buf())
            }
        })
        .unwrap();
        assert!(loaded.starts_with(&local));

        let error = load_from(&roots, |library| -> Result<(), String> {
            Err(format!("could not load PDFium from {}", library.display()))
        })
        .unwrap_err();
        assert!(error.contains(&public.display().to_string()), "{error}");
        assert!(error.contains("mode 0700"), "{error}");
        assert!(error.contains(&noexec.display().to_string()), "{error}");
        assert!(error.contains(&local.display().to_string()), "{error}");
    }
}
