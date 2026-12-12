//! Ethernet+ARP requestの組み立てとreplyの検証。QEMU user-net (slirp)
//! のgatewayへwho-hasを投げ、replyが戻ることでdeviceのTX/RX経路を
//! 確認するための最小codec。後の最小network stackでも再利用する。

/// ethernet frame上のARP request/replyの最小長。
/// eth header 14 + ARP payload 28。
pub const ARP_FRAME_LEN: usize = 42;

pub const ETH_TYPE_ARP: u16 = 0x0806;
pub const ETH_TYPE_IPV4: u16 = 0x0800;
pub const BROADCAST_MAC: [u8; 6] = [0xff; 6];
const ARP_HTYPE_ETHERNET: u16 = 1;
const ARP_OP_REQUEST: u16 = 1;
const ARP_OP_REPLY: u16 = 2;

/// ARP replyから回収した送信者のMACとIPv4 address。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArpReply {
    pub sender_mac: [u8; 6],
    pub sender_ip: [u8; 4],
}

/// `frame`へ`sender_ip`を持つ`sender_mac`が`target_ip`を問い合わせる
/// broadcast ARP requestを組み立てる。残りのbyteは0で埋める。
pub fn encode_request(
    frame: &mut [u8; ARP_FRAME_LEN],
    sender_mac: [u8; 6],
    sender_ip: [u8; 4],
    target_ip: [u8; 4],
) {
    frame.fill(0);
    // ethernet header: dst=broadcast, src=sender, ethertype=ARP
    frame[0..6].copy_from_slice(&BROADCAST_MAC);
    frame[6..12].copy_from_slice(&sender_mac);
    frame[12..14].copy_from_slice(&ETH_TYPE_ARP.to_be_bytes());
    // ARP payload: htype=ethernet, ptype=IPv4, hlen=6, plen=4, op=request
    frame[14..16].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
    frame[16..18].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
    frame[18] = 6;
    frame[19] = 4;
    frame[20..22].copy_from_slice(&ARP_OP_REQUEST.to_be_bytes());
    frame[22..28].copy_from_slice(&sender_mac);
    frame[28..32].copy_from_slice(&sender_ip);
    // target hardware address (32..38) は0埋めのまま
    frame[38..42].copy_from_slice(&target_ip);
}

/// ARP payloadのhardware type、protocol type、2つのaddress長が、Ethernet
/// とIPv4の組（1、0x0800、6、4）かを見る。RFC 826の受信側は、知らない
/// hardwareやprotocolのpacketを捨てる。address長が違えば後続のaddressの
/// 位置もずれるため、固定offsetで読む前に確かめる必要がある。
fn is_ethernet_ipv4(frame: &[u8]) -> bool {
    u16::from_be_bytes([frame[14], frame[15]]) == ARP_HTYPE_ETHERNET
        && u16::from_be_bytes([frame[16], frame[17]]) == ETH_TYPE_IPV4
        && frame[18] == 6
        && frame[19] == 4
}

