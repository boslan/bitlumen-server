use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use super::{ByteSource, MAX_MOOV_BYTES};

/// Seekable [`ByteSource`] backed by a local file on disk.
pub struct FileByteSource {
    path: PathBuf,
    size: u64,
}

impl FileByteSource {
    pub fn new(path: PathBuf, size: u64) -> Self {
        Self { path, size }
    }
}

impl ByteSource for FileByteSource {
    fn total_size(&self) -> Option<u64> {
        (self.size > 0).then_some(self.size)
    }

    async fn read_range(&self, start: u64, end_inclusive: u64) -> Option<Vec<u8>> {
        if end_inclusive < start {
            return None;
        }
        let wanted_u64 = end_inclusive - start + 1;
        if wanted_u64 > MAX_MOOV_BYTES {
            return None;
        }
        if start >= self.size {
            return Some(Vec::new());
        }
        let clamped_wanted = usize::try_from(wanted_u64.min(self.size - start)).ok()?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(&path).ok()?;
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut buf = vec![0u8; clamped_wanted];
            let mut filled = 0usize;
            while filled < clamped_wanted {
                match file.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            }
            buf.truncate(filled);
            Some(buf)
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_bounded_ranges_and_handles_eof() {
        let dir = std::env::temp_dir().join(format!("pm-fbs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");
        std::fs::write(&file, b"0123456789abcdef").unwrap();

        let src = FileByteSource::new(file.clone(), 16);
        assert_eq!(src.total_size(), Some(16));
        assert_eq!(
            src.read_range(4, 7).await.as_deref(),
            Some(b"4567".as_slice())
        );
        assert_eq!(
            src.read_range(12, 99).await.as_deref(),
            Some(b"cdef".as_slice())
        );
        assert_eq!(
            src.read_range(16, 20).await.as_deref(),
            Some(b"".as_slice())
        );
        assert_eq!(src.read_range(8, 2).await, None);

        let missing = FileByteSource::new(dir.join("missing.bin"), 10);
        assert_eq!(missing.read_range(0, 4).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
