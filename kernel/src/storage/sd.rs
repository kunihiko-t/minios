use super::SectorReader;

// SDHC/SDXC専用のread-only SPI driver。CMD17によるsector読み取りだけを
// 行い、書込・消去・format系commandは一切送らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdError {
    Transport,
    Response(u8),
    Timeout,
    Voltage,
    Unsupported,
    Token(u8),
    Crc,
}

pub trait Bus {
    fn select(&mut self, active: bool) -> Result<(), SdError>;
    fn transfer(&mut self, tx: u8) -> Result<u8, SdError>;
    fn delay_ms(&mut self, milliseconds: u32);
}

pub struct SdCard<B> {
    bus: B,
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

// error時もcardをdeselectしてclockを送り、busをidle状態へ戻す。
// 選択されたまま放置すると次commandの応答が壊れる。
fn cleanup<B: Bus>(bus: &mut B) -> Result<(), SdError> {
    let select = bus.select(false);
    let transfer = bus.transfer(0xff).map(|_| ());
    match (select, transfer) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), _) => Err(error),
        (_, Err(error)) => Err(error),
    }
}

fn cmd<B: Bus>(bus: &mut B, command: u8, argument: u32, crc: u8) -> Result<u8, SdError> {
    bus.select(false)?;
    bus.transfer(0xff)?;
    bus.select(true)?;
    bus.transfer(0xff)?;

    let frame = [
        0x40 | command,
        (argument >> 24) as u8,
        (argument >> 16) as u8,
        (argument >> 8) as u8,
        argument as u8,
        crc,
    ];
    for &byte in &frame {
        bus.transfer(byte)?;
    }
    for _ in 0..16 {
        let response = bus.transfer(0xff)?;
        if response & 0x80 == 0 {
            return Ok(response);
        }
    }
    Err(SdError::Timeout)
}

fn read_bytes<B: Bus>(bus: &mut B, destination: &mut [u8]) -> Result<(), SdError> {
    for byte in destination {
        *byte = bus.transfer(0xff)?;
    }
    Ok(())
}

fn inner_init<B: Bus>(bus: &mut B) -> Result<(), SdError> {
    bus.delay_ms(1);
    bus.select(false)?;
    for _ in 0..10 {
        bus.transfer(0xff)?;
    }

    let mut idle = false;
    for _ in 0..10 {
        match cmd(bus, 0, 0, 0x95) {
            Ok(1) => {
                idle = true;
                break;
            }
            Ok(response) => return Err(SdError::Response(response)),
            Err(SdError::Timeout) => bus.delay_ms(1),
            Err(error) => return Err(error),
        }
    }
    if !idle {
        return Err(SdError::Timeout);
    }

    let response = cmd(bus, 8, 0x1aa, 0x87)?;
    if response != 1 {
        return Err(SdError::Response(response));
    }
    let mut echo = [0u8; 4];
    read_bytes(bus, &mut echo)?;
    if echo != [0, 0, 1, 0xaa] {
        return Err(SdError::Voltage);
    }

    let mut ready = false;
    for _ in 0..2_000 {
        let response = cmd(bus, 55, 0, 0x01)?;
        if response != 0 && response != 1 {
            return Err(SdError::Response(response));
        }
        match cmd(bus, 41, 0x4000_0000, 0x01)? {
            0 => {
                ready = true;
                break;
            }
            1 => bus.delay_ms(1),
            response => return Err(SdError::Response(response)),
        }
    }
    if !ready {
        return Err(SdError::Timeout);
    }

    let response = cmd(bus, 58, 0, 0x01)?;
    if response != 0 {
        return Err(SdError::Response(response));
    }
    let mut ocr = [0u8; 4];
    read_bytes(bus, &mut ocr)?;
    let ocr = u32::from_be_bytes(ocr);
    if ocr & (1 << 31) == 0 {
        return Err(SdError::Voltage);
    }
    if ocr & (1 << 30) == 0 {
        return Err(SdError::Unsupported);
    }
    if ocr & ((1 << 20) | (1 << 21)) == 0 {
        return Err(SdError::Voltage);
    }
    Ok(())
}

fn inner_read<B: Bus>(bus: &mut B, lba: u32, destination: &mut [u8; 512]) -> Result<(), SdError> {
    let response = cmd(bus, 17, lba, 0x01)?;
    if response != 0 {
        return Err(SdError::Response(response));
    }

    let mut data_token = false;
    for _ in 0..12_500 {
        let token = bus.transfer(0xff)?;
        if token == 0xff {
            continue;
        }
        if token == 0xfe {
            data_token = true;
            break;
        }
        return Err(SdError::Token(token));
    }
    if !data_token {
        return Err(SdError::Timeout);
    }

    read_bytes(bus, destination)?;
    let high = bus.transfer(0xff)?;
    let low = bus.transfer(0xff)?;
    let card_crc = ((high as u16) << 8) | low as u16;
    // GPIO bit-bangはnoiseに弱いため、data本体のCRC16を必ず照合する。
    if crc16(destination) != card_crc {
        return Err(SdError::Crc);
    }
    Ok(())
}

