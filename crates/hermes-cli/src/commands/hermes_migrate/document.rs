//! Bounded reads of the configuration and cron documents.

use std::io::{self, Read};
use std::path::Path;

use super::open_regular;

/// Largest configuration or cron document read into memory.
const MAX_DOCUMENT_BYTES: u64 = 64 * 1024 * 1024;

/// Reads a regular file up to `MAX_DOCUMENT_BYTES`, rejecting files already
/// larger than the limit before reading and still capping reads if the file
/// grows whilst open. Returns `Ok(None)` when oversized.
pub(super) fn read_document(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = open_regular(path)?;
    let len = file.metadata()?.len();
    read_bounded(file, len, MAX_DOCUMENT_BYTES)
}

fn read_bounded<R: Read>(reader: R, reported_len: u64, limit: u64) -> io::Result<Option<Vec<u8>>> {
    if reported_len > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_bounded_rejects_oversized_before_reading_and_caps_growth() {
        struct CountingReader<'a> {
            inner: io::Cursor<&'a [u8]>,
            reads: usize,
        }
        impl Read for CountingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                self.inner.read(buf)
            }
        }
        let mut oversized = CountingReader {
            inner: io::Cursor::new(b"123456789"),
            reads: 0,
        };
        assert_eq!(read_bounded(&mut oversized, 9, 8).unwrap(), None);
        assert_eq!(oversized.reads, 0);

        let mut exact = CountingReader {
            inner: io::Cursor::new(b"12345678"),
            reads: 0,
        };
        assert_eq!(
            read_bounded(&mut exact, 8, 8).unwrap(),
            Some(b"12345678".to_vec())
        );
        assert!(exact.reads > 0);

        let mut growing = CountingReader {
            inner: io::Cursor::new(b"123456789"),
            reads: 0,
        };
        assert_eq!(read_bounded(&mut growing, 0, 8).unwrap(), None);
        assert!(growing.reads > 0);
    }
}
