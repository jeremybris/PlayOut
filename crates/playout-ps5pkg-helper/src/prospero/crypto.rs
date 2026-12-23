// PlayOut's PS5 package helper (Rust port). GPL-3.0-or-later (see LICENSE).
// Ported from ProsperoPkgTool (c) pearlxcore, MIT: Crypto/ProsperoKeys.cs, Crypto/AesXts.cs,
// Crypto/ProsperoEntryCipher.cs and Crypto/Sha3.cs.
//
//! PS5 package key derivation, the AES-128-XTS block transform of the outer PFS image and the CNT protected-entry
//! cipher.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use sha3::Sha3_256;

use crate::dotnet::{ascii_get_bytes, checked_i32, Error, PResult};

/// Content id NUL-padded to 48 bytes.
pub const CONTENT_ID_PADDED_LENGTH: usize = 48;
/// ASCII passcode length.
pub const PASSCODE_LENGTH: usize = 32;
/// All derived keys are 32 bytes.
pub const KEY_SIZE: usize = 32;

/// SHA3-256 (FIPS 202). The C# falls back to its own Keccak where the platform has none; both give the same digest.
pub fn sha3_256(data: &[u8]) -> [u8; 32] {
    Sha3_256::digest(data).into()
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn hash(use_sha3: bool, data: &[u8]) -> [u8; 32] {
    if use_sha3 {
        sha3_256(data)
    } else {
        sha256(data)
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> PResult<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .map_err(|_| Error::new(crate::dotnet::ErrorKind::Cryptographic, "The HMAC key is invalid."))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

/// `ComputeKeys(contentId, passcode, index, useSha3)`:
///   `H( H(BE32(index)) || H(contentId.pad48) || passcode_ascii )`
/// where H is SHA3-256 when `use_sha3`, else SHA-256.
pub fn compute_keys(content_id: &str, passcode: &str, index: u32, use_sha3: bool) -> PResult<[u8; 32]> {
    let passcode_bytes = ascii_get_bytes(passcode);
    if passcode_bytes.len() != PASSCODE_LENGTH {
        return Err(Error::argument(
            format!("Passcode must be exactly {PASSCODE_LENGTH} ASCII characters."),
            "passcode",
        ));
    }

    let mut content_id_padded = [0u8; CONTENT_ID_PADDED_LENGTH];
    let content_id_bytes = ascii_get_bytes(content_id);
    if content_id_bytes.len() > CONTENT_ID_PADDED_LENGTH {
        // Span.CopyTo into a shorter span.
        return Err(Error::argument("Destination is too short.", "destination"));
    }
    content_id_padded[..content_id_bytes.len()].copy_from_slice(&content_id_bytes);

    let index_hash = hash(use_sha3, &index.to_be_bytes());
    let content_id_hash = hash(use_sha3, &content_id_padded);

    let mut data = [0u8; 96];
    data[..32].copy_from_slice(&index_hash);
    data[32..64].copy_from_slice(&content_id_hash);
    data[64..].copy_from_slice(&passcode_bytes);
    Ok(hash(use_sha3, &data))
}

/// EKPFS, the outer PFS image key: `ComputeKeys(cid, passcode, 1, sha3)`.
pub fn compute_ekpfs(content_id: &str, passcode: &str) -> PResult<[u8; 32]> {
    compute_keys(content_id, passcode, 1, true)
}

/// Outer-PFS AES-XTS key ladder. Given the 16-byte superblock seed:
///   `inner  = HMAC-SHA256(EKPFS, seed)`
///   `encKey = HMAC-SHA256(inner, LE32(1) || seed)`
///   `tweakKey = encKey[0:16]`, `dataKey = encKey[16:32]`
pub fn derive_outer_pfs_xts_keys(ekpfs: &[u8], seed: &[u8]) -> PResult<([u8; 16], [u8; 16])> {
    if ekpfs.len() != KEY_SIZE {
        return Err(Error::argument(format!("EKPFS must be {KEY_SIZE} bytes."), "ekpfs"));
    }
    if seed.len() != 16 {
        return Err(Error::argument("PFS seed must be 16 bytes.", "seed"));
    }

    let inner = hmac_sha256(ekpfs, seed)?;

    let mut tweak_message = [0u8; 20];
    tweak_message[..4].copy_from_slice(&1u32.to_le_bytes());
    tweak_message[4..].copy_from_slice(seed);
    let enc_key = hmac_sha256(&inner, &tweak_message)?;

    let mut tweak_key = [0u8; 16];
    let mut data_key = [0u8; 16];
    tweak_key.copy_from_slice(&enc_key[..16]);
    data_key.copy_from_slice(&enc_key[16..]);
    Ok((tweak_key, data_key))
}

/// AES-128-XTS block transform used by the PS5 outer PFS image.
///
/// Each PFS block (0x10000 bytes) is a single XTS data unit; the sector index selects the tweak. Ciphertext stealing
/// is not exercised by PFS because every data unit is a whole multiple of the 16-byte AES block.
pub struct AesXts {
    /// Decrypts the data path.
    data_cipher: Aes128,
    /// Encrypts the per-unit tweak.
    tweak_cipher: Aes128,
}

impl AesXts {
    pub fn new(data_key: &[u8], tweak_key: &[u8]) -> PResult<Self> {
        if data_key.len() != 16 {
            return Err(Error::argument("XTS data key must be 16 bytes (AES-128).", "dataKey"));
        }
        if tweak_key.len() != 16 {
            return Err(Error::argument("XTS tweak key must be 16 bytes (AES-128).", "tweakKey"));
        }
        Ok(Self {
            data_cipher: Aes128::new(GenericArray::from_slice(data_key)),
            tweak_cipher: Aes128::new(GenericArray::from_slice(tweak_key)),
        })
    }

    /// Decrypt a single XTS data unit identified by its sector index.
    pub fn decrypt(&self, ciphertext: &[u8], sector: u64) -> PResult<Vec<u8>> {
        if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
            return Err(Error::argument(
                "XTS data units here must be a non-empty multiple of 16 bytes.",
                "input",
            ));
        }

        // Tweak = E_tweakKey(sector as little-endian u128); the upper 8 bytes stay zero (PFS sector indexes fit in
        // 64 bits).
        let mut sector_block = GenericArray::clone_from_slice(&u128::from(sector).to_le_bytes());
        self.tweak_cipher.encrypt_block(&mut sector_block);
        let first_tweak = u128::from_le_bytes(sector_block.into());

        // XTS: P_i = D(C_i xor T_i) xor T_i. Every 16-byte block is transformed independently, so the whole data unit
        // is xored with the tweak sequence and decrypted in one batch.
        let mut work: Vec<aes::Block> = Vec::with_capacity(ciphertext.len() / 16);
        let mut tweak = first_tweak;
        for chunk in ciphertext.chunks_exact(16) {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            work.push(GenericArray::from((u128::from_le_bytes(block) ^ tweak).to_le_bytes()));
            tweak = multiply_tweak_by_x(tweak);
        }

        self.data_cipher.decrypt_blocks(&mut work);

        let mut output = vec![0u8; ciphertext.len()];
        tweak = first_tweak;
        for (block, out) in work.iter().zip(output.chunks_exact_mut(16)) {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(block);
            out.copy_from_slice(&(u128::from_le_bytes(bytes) ^ tweak).to_le_bytes());
            tweak = multiply_tweak_by_x(tweak);
        }
        Ok(output)
    }
}

/// GF(2^128) multiply the tweak by the polynomial x (the XTS "alpha" step). The tweak is a little-endian u128 (byte 0
/// is the least-significant byte, matching the sector encoding), so the multiply shifts toward the higher bytes and
/// the 0x87 reduction lands in byte 0.
fn multiply_tweak_by_x(tweak: u128) -> u128 {
    let carry = tweak >> 127;
    (tweak << 1) ^ if carry != 0 { 0x87 } else { 0 }
}

// ---- CNT protected-entry cipher ----
//
// Protected entries (the 0x80000000 flag in Flags1) are stored as an AES-128-CBC transform of the payload zero-padded
// to a 16-byte boundary:
//   keyIndex    = (Flags2 >> 12) & 0xF
//   packageKey  = ComputeKeys(contentId, passcode, keyIndex, publisherProfile)   // 32 bytes
//   seed        = H( metaRow[32] || packageKey )                                 // 32 bytes
//   key         = seed[16..32]
//   iv          = seed[0..16]
//   ciphertext  = AES-128-CBC-NoPad(key, iv, zeroPad(payload, 16))
// where H is SHA3-256 for the PS5 publisher profile and SHA-256 for the legacy profile. The meta row is the finalized
// 32-byte entry-table row, so the seed binds the ciphertext to the entry's final layout.

/// Size of a CNT entry-table meta row (bytes).
pub const META_ROW_SIZE: usize = 32;
/// The derived key/IV seed length (bytes).
pub const KEY_SEED_SIZE: usize = 32;

/// Zero-padded stored length of an entry payload, rounded up to the AES block size (`checked`).
pub fn padded_length(data_size: i32) -> PResult<i32> {
    checked_i32((i64::from(data_size) + 15) & !15)
}

/// Derives the 32-byte key/IV seed from the finalized meta row and the package key for `key_index`.
/// `publisher_profile` selects SHA3-256 (PS5) or SHA-256 (legacy) for both the package-key and seed hashes.
pub fn derive_key_seed(
    meta_row: &[u8],
    content_id: &str,
    passcode: &str,
    key_index: u32,
    publisher_profile: bool,
) -> PResult<[u8; 32]> {
    if meta_row.len() != META_ROW_SIZE {
        return Err(Error::argument(format!("Meta row must be {META_ROW_SIZE} bytes."), "metaRow"));
    }
    let package_key = compute_keys(content_id, passcode, key_index, publisher_profile)?;
    let mut data = [0u8; META_ROW_SIZE + KEY_SEED_SIZE];
    data[..META_ROW_SIZE].copy_from_slice(meta_row);
    data[META_ROW_SIZE..].copy_from_slice(&package_key);
    Ok(hash(publisher_profile, &data))
}

/// Decrypts a stored (16-byte-aligned) entry body back to its zero-padded plaintext, using a key/IV seed derived
/// from the finalized meta row. The caller truncates to the entry's declared size.
pub fn decrypt_entry(
    ciphertext: &[u8],
    meta_row: &[u8],
    content_id: &str,
    passcode: &str,
    key_index: u32,
    publisher_profile: bool,
) -> PResult<Vec<u8>> {
    let seed = derive_key_seed(meta_row, content_id, passcode, key_index, publisher_profile)?;
    if ciphertext.is_empty() || (ciphertext.len() & 15) != 0 {
        return Err(Error::argument("Ciphertext length must be a non-zero multiple of 16.", "ciphertext"));
    }

    // key = seed[16..32], iv = seed[0..16].
    let cipher = Aes128::new(GenericArray::from_slice(&seed[16..32]));
    let mut previous = [0u8; 16];
    previous.copy_from_slice(&seed[..16]);
    let mut plain = vec![0u8; ciphertext.len()];
    for (chunk, out) in ciphertext.chunks_exact(16).zip(plain.chunks_exact_mut(16)) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for index in 0..16 {
            out[index] = block[index] ^ previous[index];
        }
        previous.copy_from_slice(chunk);
    }
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha3_256_matches_the_fips_202_vectors() {
        assert_eq!(hex(&sha3_256(b"")), "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a");
        assert_eq!(hex(&sha3_256(b"abc")), "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532");
    }

    #[test]
    fn xts_decrypts_the_ieee_1619_vector() {
        // IEEE P1619 XTS-AES-128 vector 1: all-zero keys, sector 0, 32 zero bytes of plaintext.
        let xts = AesXts::new(&[0u8; 16], &[0u8; 16]).unwrap();
        let ciphertext: Vec<u8> = (0..32)
            .map(|i| {
                u8::from_str_radix(
                    &"917cf69ebd68b2ec9b9fe9a3eadda692cd43d2f59598ed858c02c2652fbf922e"[i * 2..i * 2 + 2],
                    16,
                )
                .unwrap()
            })
            .collect();
        assert_eq!(xts.decrypt(&ciphertext, 0).unwrap(), vec![0u8; 32]);
    }

    #[test]
    fn xts_rejects_partial_blocks() {
        let xts = AesXts::new(&[0u8; 16], &[0u8; 16]).unwrap();
        assert!(xts.decrypt(&[0u8; 15], 0).unwrap_err().is_argument());
        assert!(xts.decrypt(&[], 0).unwrap_err().is_argument());
    }

    #[test]
    fn keys_need_a_32_character_passcode() {
        assert!(compute_keys("UP0000-PPSA12345_00-TESTPACKAGE00000", "short", 1, true).unwrap_err().is_argument());
        let a = compute_ekpfs("UP0000-PPSA12345_00-TESTPACKAGE00000", &"0".repeat(32)).unwrap();
        let b = compute_ekpfs("UP0000-PPSA12345_00-TESTPACKAGE00000", &"1".repeat(32)).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn padded_length_rounds_up_to_the_aes_block() {
        assert_eq!(padded_length(0).unwrap(), 0);
        assert_eq!(padded_length(1).unwrap(), 16);
        assert_eq!(padded_length(16).unwrap(), 16);
        assert_eq!(padded_length(17).unwrap(), 32);
        assert!(padded_length(i32::MAX).is_err());
    }
}
