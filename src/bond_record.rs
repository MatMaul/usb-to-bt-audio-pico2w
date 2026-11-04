//! The persisted bond record: magic, sequence, address, key, and CRC-32.
//!
//! The record is small and self-describing so the flash-backed bond store can
//! pick the newest of two sectors and reject a torn write without trusting the
//! flash contents. It holds no state and touches no hardware, so the encoding is
//! tested on the host; see `host-tests`.

use bt_classic_core::{BdAddr, LinkKey};

/// Marks a record written by this firmware.
const MAGIC: [u8; 4] = *b"BND1";

/// magic, sequence, address, key, CRC-32.
pub const RECORD_LEN: usize = 4 + 4 + 6 + 16 + 4;

/// Offset of the CRC-32, which covers everything before it.
const CRC_END: usize = RECORD_LEN - 4;

/// A stored pairing.
///
/// Deliberately not `Debug`/`Format`: it holds the link key, which stays out of
/// logs.
#[derive(Clone, Copy)]
pub struct Bond {
    /// The bonded peer.
    pub addr: BdAddr,
    /// The link key the controller generated for it.
    pub key: LinkKey,
    /// The record's sequence number, used to pick the newest sector.
    pub sequence: u32,
}

/// Encodes `bond` into `record`.
pub fn encode(bond: &Bond, record: &mut [u8; RECORD_LEN]) {
    record[0..4].copy_from_slice(&MAGIC);
    record[4..8].copy_from_slice(&bond.sequence.to_le_bytes());
    record[8..14].copy_from_slice(&bond.addr.octets());
    record[14..30].copy_from_slice(bond.key.as_bytes());
    let crc = crc32(&record[..CRC_END]);
    record[CRC_END..].copy_from_slice(&crc.to_le_bytes());
}

/// Decodes a record, or returns `None` if it is empty or damaged.
pub fn decode(record: &[u8; RECORD_LEN]) -> Option<Bond> {
    if record[..4] != MAGIC {
        return None;
    }
    let crc = u32::from_le_bytes(record[CRC_END..].try_into().ok()?);
    if crc != crc32(&record[..CRC_END]) {
        return None;
    }

    let sequence = u32::from_le_bytes(record[4..8].try_into().ok()?);
    let mut addr = [0u8; 6];
    addr.copy_from_slice(&record[8..14]);
    let mut key = [0u8; 16];
    key.copy_from_slice(&record[14..30]);

    Some(Bond {
        addr: BdAddr::new(addr),
        key: LinkKey::new(key),
        sequence,
    })
}

/// CRC-32 (the reflected IEEE polynomial used by zlib).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bond(sequence: u32) -> Bond {
        Bond {
            addr: BdAddr::new([1, 2, 3, 4, 5, 6]),
            key: LinkKey::new([0x42; 16]),
            sequence,
        }
    }

    #[test]
    fn a_record_round_trips() {
        let mut record = [0u8; RECORD_LEN];
        encode(&bond(7), &mut record);

        let decoded = decode(&record).expect("valid record");
        assert_eq!(decoded.addr, bond(7).addr);
        assert_eq!(decoded.key.as_bytes(), bond(7).key.as_bytes());
        assert_eq!(decoded.sequence, 7);
    }

    #[test]
    fn a_corrupted_record_is_rejected() {
        let mut record = [0u8; RECORD_LEN];
        encode(&bond(1), &mut record);
        record[10] ^= 0x01;
        assert!(decode(&record).is_none());
    }

    #[test]
    fn an_erased_sector_is_rejected() {
        assert!(decode(&[0xFF; RECORD_LEN]).is_none());
        assert!(decode(&[0x00; RECORD_LEN]).is_none());
    }

    #[test]
    fn the_crc_matches_zlib() {
        // CRC-32 (IEEE) of the standard check string.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
