//! The wire protocol of the `maint` tool image (version 1), shared by the firmware and the host.
//!
//! `maint` is a small image flashed in place of a node's app so a host can read and write the
//! node's bond store, internal `/lfs` and external `/ext` flash over USB CDC. This crate holds
//! what both ends must agree on, with no dependencies and no allocation:
//!
//! - [`frame`]: the frame format, its encoder and decoder, and a streaming [`frame::Receiver`];
//! - [`crc`]: the CRC-32 that protects every frame;
//! - [`sha256`]: the digest the device computes over a region;
//! - [`args`]: the payload layouts of each command and of the INFO reply;
//! - the [`Cmd`], [`Status`] and [`Region`] enums.
//!
//! Frames are `magic cmd/status seq len16 payload crc32`, all multi-byte fields little-endian.
//! The decoder treats its input as untrusted: every length is bounded before it is used, it never
//! panics, and it returns a borrowed view instead of copying.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

pub mod args;
pub mod crc;
pub mod frame;
pub mod sha256;

pub use frame::{DecodeError, EncodeError, Receiver, Request, Response};

/// Protocol version reported by INFO.
pub const PROTOCOL_VERSION: u8 = 1;
/// First byte of a request frame.
pub const REQUEST_MAGIC: u8 = 0xA5;
/// First byte of a response frame.
pub const RESPONSE_MAGIC: u8 = 0x5A;
/// Bytes in front of the payload: magic, command or status, sequence, 16-bit length.
pub const HEADER_LEN: usize = 5;
/// Bytes after the payload: the CRC-32.
pub const TRAILER_LEN: usize = 4;
/// Bytes of one erase sector, the unit of WRITE_SECTOR.
pub const SECTOR_LEN: usize = 4096;
/// Most data bytes one frame carries (a full sector or a READ reply).
pub const MAX_DATA: usize = 4096;
/// Room for the command arguments in front of the data (a region, an offset, a length).
pub const MAX_ARGS: usize = 16;
/// Largest payload: [`MAX_DATA`] bytes plus the arguments. The data cap is 4096 bytes; the
/// arguments of WRITE_SECTOR (5 bytes) ride in the same frame as the sector, so the payload
/// limit is a little above 4096.
pub const MAX_PAYLOAD: usize = MAX_DATA + MAX_ARGS;
/// Largest frame on the wire.
pub const MAX_FRAME: usize = HEADER_LEN + MAX_PAYLOAD + TRAILER_LEN;

macro_rules! code_enum {
    (
        $(#[$meta:meta])*
        $name:ident { $( $(#[$vmeta:meta])* $variant:ident = $val:literal ),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name {
            $( $(#[$vmeta])* $variant = $val ),+
        }

        impl $name {
            /// Every value, in code order.
            pub const ALL: &'static [$name] = &[ $( $name::$variant ),+ ];

            /// The value with wire code `code`, if there is one.
            pub const fn from_code(code: u8) -> Option<$name> {
                match code {
                    $( $val => Some($name::$variant), )+
                    _ => None,
                }
            }

            /// The wire code.
            pub const fn code(self) -> u8 {
                self as u8
            }
        }
    };
}

code_enum! {
    /// A request command.
    Cmd {
        /// Reports the protocol version, the board, the regions on offer and the chip id.
        Info = 1,
        /// Reads up to [`MAX_DATA`] bytes of a region.
        Read = 2,
        /// Erases one 4 KiB sector of a region, programs it, reads it back and compares.
        WriteSector = 3,
        /// SHA-256 of a range of a region.
        Sha256 = 4,
        /// Sets the bootloader request and resets, so the UF2 drive appears.
        ToBootloader = 5,
    }
}

code_enum! {
    /// The outcome of a request, the first byte after the magic of a response.
    Status {
        /// Done.
        Ok = 0,
        /// The command code is not known.
        BadCmd = 1,
        /// The payload is malformed (wrong length for the command).
        BadArgs = 2,
        /// The region is unknown or not on offer on this board.
        BadRegion = 3,
        /// The offset or length reaches outside the region.
        Range = 4,
        /// WRITE_SECTOR offset is not a multiple of the sector size.
        Align = 5,
        /// The read-back after programming did not match.
        Verify = 6,
        /// The flash did not answer or failed.
        Flash = 7,
    }
}

code_enum! {
    /// A flash window the host may read and write. Offsets are relative to the region.
    Region {
        /// The bond store (internal flash).
        Bond = 1,
        /// The internal `/lfs` volume.
        Lfs = 2,
        /// The external QSPI flash, offered only when its JEDEC id matches the board.
        Ext = 3,
    }
}

impl Region {
    /// A dense index, 0 to 2, for tables.
    pub const fn index(self) -> usize {
        self as usize - 1
    }
}

impl core::fmt::Display for Region {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Region::Bond => "bond",
            Region::Lfs => "lfs",
            Region::Ext => "ext",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_unknown_codes_are_none() {
        for &c in Cmd::ALL {
            assert_eq!(Cmd::from_code(c.code()), Some(c));
        }
        for &s in Status::ALL {
            assert_eq!(Status::from_code(s.code()), Some(s));
        }
        for &r in Region::ALL {
            assert_eq!(Region::from_code(r.code()), Some(r));
            assert_eq!(Region::ALL[r.index()], r);
        }
        assert_eq!(Cmd::from_code(0), None);
        assert_eq!(Cmd::from_code(6), None);
        assert_eq!(Status::from_code(8), None);
        assert_eq!(Region::from_code(0), None);
        assert_eq!(Region::from_code(4), None);
    }

    #[test]
    fn limits_fit_a_length_field() {
        const { assert!(MAX_PAYLOAD <= u16::MAX as usize) };
        const { assert!(MAX_ARGS > 5) };
    }
}
