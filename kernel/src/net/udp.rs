//! UDP datagramの最小codec。送信はRFC 768のpseudo headerを含めたchecksumを
//! 書く。受信は長さを検査し、checksumが0でなければ検証して、合わない
//! datagramを捨てる（RFC 1122 4.1.3.4）。

use crate::net::ipv4::{PROTO_UDP, fold_checksum, sum_words};

/// sport/dport/len/checksumのUDP header長。
pub const UDP_HEADER_LEN: usize = 8;

/// parse済みのUDP datagram。
pub struct UdpDatagram<'a> {
    pub src_port: u16,
    pub dst_port: u16,
    pub data: &'a [u8],
}

/// pseudo header（送信元と宛先のIPv4 address、0、protocol番号17、UDP長）と
/// `datagram`全体の1の補数和から、補数を取った値を返す。checksum欄を0に
/// した`datagram`なら書き込む値になり、受信したままの`datagram`なら、
/// checksumが正しいときに0になる。
fn pseudo_header_checksum(src_ip: [u8; 4], dst_ip: [u8; 4], datagram: &[u8]) -> u16 {
    let mut sum = sum_words(0, &src_ip);
    sum = sum_words(sum, &dst_ip);
    sum += u32::from(PROTO_UDP);
    sum += datagram.len() as u32;
    fold_checksum(sum_words(sum, datagram))
}

/// `buf`へ`src_ip`から`dst_ip`へ送るUDP datagramを組み立て、全体の長さを
/// 返す。`buf`が短いかdataが大きすぎると`None`。
pub fn encode_datagram(
    buf: &mut [u8],
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    data: &[u8],
) -> Option<usize> {
    let total = UDP_HEADER_LEN + data.len();
    if buf.len() < total || total > u16::MAX as usize {
        return None;
    }
    buf[0..2].copy_from_slice(&src_port.to_be_bytes());
    buf[2..4].copy_from_slice(&dst_port.to_be_bytes());
    buf[4..6].copy_from_slice(&(total as u16).to_be_bytes());
    buf[6..8].fill(0);
    buf[UDP_HEADER_LEN..total].copy_from_slice(data);
    // 0は「checksumを計算していない」印に予約されているため、計算した値が
    // 0なら、1の補数で同じ値を表す0xffffを書く。
    let checksum = match pseudo_header_checksum(src_ip, dst_ip, &buf[..total]) {
        0 => 0xffff,
        checksum => checksum,
    };
    buf[6..8].copy_from_slice(&checksum.to_be_bytes());
    Some(total)
}

