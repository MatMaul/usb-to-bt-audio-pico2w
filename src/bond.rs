//! Single-bond storage in the last two flash sectors.
//!
//! The link keeps one key per speaker, and a source has to page the speaker it
//! bonded with, so the board persists the most recent bond: the next boot can
//! answer the controller's link key request without pairing again.
//!
//! Two sectors are used in an alternating fashion. A save erases and rewrites
//! only the sector that does *not* hold the newest record, so losing power in
//! the middle of a write leaves the previous bond readable. Each record carries
//! a sequence number and a CRC-32; the encoding lives in [`crate::bond_record`]
//! so it can be tested on the host.

use bt_classic_core::{BdAddr, LinkKey};
use embassy_rp::Peri;
use embassy_rp::flash::{ERASE_SIZE, Error as FlashError, Flash};
use embassy_rp::mode::Blocking;
use embassy_rp::peripherals::FLASH;

pub use crate::bond_record::Bond;
use crate::bond_record::{RECORD_LEN, decode, encode};

/// Flash capacity passed to the driver.
///
/// The Pico 2 W has 4 MiB, but the linker image only uses the first 2 MiB and
/// the bond sectors live at the end of it. See `memory.x`.
const FLASH_SIZE: usize = 2 * 1024 * 1024;

/// The `BOND` region from `memory.x`, as a flash-base-relative offset.
const BOND_BASE: u32 = 0x001F_E000;

/// The two sectors a record alternates between.
const SECTORS: [u32; 2] = [BOND_BASE, BOND_BASE + ERASE_SIZE as u32];

/// Reads and writes the persisted bond.
pub struct BondStore {
    flash: Flash<'static, Blocking, FLASH_SIZE>,
    /// Index in [`SECTORS`] of the newest valid record.
    active: usize,
    /// Sequence number of the newest valid record, or 0 if there is none.
    sequence: u32,
}

impl BondStore {
    /// Creates a store over the RP2350 flash.
    pub fn new(flash: Peri<'static, FLASH>) -> Self {
        Self {
            flash: Flash::new_blocking(flash),
            active: 0,
            sequence: 0,
        }
    }

    /// Returns the newest bond, if any sector holds a valid record.
    pub fn load(&mut self) -> Option<Bond> {
        let mut best: Option<Bond> = None;
        let mut best_index = 0;

        for (index, offset) in SECTORS.iter().enumerate() {
            let mut record = [0u8; RECORD_LEN];
            if self.flash.blocking_read(*offset, &mut record).is_err() {
                continue;
            }
            let Some(bond) = decode(&record) else {
                continue;
            };
            if best.is_none_or(|current| bond.sequence > current.sequence) {
                best = Some(bond);
                best_index = index;
            }
        }

        self.active = best_index;
        self.sequence = best.map_or(0, |bond| bond.sequence);
        best
    }

    /// Persists `addr` and `key`, replacing the previous bond.
    ///
    /// This erases a 4 KiB sector and programs one page, which stalls the core
    /// (interrupts are disabled) for a few tens of milliseconds. Call it when
    /// the link is quiet, for example right after pairing completes.
    pub fn save(&mut self, addr: BdAddr, key: LinkKey) -> Result<(), FlashError> {
        let bond = Bond {
            addr,
            key,
            sequence: self.sequence.wrapping_add(1),
        };
        let index = self.active ^ 1;
        let offset = SECTORS[index];

        let mut record = [0u8; RECORD_LEN];
        encode(&bond, &mut record);

        self.flash
            .blocking_erase(offset, offset + ERASE_SIZE as u32)?;
        self.flash.blocking_write(offset, &record)?;

        self.active = index;
        self.sequence = bond.sequence;
        Ok(())
    }

    /// Forgets the stored bond.
    ///
    /// Erasing a sector stalls the core (interrupts are disabled) for tens of
    /// milliseconds, so this belongs on the quiet path like [`BondStore::save`].
    /// Both sectors are erased, so neither the newest record nor the one kept
    /// for an interrupted write survives: a bond the peer has rejected must not
    /// come back on the next boot.
    pub fn clear(&mut self) -> Result<(), FlashError> {
        for offset in SECTORS {
            self.flash
                .blocking_erase(offset, offset + ERASE_SIZE as u32)?;
        }
        self.active = 0;
        self.sequence = 0;
        Ok(())
    }
}
