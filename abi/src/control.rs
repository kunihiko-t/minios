mod proc_exit;
mod ready;

pub use proc_exit::{PROC_EXIT_PAYLOAD_LEN, ProcExitPayload, ProcExitPayloadError};
pub use ready::{READY_PAYLOAD_LEN, ReadyPayload, ReadyPayloadError};

pub const FRAME_MAGIC: [u8; 4] = *b"MCF1";
pub const FRAME_HEADER_LEN: usize = 12;
pub const FRAME_MAX_PAYLOAD_LEN: u32 = 64 * 1024;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Ready = 1,
    Stdout = 2,
    Stderr = 3,
    Exit = 4,
    GuestError = 5,
    Diagnostic = 6,
    Stdin = 7,
    ProcExit = 8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub kind: FrameKind,
    pub payload_len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    WrongLength,
    WrongMagic,
    UnknownKind,
    NonZeroFlags,
    NonZeroReserved,
    PayloadTooLarge,
    WrongFixedPayloadLength,
    StdinFrameTooLarge,
}

impl FrameHeader {
    pub fn decode(bytes: &[u8]) -> Result<Self, ControlError> {
        if bytes.len() != FRAME_HEADER_LEN {
            return Err(ControlError::WrongLength);
        }
        if bytes[0..4] != FRAME_MAGIC {
            return Err(ControlError::WrongMagic);
        }
        let kind = FrameKind::from_byte(bytes[4]).ok_or(ControlError::UnknownKind)?;
        if bytes[5] != 0 {
            return Err(ControlError::NonZeroFlags);
        }
        if bytes[6..8] != [0; 2] {
            return Err(ControlError::NonZeroReserved);
        }
        let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        if payload_len > FRAME_MAX_PAYLOAD_LEN {
            return Err(ControlError::PayloadTooLarge);
        }
        let fixed_payload_len = match kind {
            FrameKind::Ready | FrameKind::Exit => Some(READY_PAYLOAD_LEN as u32),
            FrameKind::ProcExit => Some(PROC_EXIT_PAYLOAD_LEN as u32),
            _ => None,
        };
        if fixed_payload_len.is_some_and(|len| payload_len != len) {
            return Err(ControlError::WrongFixedPayloadLength);
        }
        // Stdinはkernel staging（read上限と同じ4 KiB）へ一度に載る長さだけ受理する。
        // 長さ0はEOFであり、ここでは拒否しない。
        if matches!(kind, FrameKind::Stdin) && payload_len > crate::syscall::MAX_READ_LEN as u32 {
            return Err(ControlError::StdinFrameTooLarge);
        }

        Ok(Self { kind, payload_len })
    }

    pub fn encode(self) -> [u8; FRAME_HEADER_LEN] {
        let mut bytes = [0; FRAME_HEADER_LEN];
        bytes[0..4].copy_from_slice(&FRAME_MAGIC);
        bytes[4] = self.kind as u8;
        bytes[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        bytes
    }
}

impl FrameKind {
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Ready),
            2 => Some(Self::Stdout),
            3 => Some(Self::Stderr),
            4 => Some(Self::Exit),
            5 => Some(Self::GuestError),
            6 => Some(Self::Diagnostic),
            7 => Some(Self::Stdin),
            8 => Some(Self::ProcExit),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_header_bytes() -> [u8; FRAME_HEADER_LEN] {
        let mut bytes = [0; FRAME_HEADER_LEN];
        bytes[0..4].copy_from_slice(b"MCF1");
        bytes[4] = FrameKind::Stdout as u8;
        bytes[8..12].copy_from_slice(&4096_u32.to_le_bytes());
        bytes
    }

    #[test]
    fn frame_header_round_trips() {
        let header = FrameHeader {
            kind: FrameKind::Stdout,
            payload_len: 4096,
        };

        let encoded = header.encode();
        let decoded = FrameHeader::decode(&encoded).unwrap();

        assert_eq!(decoded, header);
        assert_eq!(&encoded[0..4], b"MCF1");
    }

    #[test]
    fn rejects_headers_that_are_not_exactly_12_bytes() {
        let short = [0; FRAME_HEADER_LEN - 1];
        let long = [0; FRAME_HEADER_LEN + 1];

        for bytes in [&short[..], &long[..]] {
            assert_eq!(FrameHeader::decode(bytes), Err(ControlError::WrongLength));
        }
    }

    #[test]
    fn rejects_wrong_magic() {
        let mut bytes = valid_header_bytes();
        bytes[0] = b'X';

        assert_eq!(FrameHeader::decode(&bytes), Err(ControlError::WrongMagic));
    }

    #[test]
    fn rejects_unknown_kind() {
        let mut bytes = valid_header_bytes();
        bytes[4] = 9;

        assert_eq!(FrameHeader::decode(&bytes), Err(ControlError::UnknownKind));
    }

    #[test]
    fn rejects_non_zero_flags() {
        let mut bytes = valid_header_bytes();
        bytes[5] = 1;

        assert_eq!(FrameHeader::decode(&bytes), Err(ControlError::NonZeroFlags));
    }

    #[test]
    fn rejects_non_zero_reserved() {
        let mut bytes = valid_header_bytes();
        bytes[6] = 1;

        assert_eq!(
            FrameHeader::decode(&bytes),
            Err(ControlError::NonZeroReserved)
        );
    }

    #[test]
    fn rejects_payload_larger_than_64_kibibytes() {
        let mut bytes = valid_header_bytes();
        bytes[8..12].copy_from_slice(&(FRAME_MAX_PAYLOAD_LEN + 1).to_le_bytes());

        assert_eq!(
            FrameHeader::decode(&bytes),
            Err(ControlError::PayloadTooLarge)
        );
    }

