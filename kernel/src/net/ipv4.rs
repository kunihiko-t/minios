//! IPv4 packet codec。option無しの20 byte headerだけを扱う最小実装。
//! checksumはRFC 1071のone's complement。fragmentationは対象外で、
//! 受信側はfragment付きpacketを落とす。

/// option無しIPv4 headerの長さ。
pub const IPV4_HEADER_LEN: usize = 20;

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_UDP: u8 = 17;

const VERSION_IHL: u8 = 0x45;
const DEFAULT_TTL: u8 = 64;

/// parse済みIPv4 packetの参照。
pub struct Ipv4Packet<'a> {
    pub src: [u8; 4],
    pub dst: [u8; 4],
    pub protocol: u8,
    pub payload: &'a [u8],
}

/// IPv4 interfaceの設定。`address`と`netmask`が自分のsubnetを決め、
/// subnetの外への送信は`gateway`へ任せる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Config {
    /// 自分のIPv4 address。
    pub address: [u8; 4],
    /// subnet mask。1のbitが`address`と一致する宛先を同じlink上とみなす。
    pub netmask: [u8; 4],
    /// default gateway。subnetの外の宛先へのframeはこのhostのMACへ送る。
    pub gateway: [u8; 4],
}

impl Ipv4Config {
    /// QEMU user-net（slirp）の既定のnetwork。guestは`10.0.2.15`で、
    /// subnetは`10.0.2.0/24`、gatewayの`10.0.2.2`はslirp自身である。
    pub const QEMU_USER_NET: Self = Self {
        address: [10, 0, 2, 15],
        netmask: [255, 255, 255, 0],
        gateway: [10, 0, 2, 2],
    };

    /// `dst`宛のpacketを載せたframeを最初に受け取るhost（next hop）を返す。
    /// 同じsubnetの宛先なら`dst`自身、subnetの外なら`gateway`である。
    /// IP headerの宛先は`dst`のままで、ethernetの宛先だけがnext hopになる。
    ///
    /// wireへ出せるunicastの宛先でなければ`None`を返す。
    /// - `0.0.0.0/8`（このnetwork）、`127.0.0.0/8`（loopback）、
    ///   `224.0.0.0/4`（multicast）、`240.0.0.0/4`（予約。limited broadcastの
    ///   `255.255.255.255`を含む）
    /// - 自分のsubnetのnetwork address（host部が全て0）とbroadcast
    ///   （host部が全て1）。host部が1 bit以下の`/31`と`/32`には無い
    /// - 自分自身。loopbackを持たないため、自分宛ては送れない
    pub fn next_hop(&self, dst: [u8; 4]) -> Option<[u8; 4]> {
        if matches!(dst[0], 0 | 127 | 224..) || dst == self.address {
            return None;
        }
        let mask = u32::from_be_bytes(self.netmask);
        let target = u32::from_be_bytes(dst);
        if target & mask != u32::from_be_bytes(self.address) & mask {
            return Some(self.gateway);
        }
        let host = target & !mask;
        if (!mask).count_ones() >= 2 && (host == 0 || host == !mask) {
            return None;
        }
        Some(dst)
    }
}

/// 16 bitずつのone's complement checksum。IPv4 headerとICMP messageの
/// 両方で使う。`data`のlenは偶数でなくてよい（末尾は0 pad扱い）。
pub fn checksum(data: &[u8]) -> u16 {
    fold_checksum(sum_words(0, data))
}

/// `data`を16 bitのbig endianの語に区切って`sum`へ足す。奇数長の末尾は
/// 0で埋めた1語として足すため、奇数長を渡せるのは最後の呼び出しだけである。
/// 桁あふれの折り返しは`fold_checksum`がまとめて行う。
pub fn sum_words(mut sum: u32, data: &[u8]) -> u32 {
    let (pairs, remainder) = data.as_chunks::<2>();
    for chunk in pairs {
        sum += u16::from_be_bytes(*chunk) as u32;
    }
    if let [last] = remainder {
        sum += (*last as u32) << 8;
    }
    sum
}

