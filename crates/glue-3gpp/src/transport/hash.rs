//! SHA-256 helpers and a bounded streaming writer used by downloads.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::error::TransportError;

/// SHA-256 of `bytes` as 64 lowercase hex characters.
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

/// Stream a file in 64 KiB chunks and return its SHA-256 as lowercase hex.
pub fn sha256_hex_file(path: impl AsRef<Path>) -> Result<String, TransportError> {
    let path = path.as_ref();
    let mut file = File::open(path)
        .map_err(|source| TransportError::from_io(format!("opening {}", path.display()), source))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(TransportError::from_io(
                    format!("reading {}", path.display()),
                    source,
                ));
            }
        };
        hasher.update(&buffer[..read]);
    }
    Ok(to_hex(&hasher.finalize()))
}

pub(crate) fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn to_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// Sink implemented by the download layer's streaming hash writer.
pub(crate) trait DataSink {
    fn write_data(&mut self, data: &[u8]) -> Result<(), TransportError>;
}

/// Streams downloaded bytes to a file while enforcing a byte limit and hashing.
pub(crate) struct LimitedHashWriter<'a> {
    file: &'a mut File,
    hasher: Sha256,
    bytes: u64,
    limit: u64,
    context: String,
}

impl<'a> LimitedHashWriter<'a> {
    pub(crate) fn new(file: &'a mut File, limit: u64, context: String) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
            bytes: 0,
            limit,
            context,
        }
    }

    pub(crate) fn finish(self) -> (u64, String) {
        (self.bytes, to_hex(&self.hasher.finalize()))
    }
}

impl DataSink for LimitedHashWriter<'_> {
    fn write_data(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        let new_total = self.bytes.saturating_add(len);
        if len > self.limit.saturating_sub(self.bytes) || new_total > self.limit {
            return Err(TransportError::TooLarge {
                limit: self.limit,
                context: self.context.clone(),
            });
        }
        self.file.write_all(data).map_err(|source| {
            TransportError::from_io(format!("writing {}", self.context), source)
        })?;
        self.hasher.update(data);
        self.bytes = new_total;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digest_matches() {
        assert_eq!(
            sha256_hex_bytes(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            sha256_hex_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn validates_hash_format() {
        assert!(is_valid_sha256_hex(
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        ));
        assert!(!is_valid_sha256_hex("abc"));
        assert!(!is_valid_sha256_hex(
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ));
    }
}