/// `src_ip`から`dst_ip`へ届いた`packet`を検査し、headerのlenと整合し、
/// checksumが0か正しいdatagramを返す。checksumはheaderのlenまでを覆う。
pub fn parse_datagram(src_ip: [u8; 4], dst_ip: [u8; 4], packet: &[u8]) -> Option<UdpDatagram<'_>> {
    if packet.len() < UDP_HEADER_LEN {
        return None;
    }
    let len = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    if len < UDP_HEADER_LEN || packet.len() < len {
        return None;
    }
    let checksum = u16::from_be_bytes([packet[6], packet[7]]);
    if checksum != 0 && pseudo_header_checksum(src_ip, dst_ip, &packet[..len]) != 0 {
        return None;
    }
    Some(UdpDatagram {
        src_port: u16::from_be_bytes([packet[0], packet[1]]),
        dst_port: u16::from_be_bytes([packet[2], packet[3]]),
        data: &packet[UDP_HEADER_LEN..len],
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    const GUEST: [u8; 4] = [10, 0, 2, 15];
    const GATEWAY: [u8; 4] = [10, 0, 2, 2];

    #[test]
    fn datagram_round_trips_through_parse() {
        let data = b"hello";
        let mut buf = [0u8; 64];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 49152, 7777, data).expect("fits");
        assert_eq!(len, UDP_HEADER_LEN + 5);
        let dgram = parse_datagram(GUEST, GATEWAY, &buf[..len]).expect("valid");
        assert_eq!(dgram.src_port, 49152);
        assert_eq!(dgram.dst_port, 7777);
        assert_eq!(dgram.data, data);
    }

    #[test]
    fn encode_datagram_writes_the_pseudo_header_checksum() {
        let mut buf = [0u8; 64];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 49152, 7777, b"hello").expect("fits");
        // 10.0.2.15:49152から10.0.2.2:7777への"hello"。checksumは0xc58f。
        assert_eq!(
            &buf[..len],
            &[
                0xc0, 0x00, 0x1e, 0x61, 0x00, 0x0d, 0xc5, 0x8f, b'h', b'e', b'l', b'l', b'o'
            ]
        );
    }

    #[test]
    fn a_checksum_that_computes_to_zero_is_sent_as_ffff() {
        // data末尾の2 byteを、そこが0のときのchecksumにすると、全体の和は
        // 0xffffになり、計算したchecksumは0になる。
        let mut buf = [0u8; 64];
        encode_datagram(&mut buf, GUEST, GATEWAY, 1, 2, &[0, 0]).expect("fits");
        let filler = [buf[6], buf[7]];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 1, 2, &filler).expect("fits");
        assert_eq!(u16::from_be_bytes([buf[6], buf[7]]), 0xffff);
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..len]).is_some());
    }

    #[test]
    fn parse_datagram_drops_a_wrong_checksum_and_accepts_zero() {
        let mut buf = [0u8; 64];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 49152, 7777, b"hello").expect("fits");
        // pseudo headerの送信元addressが違えば、同じbyte列でも合わない。
        // 送信元と宛先を入れ替えただけでは和が変わらないため、別のaddressにする。
        assert!(parse_datagram([10, 0, 2, 3], GATEWAY, &buf[..len]).is_none());
        // dataを1 byte壊す。
        buf[UDP_HEADER_LEN] ^= 0x01;
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..len]).is_none());
        // checksum欄が0なら、送信側が計算しなかった印として検証しない。
        buf[6..8].fill(0);
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..len]).is_some());
    }

    // Catches parse_datagram trusting a length it should refuse. The checksum
    // field of each bad copy is 0, which skips verification, so the length
    // check alone has to refuse it before the payload is sliced.
    #[test]
    fn parse_datagram_rejects_length_mismatches() {
        let mut buf = [0u8; 64];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 1, 2, b"ab").expect("fits");
        buf[6..8].fill(0);
        // headerのlenが実packetより大きい。
        buf[4..6].copy_from_slice(&100u16.to_be_bytes());
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..len]).is_none());
        // header未満のlen。
        buf[4..6].copy_from_slice(&(UDP_HEADER_LEN as u16 - 1).to_be_bytes());
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..len]).is_none());
        // packet自体が短い。
        assert!(parse_datagram(GUEST, GATEWAY, &buf[..4]).is_none());
    }

    // Catches parse_datagram refusing datagrams it must take: one with no
    // data (a bare 8-byte header), and one whose header length is shorter
    // than the IP payload, where the bytes after the length are not data.
    #[test]
    fn parse_datagram_accepts_empty_and_trailing_byte_datagrams() {
        let mut buf = [0u8; 64];
        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 1, 2, &[]).expect("fits");
        assert_eq!(len, UDP_HEADER_LEN);
        let datagram = parse_datagram(GUEST, GATEWAY, &buf[..len]).expect("an empty datagram");
        assert!(datagram.data.is_empty());

        let len = encode_datagram(&mut buf, GUEST, GATEWAY, 1, 2, b"ab").expect("fits");
        let datagram =
            parse_datagram(GUEST, GATEWAY, &buf[..len + 3]).expect("trailing bytes are ignored");
        assert_eq!(datagram.data, b"ab");
    }

    // Catches off-by-one size checks in encode_datagram: a buffer exactly as
    // long as the datagram is enough and one byte less is refused, and the
    // largest datagram the 16-bit length can describe is built while one
    // byte more is refused.
    #[test]
    fn encode_datagram_fits_exact_buffers_and_the_largest_length() {
        let mut exact = [0u8; UDP_HEADER_LEN + 2];
        assert_eq!(
            encode_datagram(&mut exact, GUEST, GATEWAY, 1, 2, b"ab"),
            Some(UDP_HEADER_LEN + 2)
        );
        let mut short = [0u8; UDP_HEADER_LEN + 1];
        assert_eq!(
            encode_datagram(&mut short, GUEST, GATEWAY, 1, 2, b"ab"),
            None
        );

        let max = usize::from(u16::MAX);
        let mut big = std::vec![0u8; max + 1];
        let largest = std::vec![0u8; max - UDP_HEADER_LEN];
        assert_eq!(
            encode_datagram(&mut big, GUEST, GATEWAY, 1, 2, &largest),
            Some(max)
        );
        assert_eq!(u16::from_be_bytes([big[4], big[5]]), u16::MAX);
        let too_large = std::vec![0u8; max - UDP_HEADER_LEN + 1];
        assert_eq!(
            encode_datagram(&mut big, GUEST, GATEWAY, 1, 2, &too_large),
            None
        );
    }
}
