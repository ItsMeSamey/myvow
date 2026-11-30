use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const FILENAME: &str = "active-peer";
const ID_BYTES: usize = 64;

fn valid_id(id: &[u8]) -> bool {
    id.len() == ID_BYTES && id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn load(directory: &Path) -> io::Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(FILENAME))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    // geteuid has no arguments and returns the current process's effective user id.
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Saved connection selection must be a private regular file.",
        ));
    }
    let mut id = String::with_capacity(ID_BYTES + 1);
    file.take((ID_BYTES + 1) as u64).read_to_string(&mut id)?;
    if !valid_id(id.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid saved connection selection.",
        ));
    }
    Ok(Some(id))
}

// Another process or an interrupted write can leave a staging name behind.
// Only the renamed active-peer file ever represents a committed selection.
fn create_temporary(directory: &Path) -> io::Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".active-peer.{}.{serial}.tmp", std::process::id()));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn save(directory: &Path, peer: Option<&str>) -> io::Result<()> {
    match save_in_existing_directory(directory, peer) {
        Err(error) if peer.is_none() && error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn save_in_existing_directory(directory: &Path, peer: Option<&str>) -> io::Result<()> {
    if peer.is_some_and(|id| !valid_id(id.as_bytes())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid peer id.",
        ));
    }
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)?;
    let path = directory.join(FILENAME);
    if let Some(peer) = peer {
        let (temporary, mut file) = create_temporary(directory)?;
        let written = (|| {
            file.write_all(peer.as_bytes())?;
            file.sync_all()?;
            fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(temporary);
        }
        written?;
    } else {
        match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    parent.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("vow-intent-test-{}-{serial}", std::process::id()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_a_committed_selection_survives_a_restart() {
        let Directory(ref path) = Directory::new();
        let first = "10".repeat(32);
        let second = "ab".repeat(32);
        assert_eq!(load(path).unwrap(), None);
        save(path, Some(&first)).unwrap();
        let (staging, mut partial) = create_temporary(path).unwrap();
        partial.write_all(&second.as_bytes()[..12]).unwrap();
        partial.sync_all().unwrap();
        drop(partial);
        assert_eq!(load(path).unwrap().as_deref(), Some(first.as_str()));
        assert!(save(path, Some("invalid")).is_err());
        assert_eq!(load(path).unwrap().as_deref(), Some(first.as_str()));
        save(path, Some(&second)).unwrap();
        assert_eq!(load(path).unwrap().as_deref(), Some(second.as_str()));
        assert_eq!(
            fs::metadata(path.join(FILENAME)).unwrap().mode() & 0o777,
            0o600
        );
        save(path, None).unwrap();
        save(path, None).unwrap();
        assert!(staging.exists());
        assert_eq!(load(path).unwrap(), None);
    }

    #[test]
    fn missing_and_corrupt_selections_do_not_restore_a_peer() {
        let Directory(ref path) = Directory::new();
        assert_eq!(load(&path.join("missing")).unwrap(), None);
        save(&path.join("missing"), None).unwrap();
        let id = "fa".repeat(32);
        save(path, Some(&id)).unwrap();
        for invalid in [id[..63].to_owned(), id.to_uppercase(), id.repeat(2)] {
            fs::write(path.join(FILENAME), invalid).unwrap();
            assert_eq!(load(path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        save(path, None).unwrap();
        symlink(path.join("missing"), path.join(FILENAME)).unwrap();
        assert!(load(path).is_err());
        save(path, Some(&id)).unwrap();
        fs::set_permissions(path.join(FILENAME), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(path).is_err());
    }
}
