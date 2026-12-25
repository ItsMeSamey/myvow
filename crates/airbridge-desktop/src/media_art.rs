mod raster;
mod thumbnail;

use std::{
    ffi::{CString, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Seek, Write},
    os::fd::FromRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use airbridge_core::MAX_MEDIA_ARTWORK_BYTES;

const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_EMBEDDED_BYTES: usize = 96 * 1024;
const MAX_PATH_BYTES: usize = 4096;
pub(crate) const THUMBNAIL_MODE: &str = "--normalize-local-artwork";

pub(crate) fn run_thumbnail() -> io::Result<()> {
    thumbnail::run()
}

pub(crate) enum Thumbnail {
    Jpeg(Vec<u8>),
    Unavailable,
    TimedOut,
}

pub(crate) struct LocalArtwork {
    key: LocalArtworkKey,
    file: Option<File>,
}

#[derive(PartialEq, Eq)]
pub(crate) enum LocalArtworkKey {
    Embedded(String),
    File {
        path: PathBuf,
        device: u64,
        inode: u64,
        size: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    },
}

impl LocalArtwork {
    pub(crate) fn from_mpris_uri(uri: &str) -> Option<Self> {
        if let Some(data) = [
            "data:image/png;base64,",
            "data:image/jpeg;base64,",
            "data:image/webp;base64,",
        ]
        .into_iter()
        .find_map(|prefix| uri.strip_prefix(prefix))
        {
            let valid_base64 = |byte: u8| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte);
            if data.is_empty() || data.len() > MAX_EMBEDDED_BYTES || !data.bytes().all(valid_base64)
            {
                return None;
            }
            return Some(Self {
                key: LocalArtworkKey::Embedded(data.to_owned()),
                file: None,
            });
        }
        let path = local_file_path(uri)?;
        // O_NONBLOCK avoids hanging on FIFOs. The opened file must be a
        // user-owned regular file, and the leaf cannot be a symlink.
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.len() == 0
            || metadata.len() > MAX_SOURCE_BYTES
        {
            return None;
        }
        Some(Self {
            key: file_key(path, &metadata),
            file: Some(file),
        })
    }

    #[cfg(test)]
    pub(crate) fn normalize_fixture(mut self) -> Vec<u8> {
        use std::io::Read;
        let mut source = Vec::new();
        self.file.take().unwrap().read_to_end(&mut source).unwrap();
        thumbnail::normalize(&source)
    }

    pub(crate) fn key(&self) -> &LocalArtworkKey {
        &self.key
    }

    pub(crate) fn thumbnail(self) -> (LocalArtworkKey, Thumbnail) {
        // Re-exec this exact binary, even if its installed path was updated.
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(THUMBNAIL_MODE)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let input = match (&self.key, self.file) {
            (LocalArtworkKey::Embedded(data), _) => embedded_input(data.as_bytes()),
            (_, file) => file,
        };
        let Some(input) = input else {
            return (self.key, Thumbnail::Unavailable);
        };
        command.stdin(Stdio::from(input));
        let result = match command.output() {
            Ok(output) if output.status.signal() == Some(libc::SIGALRM) => Thumbnail::TimedOut,
            Ok(output) if output.status.success() && valid_size_and_signature(&output.stdout) => {
                if file_unchanged(&self.key) {
                    Thumbnail::Jpeg(output.stdout)
                } else {
                    Thumbnail::Unavailable
                }
            }
            _ => Thumbnail::Unavailable,
        };
        (self.key, result)
    }
}

fn embedded_input(encoded: &[u8]) -> Option<File> {
    let bytes = thumbnail::decode_base64(encoded)?;
    // Keep embedded artwork out of argv and off disk. The child inherits only
    // this anonymous file as stdin.
    let fd = unsafe { libc::memfd_create(c"vow-cover".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // memfd_create returned a new descriptor owned by this process.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&bytes).ok()?;
    file.rewind().ok()?;
    Some(file)
}

fn file_unchanged(key: &LocalArtworkKey) -> bool {
    match key {
        LocalArtworkKey::Embedded(_) => true,
        LocalArtworkKey::File { path, .. } => fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && file_key(path.clone(), &metadata) == *key),
    }
}

fn file_key(path: PathBuf, metadata: &fs::Metadata) -> LocalArtworkKey {
    LocalArtworkKey::File {
        path,
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn valid_size_and_signature(bytes: &[u8]) -> bool {
    bytes.len() <= MAX_MEDIA_ARTWORK_BYTES
        && bytes.starts_with(b"\xff\xd8\xff")
        && bytes.ends_with(b"\xff\xd9")
}

fn local_file_path(uri: &str) -> Option<PathBuf> {
    let mut path = uri.strip_prefix("file:")?;
    if let Some(authority_and_path) = path.strip_prefix("//") {
        let (authority, _) = authority_and_path.split_once('/')?;
        if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
            return None;
        }
        path = &authority_and_path[authority.len()..];
    }
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.len() > MAX_PATH_BYTES
        || path.as_bytes().iter().any(|byte| b"?#".contains(byte))
    {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            hex(bytes.next()?)? * 16 + hex(bytes.next()?)?
        } else {
            byte
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push('%');
            uri.push(char::from(HEX[(byte >> 4) as usize]));
            uri.push(char::from(HEX[(byte & 15) as usize]));
        }
    }
    uri
}

pub(crate) struct CachedArtwork {
    directory: PathBuf,
    path: PathBuf,
    uri: String,
}

impl CachedArtwork {
    pub(crate) fn uri(&self) -> &str {
        &self.uri
    }
}

impl Drop for CachedArtwork {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.directory);
    }
}