    #[test]
    fn rejects_ready_and_exit_with_wrong_fixed_payload_length() {
        let mut ready = valid_header_bytes();
        ready[4] = FrameKind::Ready as u8;
        ready[8..12].copy_from_slice(&3_u32.to_le_bytes());

        let mut exit = valid_header_bytes();
        exit[4] = FrameKind::Exit as u8;
        exit[8..12].copy_from_slice(&5_u32.to_le_bytes());

        for bytes in [ready, exit] {
            assert_eq!(
                FrameHeader::decode(&bytes),
                Err(ControlError::WrongFixedPayloadLength)
            );
        }
    }

    #[test]
    fn ready_payload_uses_two_little_endian_u16_fields() {
        let payload = ReadyPayload {
            abi_major: 0x1234,
            abi_minor: 0xabcd,
        };

        let encoded = payload.encode();

        assert_eq!(encoded, [0x34, 0x12, 0xcd, 0xab]);
        assert_eq!(ReadyPayload::decode(&encoded), Ok(payload));
    }

    #[test]
    fn ready_payload_rejects_non_four_byte_slices() {
        let short = [0; READY_PAYLOAD_LEN - 1];
        let long = [0; READY_PAYLOAD_LEN + 1];

        for bytes in [&short[..], &long[..]] {
            assert_eq!(
                ReadyPayload::decode(bytes),
                Err(ReadyPayloadError::WrongLength)
            );
        }
    }

    #[test]
    fn valid_ready_and_exit_headers_match_their_four_byte_payloads() {
        let ready_payload = ReadyPayload {
            abi_major: crate::boot::BOOT_ABI_MAJOR,
            abi_minor: crate::boot::BOOT_ABI_MINOR,
        }
        .encode();
        let ready_header = FrameHeader {
            kind: FrameKind::Ready,
            payload_len: READY_PAYLOAD_LEN as u32,
        };
        assert_eq!(ready_payload, [1, 0, 3, 0]);
        assert_eq!(
            FrameHeader::decode(&ready_header.encode()),
            Ok(ready_header)
        );

        let exit_payload = 42_u32.to_le_bytes();
        let exit_header = FrameHeader {
            kind: FrameKind::Exit,
            payload_len: exit_payload.len() as u32,
        };
        assert_eq!(exit_payload, [42, 0, 0, 0]);
        assert_eq!(FrameHeader::decode(&exit_header.encode()), Ok(exit_header));
    }

    #[test]
    fn proc_exit_payload_round_trips_and_has_fixed_length() {
        let payload = ProcExitPayload { pid: 3, code: 42 };
        let encoded = payload.encode();

        assert_eq!(ProcExitPayload::decode(&encoded), Ok(payload));
        assert_eq!(
            ProcExitPayload::decode(&encoded[..4]),
            Err(ProcExitPayloadError::WrongLength)
        );

        let header = FrameHeader {
            kind: FrameKind::ProcExit,
            payload_len: PROC_EXIT_PAYLOAD_LEN as u32,
        };
        assert_eq!(FrameHeader::decode(&header.encode()), Ok(header));

        let wrong = FrameHeader {
            kind: FrameKind::ProcExit,
            payload_len: READY_PAYLOAD_LEN as u32,
        };
        assert_eq!(
            FrameHeader::decode(&wrong.encode()),
            Err(ControlError::WrongFixedPayloadLength)
        );
    }

    #[test]
    fn stdin_round_trips_and_accepts_zero_length_eof() {
        for payload_len in [0, 1, crate::syscall::MAX_READ_LEN as u32] {
            let header = FrameHeader {
                kind: FrameKind::Stdin,
                payload_len,
            };

            assert_eq!(FrameHeader::decode(&header.encode()), Ok(header));
        }
    }

    #[test]
    fn rejects_stdin_larger_than_the_read_limit() {
        let mut bytes = valid_header_bytes();
        bytes[4] = FrameKind::Stdin as u8;
        bytes[8..12].copy_from_slice(&(crate::syscall::MAX_READ_LEN as u32 + 1).to_le_bytes());

        assert_eq!(
            FrameHeader::decode(&bytes),
            Err(ControlError::StdinFrameTooLarge)
        );
    }

    // Catches a kind byte that no longer decodes, or a kind numbered away from
    // the ABI reference's table: each of the eight kinds round-trips through
    // its documented byte.
    #[test]
    fn every_frame_kind_round_trips_through_its_documented_byte() {
        for (kind, byte, payload_len) in [
            (FrameKind::Ready, 1, READY_PAYLOAD_LEN as u32),
            (FrameKind::Stdout, 2, 5),
            (FrameKind::Stderr, 3, 5),
            (FrameKind::Exit, 4, READY_PAYLOAD_LEN as u32),
            (FrameKind::GuestError, 5, 5),
            (FrameKind::Diagnostic, 6, 5),
            (FrameKind::Stdin, 7, 5),
            (FrameKind::ProcExit, 8, PROC_EXIT_PAYLOAD_LEN as u32),
        ] {
            let header = FrameHeader { kind, payload_len };
            let bytes = header.encode();

            assert_eq!(bytes[4], byte, "{kind:?}");
            assert_eq!(FrameHeader::decode(&bytes), Ok(header), "{kind:?}");
        }
    }

    // Catches the payload limit losing its last byte: the ABI reference allows
    // a payload of exactly 64 KiB.
    #[test]
    fn accepts_a_payload_of_exactly_64_kibibytes() {
        let mut bytes = valid_header_bytes();
        bytes[8..12].copy_from_slice(&65_536_u32.to_le_bytes());

        assert_eq!(
            FrameHeader::decode(&bytes),
            Ok(FrameHeader {
                kind: FrameKind::Stdout,
                payload_len: 65_536,
            })
        );
    }
}