/// `sum_words`で足した和を16 bitへ折り返し、補数を取ってchecksumにする。
pub fn fold_checksum(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// `buf`へIPv4 header + `payload`を組み立て、全体の長さを返す。
/// `buf`がheader+payloadより短い場合は`None`。
pub fn encode_packet(
    buf: &mut [u8],
    src: [u8; 4],
    dst: [u8; 4],
    protocol: u8,
    payload: &[u8],
) -> Option<usize> {
    let total = IPV4_HEADER_LEN + payload.len();
    if buf.len() < total || total > u16::MAX as usize {
        return None;
    }
    buf[..IPV4_HEADER_LEN].fill(0);
    buf[0] = VERSION_IHL;
    buf[1] = 0; // DSCP/ECN
    buf[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    // identification(4..6)とflags/fragment offset(6..8)は0のまま。
    buf[8] = DEFAULT_TTL;
    buf[9] = protocol;
    buf[12..16].copy_from_slice(&src);
    buf[16..20].copy_from_slice(&dst);
    let sum = checksum(&buf[..IPV4_HEADER_LEN]);
    buf[10..12].copy_from_slice(&sum.to_be_bytes());
    buf[IPV4_HEADER_LEN..total].copy_from_slice(payload);
    Some(total)
}

/// `packet`を検査し、version/IHL・長さ・checksumが正しいIPv4 packetを返す。
/// broadcast宛もここでは受理し、宛先の絞り込みは呼び出し側に任せる。
/// fragment offsetやMF flagの立つpacketは`None`。
pub fn parse_packet(packet: &[u8]) -> Option<Ipv4Packet<'_>> {
    if packet.len() < IPV4_HEADER_LEN || packet[0] != VERSION_IHL {
        return None;
    }
    let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    if total_len < IPV4_HEADER_LEN || packet.len() < total_len {
        return None;
    }
    // MF(0x2000)やfragment offsetが立つpacketは再構成を持たないので落とす。
    if u16::from_be_bytes([packet[6], packet[7]]) & 0x3fff != 0 {
        return None;
    }
    if checksum(&packet[..IPV4_HEADER_LEN]) != 0 {
        return None;
    }
    Some(Ipv4Packet {
        src: packet[12..16].try_into().ok()?,
        dst: packet[16..20].try_into().ok()?,
        protocol: packet[9],
        payload: &packet[IPV4_HEADER_LEN..total_len],
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const SRC: [u8; 4] = [10, 0, 2, 15];
    const DST: [u8; 4] = [10, 0, 2, 2];

    /// headerのchecksumを計算し直す。不正なpacketを、checksumではなく
    /// 検査したい欠陥で拒まれる形にするために使う。
    fn with_checksum(mut packet: Vec<u8>) -> Vec<u8> {
        packet[10..12].fill(0);
        let sum = checksum(&packet[..IPV4_HEADER_LEN]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        packet
    }

    #[test]
    fn checksum_folds_the_ones_complement_sum() {
        // RFC 1071の例: 0x0001+0xf203+0xf4f5+0xf6f7の和をfoldする。
        assert_eq!(
            checksum(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]),
            0x220d
        );
        // 奇数長は末尾0 pad扱い。
        assert_eq!(
            checksum(&[0x12, 0x34, 0xab]),
            checksum(&[0x12, 0x34, 0xab, 0x00])
        );
    }

    #[test]
    fn encode_packet_produces_a_verifiable_header() {
        let payload = [0xde, 0xad, 0xbe, 0xef];
        let mut buf = [0u8; 64];
        let len = encode_packet(&mut buf, SRC, DST, PROTO_UDP, &payload).expect("fits");
        assert_eq!(len, IPV4_HEADER_LEN + 4);
        assert_eq!(buf[0], VERSION_IHL);
        assert_eq!(u16::from_be_bytes([buf[2], buf[3]]), len as u16);
        assert_eq!(buf[8], DEFAULT_TTL);
        assert_eq!(buf[9], PROTO_UDP);
        // 作ったheaderはchecksum検証を通る。
        assert_eq!(checksum(&buf[..IPV4_HEADER_LEN]), 0);
        let packet = parse_packet(&buf[..len]).expect("round-trip");
        assert_eq!(packet.src, SRC);
        assert_eq!(packet.dst, DST);
        assert_eq!(packet.protocol, PROTO_UDP);
        assert_eq!(packet.payload, &payload);
    }

    #[test]
    fn next_hop_is_the_destination_inside_the_subnet_and_the_gateway_outside() {
        let config = Ipv4Config::QEMU_USER_NET;
        // 10.0.2.0/24の中はARPで宛先自身のMACを問う。
        assert_eq!(config.next_hop([10, 0, 2, 2]), Some([10, 0, 2, 2]));
        assert_eq!(config.next_hop([10, 0, 2, 3]), Some([10, 0, 2, 3]));
        assert_eq!(config.next_hop([10, 0, 2, 254]), Some([10, 0, 2, 254]));
        // subnetの外はgatewayへ渡す。
        assert_eq!(config.next_hop([10, 0, 3, 2]), Some([10, 0, 2, 2]));
        assert_eq!(config.next_hop([192, 0, 2, 1]), Some([10, 0, 2, 2]));
        assert_eq!(config.next_hop([8, 8, 8, 8]), Some([10, 0, 2, 2]));
    }

    #[test]
    fn next_hop_rejects_destinations_that_are_not_unicast_on_the_wire() {
        let config = Ipv4Config::QEMU_USER_NET;
        for dst in [
            [0, 0, 0, 0],
            [0, 1, 2, 3],
            [127, 0, 0, 1],
            [224, 0, 0, 1],
            [239, 255, 255, 250],
            [240, 0, 0, 1],
            [255, 255, 255, 255],
            // subnetのnetwork addressとbroadcast。
            [10, 0, 2, 0],
            [10, 0, 2, 255],
            // 自分自身。
            [10, 0, 2, 15],
        ] {
            assert_eq!(config.next_hop(dst), None, "{dst:?}");
        }
        // 外のsubnetのbroadcastは、自分からは普通のaddressに見えるのでgatewayへ渡す。
        assert_eq!(config.next_hop([10, 0, 3, 255]), Some([10, 0, 2, 2]));
    }

    #[test]
    fn next_hop_keeps_both_addresses_of_a_point_to_point_subnet() {
        // /31はhost部が1 bitしかなく、network addressもbroadcastも無い（RFC 3021）。
        let config = Ipv4Config {
            address: [192, 168, 0, 0],
            netmask: [255, 255, 255, 254],
            gateway: [192, 168, 0, 1],
        };
        assert_eq!(config.next_hop([192, 168, 0, 1]), Some([192, 168, 0, 1]));
        assert_eq!(config.next_hop([192, 168, 0, 2]), Some([192, 168, 0, 1]));
        // /32は自分だけのsubnetで、他の宛先はすべてgatewayへ渡す。
        let config = Ipv4Config {
            address: [10, 0, 2, 15],
            netmask: [255, 255, 255, 255],
            gateway: [10, 0, 2, 2],
        };
        assert_eq!(config.next_hop([10, 0, 2, 2]), Some([10, 0, 2, 2]));
        assert_eq!(config.next_hop([10, 0, 2, 16]), Some([10, 0, 2, 2]));
    }

    // Catches parse_packet accepting a malformed packet. Each malformed copy
    // gets its header checksum recomputed, so it is refused for its own
    // defect and not merely because the checksum no longer adds up.
    #[test]
    fn parse_packet_rejects_malformed_packets() {
        let payload = [1u8, 2, 3];
        let mut buf = [0u8; 64];
        let len = encode_packet(&mut buf, SRC, DST, PROTO_ICMP, &payload).expect("fits");
        // version/IHL違い。
        let mut bad = buf[..len].to_vec();
        bad[0] = 0x46;
        assert!(parse_packet(&with_checksum(bad)).is_none());
        // checksumを壊す。
        let mut bad = buf[..len].to_vec();
        bad[12] ^= 0xff;
        assert!(parse_packet(&bad).is_none());
        // fragment offsetとMF flag。
        for flags in [0x0001u16, 0x2000] {
            let mut bad = buf[..len].to_vec();
            bad[6..8].copy_from_slice(&flags.to_be_bytes());
            assert!(parse_packet(&with_checksum(bad)).is_none(), "{flags:#06x}");
        }
        // headerの先頭すら読めない短さと、header未満の長さ。
        assert!(parse_packet(&buf[..2]).is_none());
        assert!(parse_packet(&buf[..IPV4_HEADER_LEN - 1]).is_none());
        // headerより短いtotal_lenと、届いたbyte数より長いtotal_len。
        for total_len in [IPV4_HEADER_LEN - 1, len + 1] {
            let mut bad = buf[..len].to_vec();
            bad[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
            assert!(parse_packet(&with_checksum(bad)).is_none(), "{total_len}");
        }
    }

    // Catches parse_packet refusing packets it must take: a bare header with
    // no payload, a packet followed by the padding a short Ethernet frame
    // carries, and a packet with only the don't-fragment flag set.
    #[test]
    fn parse_packet_accepts_bare_padded_and_dont_fragment_packets() {
        let mut buf = [0u8; 64];
        let len = encode_packet(&mut buf, SRC, DST, PROTO_UDP, &[]).expect("fits");
        assert_eq!(len, IPV4_HEADER_LEN);
        let packet = parse_packet(&buf[..len]).expect("a bare header parses");
        assert!(packet.payload.is_empty());

        let len = encode_packet(&mut buf, SRC, DST, PROTO_UDP, &[7, 8]).expect("fits");
        // 60 byteのEthernet frameへ収めるための0のpad。payloadはtotal_lenまで。
        let packet = parse_packet(&buf[..len + 18]).expect("a padded packet parses");
        assert_eq!(packet.payload, &[7, 8]);

        // DF（0x4000）はfragmentではない。Linuxは多くのpacketに立てる。
        let mut dont_fragment = buf[..len].to_vec();
        dont_fragment[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        let dont_fragment = with_checksum(dont_fragment);
        let packet = parse_packet(&dont_fragment).expect("a DF packet parses");
        assert_eq!(packet.payload, &[7, 8]);
    }

    // Catches off-by-one size checks in encode_packet: a buffer exactly as
    // long as the packet is enough and one byte less is refused, and the
    // largest packet the 16-bit total length can describe is built while one
    // byte more is refused.
    #[test]
    fn encode_packet_fits_exact_buffers_and_the_largest_total_length() {
        let payload = [0xab; 4];
        let mut exact = [0u8; IPV4_HEADER_LEN + 4];
        assert_eq!(
            encode_packet(&mut exact, SRC, DST, PROTO_UDP, &payload),
            Some(IPV4_HEADER_LEN + 4)
        );
        let mut short = [0u8; IPV4_HEADER_LEN + 3];
        assert_eq!(
            encode_packet(&mut short, SRC, DST, PROTO_UDP, &payload),
            None
        );

        let max = usize::from(u16::MAX);
        let mut big = std::vec![0u8; max + 1];
        let largest = std::vec![0u8; max - IPV4_HEADER_LEN];
        assert_eq!(
            encode_packet(&mut big, SRC, DST, PROTO_UDP, &largest),
            Some(max)
        );
        assert_eq!(u16::from_be_bytes([big[2], big[3]]), u16::MAX);
        let too_large = std::vec![0u8; max - IPV4_HEADER_LEN + 1];
        assert_eq!(
            encode_packet(&mut big, SRC, DST, PROTO_UDP, &too_large),
            None
        );
    }
}
