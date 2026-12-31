//! Checksums of downloaded files, computed by Windows.

use anyhow::Result;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use windows::Win32::Security::Cryptography::{
    BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCRYPT_ALG_HANDLE,
    BCRYPT_HASH_HANDLE, BCRYPT_SHA1_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE,
};

const CHUNK: usize = 1 << 20;

/// Google publishes SHA-1 for its packages; for single files we use SHA-256.
#[derive(Clone, Copy, Debug)]
pub enum Checksum {
    Sha1(&'static str),
    Sha256(&'static str),
}

impl Checksum {
    pub fn matches(self, file: &Path) -> Result<bool> {
        let (algorithm, length, wanted) = match self {
            Self::Sha1(wanted) => (BCRYPT_SHA1_ALG_HANDLE, 20, wanted),
            Self::Sha256(wanted) => (BCRYPT_SHA256_ALG_HANDLE, 32, wanted),
        };
        Ok(compute(algorithm, length, file)?.eq_ignore_ascii_case(wanted))
    }
}

struct Hash(BCRYPT_HASH_HANDLE);

impl Drop for Hash {
    fn drop(&mut self) {
        // SAFETY: the handle came from `BCryptCreateHash` and is not used again.
        let _ = unsafe { BCryptDestroyHash(self.0) };
    }
}

fn compute(algorithm: BCRYPT_ALG_HANDLE, length: usize, file: &Path) -> Result<String> {
    let mut hash = Hash(BCRYPT_HASH_HANDLE::default());
    // SAFETY: the algorithm is one of Windows' built-in handles.
    unsafe { BCryptCreateHash(algorithm, &mut hash.0, None, None, 0) }.ok()?;
    let mut file = File::open(file)?;
    let mut chunk = vec![0; CHUNK];
    loop {
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        // SAFETY: the handle is valid and the slice outlives the call.
        unsafe { BCryptHashData(hash.0, &chunk[..count], 0) }.ok()?;
    }
    let mut result = vec![0; length];
    // SAFETY: the buffer has the length of this algorithm's result.
    unsafe { BCryptFinishHash(hash.0, &mut result, 0) }.ok()?;
    Ok(result.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_checksums_are_recognised() {
        let file = std::env::temp_dir().join(format!("bluelark-hash-{}", std::process::id()));
        std::fs::write(&file, "abc").unwrap();
        let sha1 = Checksum::Sha1("a9993e364706816aba3e25717850c26c9cd0d89d");
        let sha256 = Checksum::Sha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(sha1.matches(&file).unwrap());
        assert!(sha256.matches(&file).unwrap());
        std::fs::write(&file, "abd").unwrap();
        assert!(!sha1.matches(&file).unwrap());
        assert!(!sha256.matches(&file).unwrap());
        std::fs::remove_file(&file).unwrap();
    }
}