impl<B: Bus> SdCard<B> {
    pub fn init(mut bus: B) -> Result<Self, SdError> {
        match inner_init(&mut bus) {
            Ok(()) => cleanup(&mut bus).map(|()| Self { bus }),
            Err(error) => {
                let _ = cleanup(&mut bus);
                Err(error)
            }
        }
    }
}

impl<B: Bus> SectorReader for SdCard<B> {
    type Error = SdError;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Self::Error> {
        match inner_read(&mut self.bus, lba, destination) {
            Ok(()) => cleanup(&mut self.bus),
            Err(error) => {
                let _ = cleanup(&mut self.bus);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
impl<B> SdCard<B> {
    pub fn into_bus(self) -> B {
        self.bus
    }

    pub fn bus(&self) -> &B {
        &self.bus
    }

    pub fn assume_initialized_for_test(bus: B) -> Self {
        Self { bus }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{Bus, SdCard, SdError};
    use crate::storage::SectorReader;
    use std::vec::Vec;

    #[derive(Clone, Copy)]
    enum Scenario {
        SuccessfulInit,
        InitVoltageMismatch,
        InitTimeout,
        ZeroSector,
        PatternSector,
        BadCrc,
        BadToken,
        TransportFailure,
    }

    pub struct FakeBus {
        scenario: Scenario,
        selected: bool,
        waiting_for_frame: bool,
        frame: [u8; 6],
        frame_len: usize,
        response: Vec<u8>,
        commands: Vec<u8>,
        frames: Vec<[u8; 6]>,
        last_command: (u8, u32),
        fail_once: bool,
        cmd55_response: u8,
        ocr: u32,
    }

    impl FakeBus {
        fn new(scenario: Scenario) -> Self {
            Self {
                scenario,
                selected: false,
                waiting_for_frame: false,
                frame: [0; 6],
                frame_len: 0,
                response: Vec::new(),
                commands: Vec::new(),
                frames: Vec::new(),
                last_command: (0, 0),
                fail_once: false,
                cmd55_response: 1,
                // power-up完了、SDHC/SDXC、3.2-3.3V。
                ocr: 0xc010_0000,
            }
        }

        fn successful_init() -> Self {
            Self::new(Scenario::SuccessfulInit)
        }

        fn initialized_with_zero_sector() -> Self {
            Self::new(Scenario::ZeroSector)
        }

        fn initialized_with_pattern_sector() -> Self {
            Self::new(Scenario::PatternSector)
        }

        fn initialized_with_bad_crc() -> Self {
            Self::new(Scenario::BadCrc)
        }

        fn initialized_with_bad_token() -> Self {
            Self::new(Scenario::BadToken)
        }

        fn initialized_with_transport_failure() -> Self {
            let mut bus = Self::new(Scenario::TransportFailure);
            bus.fail_once = true;
            bus
        }

        fn voltage_mismatch() -> Self {
            Self::new(Scenario::InitVoltageMismatch)
        }

        fn unsupported_ocr() -> Self {
            Self::successful_init().with_ocr(0x8010_0000)
        }

        fn with_ocr(mut self, ocr: u32) -> Self {
            self.ocr = ocr;
            self
        }

        fn with_cmd55_response(mut self, response: u8) -> Self {
            self.cmd55_response = response;
            self
        }

        fn frames(&self) -> Vec<[u8; 6]> {
            self.frames.clone()
        }

        fn init_timeout() -> Self {
            Self::new(Scenario::InitTimeout)
        }

        fn commands(&self) -> Vec<u8> {
            self.commands.clone()
        }

        fn is_selected(&self) -> bool {
            self.selected
        }

        fn last_command(&self) -> (u8, u32) {
            self.last_command
        }

        fn command_response(&mut self, command: u8) {
            self.response.clear();
            match self.scenario {
                Scenario::SuccessfulInit => match command {
                    0 => self.response.push(1),
                    8 => self.response.extend_from_slice(&[1, 0, 0, 1, 0xaa]),
                    55 => self.response.push(self.cmd55_response),
                    41 => self.response.push(0),
                    58 => {
                        self.response.push(0);
                        self.response.extend_from_slice(&self.ocr.to_be_bytes());
                    }
                    _ => panic!("unexpected command {command}"),
                },
                Scenario::InitVoltageMismatch => match command {
                    0 => self.response.push(1),
                    8 => self.response.extend_from_slice(&[1, 0, 0, 1, 0xab]),
                    _ => panic!("unexpected command {command}"),
                },
                Scenario::InitTimeout => {
                    if command != 0 {
                        panic!("unexpected command {command}");
                    }
                    self.response.push(0xff);
                }
                Scenario::ZeroSector | Scenario::BadCrc | Scenario::BadToken => {
                    if command != 17 {
                        panic!("unexpected command {command}");
                    }
                    self.response.push(0);
                    self.response.push(match self.scenario {
                        Scenario::ZeroSector | Scenario::BadCrc => 0xfe,
                        Scenario::BadToken => 0xfd,
                        _ => unreachable!(),
                    });
                    self.response.extend_from_slice(&[0; 512]);
                    if matches!(self.scenario, Scenario::BadCrc) {
                        self.response.extend_from_slice(&[0xff, 0xff]);
                    } else {
                        self.response.extend_from_slice(&[0, 0]);
                    }
                }
                Scenario::PatternSector => {
                    if command != 17 {
                        panic!("unexpected command {command}");
                    }
                    let sector = pattern_sector();
                    self.response.extend_from_slice(&[0, 0xfe]);
                    self.response.extend_from_slice(&sector);
                    self.response
                        .extend_from_slice(&super::crc16(&sector).to_be_bytes());
                }
                Scenario::TransportFailure => {
                    if command != 17 {
                        panic!("unexpected command {command}");
                    }
                    self.response.push(0);
                    self.response.push(0xfe);
                }
            }
        }
    }

    // 各byteが位置で変わり、CRC16の上位byteも0にならないsector。
    fn pattern_sector() -> [u8; 512] {
        let mut sector = [0; 512];
        for (index, byte) in sector.iter_mut().enumerate() {
            *byte = (index * 7 + 3) as u8;
        }
        sector
    }

    impl Bus for FakeBus {
        fn select(&mut self, active: bool) -> Result<(), SdError> {
            self.selected = active;
            if active {
                self.waiting_for_frame = true;
                self.frame_len = 0;
            }
            Ok(())
        }

        fn transfer(&mut self, tx: u8) -> Result<u8, SdError> {
            if self.fail_once && self.selected && !self.waiting_for_frame && self.frame_len == 6 {
                self.fail_once = false;
                return Err(SdError::Transport);
            }
            if !self.selected {
                return Ok(0xff);
            }
            if self.waiting_for_frame {
                if tx != 0xff {
                    panic!("missing command preamble");
                }
                self.waiting_for_frame = false;
                return Ok(0xff);
            }
            if self.frame_len < self.frame.len() {
                self.frame[self.frame_len] = tx;
                self.frame_len += 1;
                if self.frame_len == self.frame.len() {
                    let command = self.frame[0] & 0x3f;
                    let argument = u32::from_be_bytes([
                        self.frame[1],
                        self.frame[2],
                        self.frame[3],
                        self.frame[4],
                    ]);
                    if !matches!(command, 0 | 8 | 17 | 41 | 55 | 58) {
                        panic!("unexpected command {command}");
                    }
                    self.commands.push(command);
                    self.frames.push(self.frame);
                    self.last_command = (command, argument);
                    self.command_response(command);
                }
                return Ok(0xff);
            }
            if self.response.is_empty() {
                return Ok(0xff);
            }
            Ok(self.response.remove(0))
        }

        fn delay_ms(&mut self, _milliseconds: u32) {}
    }

    impl Drop for FakeBus {
        fn drop(&mut self) {
            assert!(!self.selected, "fake bus dropped while selected");
        }
    }

    #[test]
    fn crc16_matches_the_standard_vector() {
        assert_eq!(super::crc16(b"123456789"), 0x31c3);
    }

    #[test]
    fn initialization_sends_only_the_read_only_command_sequence() {
        let mut bus = FakeBus::successful_init();
        let card = SdCard::init(bus).unwrap();
        bus = card.into_bus();
        assert_eq!(bus.commands(), [0, 8, 55, 41, 58]);
        assert!(!bus.is_selected());
    }

    #[test]
    fn sector_read_uses_the_lba_as_the_cmd17_argument() {
        let bus = FakeBus::initialized_with_zero_sector();
        let mut card = SdCard::assume_initialized_for_test(bus);
        let mut sector = [0xff; 512];
        // 4 byteがすべて異なるLBAで、frame上のbyte位置まで確かめる。
        card.read_sector(0x0102_0304, &mut sector).unwrap();
        assert_eq!(card.bus().last_command(), (17, 0x0102_0304));
        assert_eq!(sector, [0; 512]);
    }

    // Catches a command frame with misplaced argument bytes or the wrong
    // CRC: CMD0 and CMD8 are CRC-checked even in SPI mode, CMD8 must carry
    // the 0x1AA check pattern, and ACMD41 must announce high capacity.
    #[test]
    fn initialization_frames_carry_each_argument_big_endian_with_its_crc() {
        let card = SdCard::init(FakeBus::successful_init()).unwrap();

        assert_eq!(
            card.into_bus().frames(),
            [
                [0x40, 0, 0, 0, 0, 0x95],
                [0x48, 0, 0, 0x01, 0xaa, 0x87],
                [0x77, 0, 0, 0, 0, 0x01],
                [0x69, 0x40, 0, 0, 0, 0x01],
                [0x7a, 0, 0, 0, 0, 0x01],
            ]
        );
    }

    // Catches a sector read that loses data bytes or checks only the low
    // byte of the card's CRC16: a patterned sector whose CRC has a nonzero
    // high byte must arrive intact.
    #[test]
    fn a_patterned_sector_arrives_intact_under_its_full_crc16() {
        let bus = FakeBus::initialized_with_pattern_sector();
        let mut card = SdCard::assume_initialized_for_test(bus);
        let mut sector = [0; 512];
        assert_ne!(super::crc16(&pattern_sector()) >> 8, 0);

        assert_eq!(card.read_sector(0, &mut sector), Ok(()));

        assert_eq!(sector, pattern_sector());
        assert!(!card.bus().is_selected());
    }

    // Catches the OCR checks loosened or narrowed: the card must report that
    // power-up finished and offer 3.2-3.3 V or 3.3-3.4 V, and either
    // voltage bit alone is enough.
    #[test]
    fn ocr_must_report_power_up_and_a_supported_voltage_window() {
        for (ocr, expected) in [
            (0xc010_0000, Ok(())),
            (0xc020_0000, Ok(())),
            // power-up未完了
            (0x4010_0000, Err(SdError::Voltage)),
            // 3.1-3.2Vだけ
            (0xc008_0000, Err(SdError::Voltage)),
        ] {
            let bus = FakeBus::successful_init().with_ocr(ocr);
            assert_eq!(SdCard::init(bus).map(|_| ()), expected, "{ocr:#010x}");
        }
    }

    // Catches the CMD55 check rejecting a ready card or accepting an error:
    // R1 may be 0 (ready) or 1 (idle), and any error bit stops init.
    #[test]
    fn cmd55_accepts_ready_or_idle_and_stops_on_error_bits() {
        let ready = FakeBus::successful_init().with_cmd55_response(0);
        assert!(SdCard::init(ready).is_ok());

        // illegal commandとidle
        let unsupported = FakeBus::successful_init().with_cmd55_response(0x05);
        assert_eq!(
            SdCard::init(unsupported).err(),
            Some(SdError::Response(0x05))
        );
    }

    #[test]
    fn bad_data_crc_is_rejected_and_chip_select_is_released() {
        let bus = FakeBus::initialized_with_bad_crc();
        let mut card = SdCard::assume_initialized_for_test(bus);
        let mut sector = [0; 512];
        assert_eq!(card.read_sector(0, &mut sector), Err(SdError::Crc));
        assert!(!card.bus().is_selected());
    }

    #[test]
    fn cmd8_voltage_mismatch_is_rejected_and_chip_select_is_released() {
        let bus = FakeBus::voltage_mismatch();
        assert_eq!(SdCard::init(bus).err(), Some(SdError::Voltage));
    }

    #[test]
    fn non_sdhc_ocr_is_rejected_and_chip_select_is_released() {
        let bus = FakeBus::unsupported_ocr();
        assert_eq!(SdCard::init(bus).err(), Some(SdError::Unsupported));
    }

    #[test]
    fn initialization_timeout_is_reported() {
        let bus = FakeBus::init_timeout();
        assert_eq!(SdCard::init(bus).err(), Some(SdError::Timeout));
    }

    #[test]
    fn bad_data_token_is_rejected_and_chip_select_is_released() {
        let bus = FakeBus::initialized_with_bad_token();
        let mut card = SdCard::assume_initialized_for_test(bus);
        let mut sector = [0; 512];
        assert_eq!(card.read_sector(0, &mut sector), Err(SdError::Token(0xfd)));
        assert!(!card.bus().is_selected());
    }

    #[test]
    fn transport_failure_releases_chip_select() {
        let bus = FakeBus::initialized_with_transport_failure();
        let mut card = SdCard::assume_initialized_for_test(bus);
        let mut sector = [0; 512];
        assert_eq!(card.read_sector(0, &mut sector), Err(SdError::Transport));
        assert!(!card.bus().is_selected());
    }
}
