//! AES-128 and random numbers from Windows CNG, plus the two LE legacy pairing functions.
//!
//! Every multi-byte value here is in Bluetooth wire order (least significant byte first).

use windows::Win32::Foundation::NTSTATUS;
use windows::Win32::Security::Cryptography::{
    BCRYPT_AES_ECB_ALG_HANDLE, BCRYPT_ALG_HANDLE, BCRYPT_FLAGS, BCRYPT_KEY_HANDLE,
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptDestroyKey, BCryptEncrypt, BCryptGenRandom,
    BCryptGenerateSymmetricKey,
};

pub type Block = [u8; 16];

/// A Bluetooth device address as pairing sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingAddress {
    /// `false` = public, `true` = random.
    pub random: bool,
    pub bytes: [u8; 6],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CryptoError(pub i32);

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Windows cryptography failed (0x{:08X})", self.0)
    }
}

impl std::error::Error for CryptoError {}

fn check(status: NTSTATUS) -> Result<(), CryptoError> {
    if status.is_ok() {
        Ok(())
    } else {
        Err(CryptoError(status.0))
    }
}

struct Key(BCRYPT_KEY_HANDLE);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from BCryptGenerateSymmetricKey and is destroyed once.
        let _ = unsafe { BCryptDestroyKey(self.0) };
    }
}

/// Cryptographically secure random bytes.
pub fn random<const N: usize>() -> Result<[u8; N], CryptoError> {
    let mut out = [0u8; N];
    // SAFETY: the buffer is valid for its whole length; the system RNG takes no handle.
    check(unsafe {
        BCryptGenRandom(
            BCRYPT_ALG_HANDLE::default(),
            &mut out,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    })?;
    Ok(out)
}

fn reversed(block: &Block) -> Block {
    let mut out = *block;
    out.reverse();
    out
}

/// The Bluetooth security function `e`: AES-128 of one block.
pub fn encrypt(key: &Block, plaintext: &Block) -> Result<Block, CryptoError> {
    let mut handle = BCRYPT_KEY_HANDLE::default();
    // SAFETY: the handle is a valid out-pointer and the secret is exactly 16 bytes.
    check(unsafe {
        BCryptGenerateSymmetricKey(
            BCRYPT_AES_ECB_ALG_HANDLE,
            &mut handle,
            None,
            &reversed(key),
            0,
        )
    })?;
    let key = Key(handle);

    let mut out = [0u8; 16];
    let mut written = 0u32;
    // SAFETY: input and output are both exactly one block, and the key outlives the call.
    check(unsafe {
        BCryptEncrypt(
            key.0,
            Some(&reversed(plaintext)),
            None,
            None,
            Some(&mut out),
            &mut written,
            BCRYPT_FLAGS(0),
        )
    })?;
    Ok(reversed(&out))
}

fn xor(a: &Block, b: &Block) -> Block {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// Confirm value `c1` (Core Spec Vol 3, Part H, 2.2.3).
pub fn confirm_value(
    temporary_key: &Block,
    random: &Block,
    request: &[u8; 7],
    response: &[u8; 7],
    initiator: PairingAddress,
    responder: PairingAddress,
) -> Result<Block, CryptoError> {
    let mut p1 = [0u8; 16];
    p1[0] = initiator.random.into();
    p1[1] = responder.random.into();
    p1[2..9].copy_from_slice(request);
    p1[9..16].copy_from_slice(response);

    let mut p2 = [0u8; 16];
    p2[0..6].copy_from_slice(&responder.bytes);
    p2[6..12].copy_from_slice(&initiator.bytes);

    let inner = encrypt(temporary_key, &xor(random, &p1))?;
    encrypt(temporary_key, &xor(&inner, &p2))
}

/// Short-term key `s1` (Core Spec Vol 3, Part H, 2.2.4).
pub fn short_term_key(
    temporary_key: &Block,
    responder_random: &Block,
    initiator_random: &Block,
) -> Result<Block, CryptoError> {
    let mut r = [0u8; 16];
    r[0..8].copy_from_slice(&initiator_random[0..8]);
    r[8..16].copy_from_slice(&responder_random[0..8]);
    encrypt(temporary_key, &r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Turns a number written as in the specification into wire order.
    fn wire(value: u128) -> Block {
        value.to_le_bytes()
    }

    #[test]
    fn aes_matches_the_fips_197_example() {
        let key = wire(0x000102030405060708090a0b0c0d0e0f);
        let text = wire(0x00112233445566778899aabbccddeeff);
        assert_eq!(
            encrypt(&key, &text),
            Ok(wire(0x69c4e0d86a7b0430d8cdb78070b4c55a))
        );
    }

    #[test]
    fn confirm_value_matches_the_bluetooth_specification() {
        let result = confirm_value(
            &[0; 16],
            &wire(0x5783D52156AD6F0E6388274EC6702EE0),
            &[0x01, 0x01, 0x00, 0x00, 0x10, 0x07, 0x07],
            &[0x02, 0x03, 0x00, 0x00, 0x08, 0x00, 0x05],
            PairingAddress {
                random: true,
                bytes: [0xA6, 0xA5, 0xA4, 0xA3, 0xA2, 0xA1],
            },
            PairingAddress {
                random: false,
                bytes: [0xB6, 0xB5, 0xB4, 0xB3, 0xB2, 0xB1],
            },
        );
        assert_eq!(result, Ok(wire(0x1E1E3FEF878988EAD2A74DC5BEF13B86)));
    }

    #[test]
    fn short_term_key_matches_the_bluetooth_specification() {
        let result = short_term_key(
            &[0; 16],
            &wire(0x000F0E0D0C0B0A091122334455667788),
            &wire(0x010203040506070899AABBCCDDEEFF00),
        );
        assert_eq!(result, Ok(wire(0x9A1FE1F0E8B0F49B5B4216AE796DA062)));
    }

    #[test]
    fn random_values_differ() {
        assert_ne!(random::<16>(), random::<16>());
    }
}