fn private_directory() -> io::Result<PathBuf> {
    let mut root = std::env::temp_dir();
    if !root.is_absolute() {
        root = PathBuf::from("/tmp");
    }
    let template = root.join("vow-artwork-XXXXXX");
    let mut bytes = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
    // mkdtemp creates a unique directory with mode 0700 and writes its name in place.
    if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    bytes.pop();
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
pub(crate) fn local_cover_fixture() -> CachedArtwork {
    let directory = private_directory().unwrap();
    let path = directory.join("cover.png");
    let fixture = CachedArtwork {
        directory,
        uri: file_uri(&path),
        path,
    };
    fs::write(&fixture.path, &test_cover()).unwrap();
    fixture
}

/// Provide a private local URI for a JPEG already accepted by the authenticated session.
pub(crate) fn cache_remote_artwork(bytes: &[u8]) -> Option<CachedArtwork> {
    if !valid_size_and_signature(bytes) {
        return None;
    }
    let directory = private_directory().ok()?;
    let path = directory.join("cover.jpg");
    let artwork = CachedArtwork {
        directory,
        uri: file_uri(&path),
        path,
    };
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&artwork.path)
        .and_then(|mut file| file.write_all(bytes))
        .ok()?;
    Some(artwork)
}

#[cfg(test)]
fn test_cover() -> Vec<u8> {
    let mut bytes = io::Cursor::new(Vec::new());
    let raster = image::RgbImage::from_fn(384, 288, |x, y| {
        image::Rgb([x as u8, y as u8, 128])
    });
    raster.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bounded_local_sources_are_opened() {
        for uri in [
            "",
            "https://example.invalid/cover.png",
            "file://example.invalid/cover.png",
            "file:relative.png",
            "file:///missing-vow-thumbnail.png",
            "file:///tmp/cover%00.png",
            "file:///tmp/cover%ZZ.png",
            "data:image/svg+xml;base64,PHN2Zy8+",
            "data:image/png;base64,",
        ] {
            assert!(LocalArtwork::from_mpris_uri(uri).is_none(), "{uri}");
        }

        let oversized = format!(
            "data:image/png;base64,{}",
            "A".repeat(MAX_EMBEDDED_BYTES + 1)
        );
        assert!(LocalArtwork::from_mpris_uri(&oversized).is_none());
        let escaped = local_file_path("file://localhost/tmp/cover%20%23%3F.jpg").unwrap();
        assert_eq!(escaped, Path::new("/tmp/cover #?.jpg"));
        assert_eq!(file_uri(&escaped), "file:///tmp/cover%20%23%3F.jpg");
    }

    #[test]
    fn real_cover_is_downscaled_cached_and_removed() {
        let png = &test_cover();
        // A present runtime must decode this fixture.
        unsafe {
            let runtime = libc::dlopen(c"libgdk_pixbuf-2.0.so.0".as_ptr(), libc::RTLD_NOW);
            if runtime.is_null() {
                eprintln!("Skipping cover decoding test because native GdkPixbuf is unavailable");
                return;
            }
            libc::dlclose(runtime);
        }
        let jpeg = thumbnail::normalize(png);
        assert!(valid_size_and_signature(&jpeg));

        let directory = private_directory().unwrap();
        let path = directory.join("real cover.png");
        let uri = file_uri(&path);
        fs::write(&path, png).unwrap();

        // Read SOF0 dimensions from the ordinary baseline JPEG.
        let frame = jpeg
            .windows(2)
            .position(|marker| marker == [0xff, 0xc0])
            .unwrap();
        let dimensions = &jpeg[frame + 5..frame + 9];
        assert_eq!(dimensions, [0, 144, 0, 192]);

        let cached = cache_remote_artwork(&jpeg).unwrap();
        let cache_path = local_file_path(cached.uri()).unwrap();
        assert_eq!(fs::read(&cache_path).unwrap(), jpeg);
        assert_eq!(fs::metadata(&cache_path).unwrap().mode() & 0o777, 0o600);
        drop(cached);
        assert!(!cache_path.exists());
        assert!(!cache_path.parent().unwrap().exists());

        let stale = LocalArtwork::from_mpris_uri(&uri).unwrap();
        fs::rename(&path, directory.join("previous.png")).unwrap();
        fs::write(&path, png).unwrap();
        let replacement = LocalArtwork::from_mpris_uri(&uri).unwrap();
        assert!(stale.key() != replacement.key());
        assert!(!file_unchanged(stale.key()));

        fs::remove_dir_all(&directory).unwrap();
        assert!(LocalArtwork::from_mpris_uri(&uri).is_none());
        assert!(cache_remote_artwork(png).is_none());
    }
}