/// `frame`を検査し、`our_ip`を問い合わせるARP requestなら送信者情報を返す。
/// 宛先MACはbroadcastか`our_mac`であること。Linuxなどは、cacheした
/// entryがまだ届くかを確かめるとき、requestを相手のMACへunicastで送る
/// （RFC 1122 2.3.2.1のunicast poll）。これに応えないと、相手はentryを
/// 失効させ、broadcastで引き直すまで送信を止める。
/// ARP以外のframe、Ethernet/IPv4以外のARP、request以外、他のIP宛、
/// 不正な長さは`None`。
pub fn parse_request(frame: &[u8], our_mac: &[u8; 6], our_ip: [u8; 4]) -> Option<ArpReply> {
    if frame.len() < ARP_FRAME_LEN {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETH_TYPE_ARP || !is_ethernet_ipv4(frame) {
        return None;
    }
    // broadcastまたは自分宛のrequestだけを受け付ける。
    if frame[0..6] != our_mac[..] && frame[0..6] != BROADCAST_MAC[..] {
        return None;
    }
    if u16::from_be_bytes([frame[20], frame[21]]) != ARP_OP_REQUEST {
        return None;
    }
    // 問い合わせ対象が自分のIPであること。
    if frame[38..42] != our_ip[..] {
        return None;
    }
    Some(ArpReply {
        sender_mac: frame[22..28].try_into().ok()?,
        sender_ip: frame[28..32].try_into().ok()?,
    })
}

/// `out`へARP `request`へのunicast replyを組み立てる。requestのsender
/// addressをreplyのtargetへ写し、opをreplyへ変える。`out`は
/// `ARP_FRAME_LEN`以上であること。失敗時は`None`。
pub fn build_reply(
    request: &[u8],
    our_mac: [u8; 6],
    our_ip: [u8; 4],
    out: &mut [u8],
) -> Option<usize> {
    if request.len() < ARP_FRAME_LEN || out.len() < ARP_FRAME_LEN {
        return None;
    }
    out[..ARP_FRAME_LEN].fill(0);
    // ethernet: dst=送信者、src=自分、type=ARP
    out[0..6].copy_from_slice(&request[6..12]);
    out[6..12].copy_from_slice(&our_mac);
    out[12..14].copy_from_slice(&ETH_TYPE_ARP.to_be_bytes());
    // ARP payloadはrequestのレイアウトを写してopとaddressを差し替える。
    out[14..ARP_FRAME_LEN].copy_from_slice(&request[14..ARP_FRAME_LEN]);
    out[20..22].copy_from_slice(&ARP_OP_REPLY.to_be_bytes());
    out[22..28].copy_from_slice(&our_mac);
    out[28..32].copy_from_slice(&our_ip);
    // target hardware/protocolはrequestのsender。
    out[32..38].copy_from_slice(&request[22..28]);
    out[38..42].copy_from_slice(&request[28..32]);
    Some(ARP_FRAME_LEN)
}

/// `frame`を検査し、`our_mac`宛のARP replyなら送信者情報を返す。
/// ARP以外のframe、Ethernet/IPv4以外のARP、他者宛、request、不正な
/// 長さは`None`。
pub fn parse_reply(frame: &[u8], our_mac: &[u8; 6]) -> Option<ArpReply> {
    if frame.len() < ARP_FRAME_LEN {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETH_TYPE_ARP || !is_ethernet_ipv4(frame) {
        return None;
    }
    // 自分宛かbroadcastのreplyだけを受け付ける。
    if frame[0..6] != our_mac[..] && frame[0..6] != BROADCAST_MAC[..] {
        return None;
    }
    if u16::from_be_bytes([frame[20], frame[21]]) != ARP_OP_REPLY {
        return None;
    }
    // target hardware addressが自分であること。
    if frame[32..38] != our_mac[..] {
        return None;
    }
    Some(ArpReply {
        sender_mac: frame[22..28].try_into().ok()?,
        sender_ip: frame[28..32].try_into().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENDER_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const SENDER_IP: [u8; 4] = [10, 0, 2, 15];
    const TARGET_IP: [u8; 4] = [10, 0, 2, 2];

    // Catches a regression in request layout: wrong ethertype, op, or a
    // sender/target address landing at the wrong offset.
    #[test]
    fn encode_request_builds_the_wire_layout() {
        let mut frame = [0xaa; ARP_FRAME_LEN];
        encode_request(&mut frame, SENDER_MAC, SENDER_IP, TARGET_IP);
        assert_eq!(&frame[0..6], &BROADCAST_MAC);
        assert_eq!(&frame[6..12], &SENDER_MAC);
        assert_eq!(u16::from_be_bytes([frame[12], frame[13]]), ETH_TYPE_ARP);
        assert_eq!(
            u16::from_be_bytes([frame[14], frame[15]]),
            ARP_HTYPE_ETHERNET
        );
        assert_eq!(u16::from_be_bytes([frame[16], frame[17]]), ETH_TYPE_IPV4);
        assert_eq!(frame[18], 6);
        assert_eq!(frame[19], 4);
        assert_eq!(u16::from_be_bytes([frame[20], frame[21]]), ARP_OP_REQUEST);
        assert_eq!(&frame[22..28], &SENDER_MAC);
        assert_eq!(&frame[28..32], &SENDER_IP);
        assert_eq!(&frame[32..38], &[0; 6]);
        assert_eq!(&frame[38..42], &TARGET_IP);
    }

    // Catches parse accepting a non-ARP frame, a request, or a reply
    // addressed to a different MAC.
    #[test]
    fn parse_reply_accepts_only_a_reply_addressed_to_us() {
        let gateway_mac = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        let mut reply = [0u8; ARP_FRAME_LEN];
        reply[0..6].copy_from_slice(&SENDER_MAC);
        reply[6..12].copy_from_slice(&gateway_mac);
        reply[12..14].copy_from_slice(&ETH_TYPE_ARP.to_be_bytes());
        reply[14..16].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
        reply[16..18].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        reply[18] = 6;
        reply[19] = 4;
        reply[20..22].copy_from_slice(&ARP_OP_REPLY.to_be_bytes());
        reply[22..28].copy_from_slice(&gateway_mac);
        reply[28..32].copy_from_slice(&TARGET_IP);
        reply[32..38].copy_from_slice(&SENDER_MAC);
        reply[38..42].copy_from_slice(&SENDER_IP);

        assert_eq!(
            parse_reply(&reply, &SENDER_MAC),
            Some(ArpReply {
                sender_mac: gateway_mac,
                sender_ip: TARGET_IP,
            })
        );
        // 他者宛のreplyは拾わない。
        assert_eq!(parse_reply(&reply, &[9; 6]), None);
        // request opは受け付けない。
        reply[20..22].copy_from_slice(&ARP_OP_REQUEST.to_be_bytes());
        assert_eq!(parse_reply(&reply, &SENDER_MAC), None);
        // ARP以外のethertypeと短いframeは受け付けない。
        reply[20..22].copy_from_slice(&ARP_OP_REPLY.to_be_bytes());
        reply[12..14].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        assert_eq!(parse_reply(&reply, &SENDER_MAC), None);
        assert_eq!(parse_reply(&reply[..20], &SENDER_MAC), None);
    }

    // Catches parse_request answering only broadcast requests: a peer that
    // polls its cache entry sends the request to our MAC, and that request
    // must be answered too, while requests for another IP or to another MAC,
    // replies, other ethertypes and short frames are not.
    #[test]
    fn parse_request_accepts_broadcast_and_unicast_requests_for_our_ip() {
        let peer_mac = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        let peer = ArpReply {
            sender_mac: peer_mac,
            sender_ip: TARGET_IP,
        };
        let mut request = [0u8; ARP_FRAME_LEN];
        encode_request(&mut request, peer_mac, TARGET_IP, SENDER_IP);
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), Some(peer));
        // cacheを確かめるunicastのrequest。
        request[0..6].copy_from_slice(&SENDER_MAC);
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), Some(peer));
        // 他のhostのMAC宛てと、他のIPへの問い合わせには応えない。
        assert_eq!(parse_request(&request, &[9; 6], SENDER_IP), None);
        assert_eq!(parse_request(&request, &SENDER_MAC, [10, 0, 2, 16]), None);
        // reply op、ARP以外のethertype、短いframeは受け付けない。
        request[20..22].copy_from_slice(&ARP_OP_REPLY.to_be_bytes());
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), None);
        request[20..22].copy_from_slice(&ARP_OP_REQUEST.to_be_bytes());
        request[12..14].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), None);
        request[12..14].copy_from_slice(&ETH_TYPE_ARP.to_be_bytes());
        assert_eq!(
            parse_request(&request[..ARP_FRAME_LEN - 1], &SENDER_MAC, SENDER_IP),
            None
        );
    }

    // Catches the codec refusing frames padded to Ethernet's 60-byte minimum,
    // or writing past a short buffer: a padded request is answered into a
    // larger buffer, a padded reply is parsed, and so is a reply sent to the
    // broadcast MAC whose target hardware address is ours. A request or an
    // output buffer shorter than an ARP frame is refused.
    #[test]
    fn padded_frames_and_broadcast_replies_are_accepted_and_short_buffers_refused() {
        let peer_mac = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        let peer = ArpReply {
            sender_mac: peer_mac,
            sender_ip: TARGET_IP,
        };
        // peerが自分を問うrequestを60 byteまでpadして受け取る。
        let mut request = [0u8; 60];
        let mut unpadded = [0u8; ARP_FRAME_LEN];
        encode_request(&mut unpadded, peer_mac, TARGET_IP, SENDER_IP);
        request[..ARP_FRAME_LEN].copy_from_slice(&unpadded);
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), Some(peer));
        let mut out = [0u8; 64];
        assert_eq!(
            build_reply(&request, SENDER_MAC, SENDER_IP, &mut out),
            Some(ARP_FRAME_LEN)
        );
        assert_eq!(&out[0..6], &peer_mac);
        assert_eq!(&out[32..38], &peer_mac);
        assert_eq!(&out[38..42], &TARGET_IP);
        // 短いrequestと短い出力bufferには書かない。
        assert_eq!(
            build_reply(
                &unpadded[..ARP_FRAME_LEN - 1],
                SENDER_MAC,
                SENDER_IP,
                &mut out
            ),
            None
        );
        let mut short = [0u8; ARP_FRAME_LEN - 1];
        assert_eq!(
            build_reply(&unpadded, SENDER_MAC, SENDER_IP, &mut short),
            None
        );

        // 自分のrequestへのreplyを60 byteで受け取る。宛先がbroadcastでも、
        // target hardware addressが自分なら受け付ける。
        let mut ours = [0u8; ARP_FRAME_LEN];
        encode_request(&mut ours, SENDER_MAC, SENDER_IP, TARGET_IP);
        let mut reply = [0u8; 60];
        build_reply(&ours, peer_mac, TARGET_IP, &mut reply).expect("fits");
        assert_eq!(parse_reply(&reply, &SENDER_MAC), Some(peer));
        reply[0..6].copy_from_slice(&BROADCAST_MAC);
        assert_eq!(parse_reply(&reply, &SENDER_MAC), Some(peer));
    }

    // Catches reading an ARP packet for another hardware or protocol type at
    // the Ethernet/IPv4 offsets: a request or reply whose hardware type,
    // protocol type or either address length differs is dropped.
    #[test]
    fn parse_drops_arp_packets_that_are_not_ethernet_and_ipv4() {
        let peer_mac = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
        // peerが自分を問うrequestと、自分のrequestへのpeerのreply。
        let mut request = [0u8; ARP_FRAME_LEN];
        encode_request(&mut request, peer_mac, TARGET_IP, SENDER_IP);
        let mut ours = [0u8; ARP_FRAME_LEN];
        encode_request(&mut ours, SENDER_MAC, SENDER_IP, TARGET_IP);
        let mut reply = [0u8; ARP_FRAME_LEN];
        build_reply(&ours, peer_mac, TARGET_IP, &mut reply).expect("fits");
        let peer = Some(ArpReply {
            sender_mac: peer_mac,
            sender_ip: TARGET_IP,
        });
        assert_eq!(parse_request(&request, &SENDER_MAC, SENDER_IP), peer);
        assert_eq!(parse_reply(&reply, &SENDER_MAC), peer);

        // hardware type（6はIEEE 802）、protocol type、hardware address長、
        // protocol address長を1つずつ変える。
        for (offset, value) in [(15, 6), (16, 0x86), (18, 8), (19, 16)] {
            let mut bad_request = request;
            bad_request[offset] = value;
            assert_eq!(
                parse_request(&bad_request, &SENDER_MAC, SENDER_IP),
                None,
                "byte {offset}"
            );
            let mut bad_reply = reply;
            bad_reply[offset] = value;
            assert_eq!(parse_reply(&bad_reply, &SENDER_MAC), None, "byte {offset}");
        }
    }
}
