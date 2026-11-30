use crate::{CoreError, Result, storage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct FileIdentity {
    device: u64,
    inode: u64,
    created: Option<(u64, u32)>,
}

impl FileIdentity {
    pub fn from_tuple((device, inode, created): (u64, u64, Option<(u64, u32)>)) -> Self {
        Self {
            device,
            inode,
            created,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnedRootRecord {
    pub path: PathBuf,
    pub identity: FileIdentity,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransferOwnership {
    #[serde(default)]
    pub owned_root: Option<OwnedRootRecord>,
    #[serde(default)]
    pub files: BTreeMap<String, FileIdentity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OwnershipStore {
    pub version: u32,
    #[serde(default)]
    pub transfers: BTreeMap<String, TransferOwnership>,
}

impl Default for OwnershipStore {
    fn default() -> Self {
        Self {
            version: 1,
            transfers: BTreeMap::new(),
        }
    }
}

pub(crate) type OpenedFileIdentity = (PathBuf, (u64, u64, Option<(u64, u32)>));

impl OwnershipStore {
    const NAME: &'static str = "storage-ownership.json";

    pub fn load(state: &Path) -> Result<Self> {
        let path = state.join(Self::NAME);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed: Self = serde_json::from_slice(&bytes)
                    .map_err(|error| CoreError::CorruptState(error.to_string()))?;
                if parsed.version != 1 {
                    return Err(CoreError::CorruptState(
                        "Unsupported storage ownership record version.".into(),
                    ));
                }
                Ok(parsed)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(storage::io_error(error)),
        }
    }

    pub fn save(&self, state: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(crate::adapter::engine_error)?;
        storage::atomic_write(&state.join(Self::NAME), &bytes)
    }

    pub fn record_root(
        state: &Path,
        id: &str,
        root: PathBuf,
        identity: FileIdentity,
    ) -> Result<()> {
        let mut store = Self::load(state)?;
        store.transfers.entry(id.to_owned()).or_default().owned_root = Some(OwnedRootRecord {
            path: root,
            identity,
        });
        store.save(state)
    }

    pub fn clear_root(state: &Path, id: &str) -> Result<()> {
        let mut store = Self::load(state)?;
        if let Some(entry) = store.transfers.get_mut(id) {
            entry.owned_root = None;
            store.save(state)?;
        }
        Ok(())
    }

    pub fn record_opened_files(
        state: &Path,
        id: &str,
        opened: &[OpenedFileIdentity],
        preserve_existing: bool,
    ) -> Result<()> {
        if opened.is_empty() {
            return Ok(());
        }
        let mut store = Self::load(state)?;
        let entry = store.transfers.entry(id.to_owned()).or_default();
        if !preserve_existing {
            entry.files.clear();
        }
        for (rel, identity) in opened {
            let key = rel.to_string_lossy().into_owned();
            if preserve_existing && entry.files.contains_key(&key) {
                continue;
            }
            entry.files.insert(key, FileIdentity::from_tuple(*identity));
        }
        store.save(state)
    }

    pub fn remove_transfer(state: &Path, id: &str) -> Result<()> {
        let mut store = Self::load(state)?;
        if store.transfers.remove(id).is_some() {
            store.save(state)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    pub identity: FileIdentity,
    pub length: u64,
    modified: (i64, i64),
}

impl FileStamp {
    pub fn read(file: &File) -> Result<Self> {
        let metadata = file.metadata().map_err(storage::io_error)?;
        Ok(Self {
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
                created: metadata
                    .created()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|time| (time.as_secs(), time.subsec_nanos())),
            },
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        })
    }
}

pub(crate) enum CopyEvent {
    Created(FileStamp),
    Completed { source: FileStamp, digest: [u8; 32] },
}

pub(crate) fn directory_identity(path: &Path) -> Result<FileIdentity> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(storage::io_error)?;
    Ok(FileStamp::read(&directory)?.identity)
}

pub(crate) fn open_relative(root: &Path, name: &str) -> Result<Option<File>> {
    let (parent, name) = match storage::relative_parent(root, name, false) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(storage::io_error(error)),
    };
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(storage::io_error(error));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata().map_err(storage::io_error)?.is_file() {
        return Err(CoreError::Storage(
            "A recovery path is not a regular file. Its contents have been preserved.".into(),
        ));
    }
    Ok(Some(file))
}

pub(crate) fn fingerprint(file: &File) -> Result<[u8; 32]> {
    let before = FileStamp::read(file)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    let mut offset = 0;
    loop {
        let count = file
            .read_at(&mut buffer, offset)
            .map_err(storage::io_error)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        offset += count as u64;
    }
    if FileStamp::read(file)? != before {
        return Err(CoreError::Storage(
            "A file changed while recovery was checking it. All copies have been preserved.".into(),
        ));
    }
    Ok(digest.finalize().into())
}

pub(crate) fn is_prefix(source: &File, target: &File) -> Result<bool> {
    let original = FileStamp::read(source)?;
    let copy = FileStamp::read(target)?;
    if copy.length > original.length {
        return Ok(false);
    }
    let mut a = vec![0; 1024 * 1024];
    let mut b = vec![0; 1024 * 1024];
    let mut offset = 0;
    while offset < copy.length {
        let count = (copy.length - offset).min(a.len() as u64) as usize;
        source
            .read_exact_at(&mut a[..count], offset)
            .map_err(storage::io_error)?;
        target
            .read_exact_at(&mut b[..count], offset)
            .map_err(storage::io_error)?;
        if a[..count] != b[..count] {
            return Ok(false);
        }
        offset += count as u64;
    }
    Ok(FileStamp::read(source)? == original && FileStamp::read(target)? == copy)
}

fn rename_exclusive(parent: &File, source: &std::ffi::CStr, target: &std::ffi::CStr) -> Result<()> {
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            source.as_ptr(),
            parent.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            source.as_ptr(),
            parent.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = -1;
    if result != 0 {
        return Err(storage::io_error(std::io::Error::last_os_error()));
    }
    parent.sync_all().map_err(storage::io_error)
}

/// Quarantine names are written in the journal before use, so a crash during
/// cleanup is retryable. Check ownership and bytes after the rename as well:
/// a pathname replaced between inspection and rename must never be deleted.
pub(crate) fn remove_checked(
    root: &Path,
    name: &str,
    quarantine: &str,
    identity: &FileIdentity,
    check: impl Fn(&File) -> Result<bool>,
) -> Result<()> {
    let quarantined = open_relative(root, quarantine)?;
    let file = if let Some(file) = quarantined {
        file
    } else {
        let Some(file) = open_relative(root, name)? else {
            return Ok(());
        };
        if &FileStamp::read(&file)?.identity != identity {
            return Err(CoreError::Storage(format!(
                "A different file now uses {}. It has been preserved.",
                root.join(name).display()
            )));
        }
        let (parent, source) =
            storage::relative_parent(root, name, false).map_err(storage::io_error)?;
        let (_, target) =
            storage::relative_parent(root, quarantine, false).map_err(storage::io_error)?;
        rename_exclusive(&parent, &source, &target)?;
        crate::layout_journal::checkpoint("quarantine");
        open_relative(root, quarantine)?.ok_or_else(|| {
            CoreError::Storage(
                "A recovery file disappeared. Inspect both folders before retrying.".into(),
            )
        })?
    };
    let valid = &FileStamp::read(&file)?.identity == identity && check(&file)?;
    let (parent, temporary) =
        storage::relative_parent(root, quarantine, false).map_err(storage::io_error)?;
    if !valid {
        let (_, original) =
            storage::relative_parent(root, name, false).map_err(storage::io_error)?;
        let _ = rename_exclusive(&parent, &temporary, &original);
        return Err(CoreError::Storage(format!(
            "A file changed since the move. It has been preserved at {} or {}. Inspect the folders before retrying.",
            root.join(name).display(),
            root.join(quarantine).display()
        )));
    }
    // Reopen the quarantined name to reject replacement during verification.
    let current = open_relative(root, quarantine)?
        .ok_or_else(|| CoreError::Storage("A recovery file disappeared.".into()))?;
    if FileStamp::read(&current)? != FileStamp::read(&file)? {
        return Err(CoreError::Storage(
            "A recovery file changed. It has been preserved.".into(),
        ));
    }
    let result = unsafe { libc::unlinkat(parent.as_raw_fd(), temporary.as_ptr(), 0) };
    if result != 0 {
        return Err(storage::io_error(std::io::Error::last_os_error()));
    }
    parent.sync_all().map_err(storage::io_error)?;
    if open_relative(root, name)?.is_some() {
        return Err(CoreError::Storage(format!(
            "Another file now uses {}. It has been preserved.",
            root.join(name).display()
        )));
    }
    Ok(())
}

fn open_directory_relative(parent: &File, name: &std::ffi::CStr) -> Result<Option<File>> {
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound
            || matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
        {
            return Ok(None);
        }
        return Err(storage::io_error(error));
    }
    Ok(Some(unsafe { File::from_raw_fd(fd) }))
}

fn directory_is_empty(path: &Path) -> Result<bool> {
    let mut entries = std::fs::read_dir(path).map_err(storage::io_error)?;
    Ok(entries
        .next()
        .transpose()
        .map_err(storage::io_error)?
        .is_none())
}

/// Remove an empty folder only when SeedHop recorded creating it and no
/// concurrent replacement or new file has appeared inside it.
pub(crate) fn remove_owned_directory(root: &Path, expected: &FileIdentity, id: &str) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (Some(parent_path), Some(name_os)) = (root.parent(), root.file_name()) else {
        return Ok(());
    };
    let parent = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent_path)
    {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(storage::io_error(error)),
    };
    let name = std::ffi::CString::new(name_os.as_bytes()).map_err(|_| {
        CoreError::Storage("Invalid folder name during cleanup. It has been preserved.".into())
    })?;
    let quarantine_name = format!(".seedhop-remove-dir-{id}");
    let quarantine = std::ffi::CString::new(quarantine_name.as_bytes())
        .map_err(|_| CoreError::Storage("Invalid quarantine folder name during cleanup.".into()))?;
    let quarantine_path = parent_path.join(&quarantine_name);

    let active_dir =
        if let Some(existing_quarantine) = open_directory_relative(&parent, &quarantine)? {
            if &FileStamp::read(&existing_quarantine)?.identity != expected {
                // Unrelated directory reusing our quarantine name; never touch it.
                return Ok(());
            }
            (
                existing_quarantine,
                quarantine.clone(),
                quarantine_path.clone(),
                true,
            )
        } else {
            let Some(target_dir) = open_directory_relative(&parent, &name)? else {
                return Ok(());
            };
            if &FileStamp::read(&target_dir)?.identity != expected {
                // Folder was replaced externally; preserve it untouched.
                return Ok(());
            }
            if !directory_is_empty(root)? {
                return Ok(());
            }
            rename_exclusive(&parent, &name, &quarantine)?;
            crate::layout_journal::checkpoint("remove-root-quarantine");
            let Some(reopened) = open_directory_relative(&parent, &quarantine)? else {
                return Ok(());
            };
            if &FileStamp::read(&reopened)?.identity != expected {
                return Ok(());
            }
            (reopened, quarantine.clone(), quarantine_path.clone(), false)
        };

    let (_dir, remove_cstr, check_path, already_quarantined) = active_dir;
    if !directory_is_empty(&check_path)? {
        if !already_quarantined || !root.exists() {
            let _ = rename_exclusive(&parent, &remove_cstr, &name);
        }
        return Ok(());
    }
    let result =
        unsafe { libc::unlinkat(parent.as_raw_fd(), remove_cstr.as_ptr(), libc::AT_REMOVEDIR) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
        ) {
            if error.kind() == std::io::ErrorKind::DirectoryNotEmpty && !root.exists() {
                let _ = rename_exclusive(&parent, &remove_cstr, &name);
            }
            return Ok(());
        }
        return Err(storage::io_error(error));
    }
    parent.sync_all().map_err(storage::io_error)
}
