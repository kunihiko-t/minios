//! FAT32・ELF・boot payload・FDTのparser、FAT32の書き込み経路、network stackの
//! 決定性fuzz harness。
//!
//! 標準libraryのみで動作し、seedとcorpusが同じなら同じ入力列を生成する。
//! 検出対象はpanic、hang、過大allocationの三つである。parserが返す通常の
//! errorはfindingにしない。

use std::alloc::{GlobalAlloc, Layout, System};
use std::any::Any;
use std::cell::Cell;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use minios_kernel::boot_payload::BootPayload;
use minios_kernel::elf::{ElfImage, LoadPlan};
use minios_kernel::fdt::{
    MachineSpec, PLIC_CONTEXTS_MAX, PLIC_HARTS_MAX, PLIC_SOURCES_MAX, VIRTIO_MMIO_MAX,
};
use minios_kernel::net::arp::{ETH_TYPE_ARP, ETH_TYPE_IPV4};
use minios_kernel::net::ipv4::{Ipv4Config, PROTO_ICMP, PROTO_UDP, checksum};
use minios_kernel::net::stack::{Link, MAX_DATAGRAM_LEN, Stack};
use minios_kernel::net::udp::encode_datagram;
use minios_kernel::net::virtio_net::{ETH_FRAME_MAX, NetError};
use minios_kernel::storage::SectorReader;
use minios_kernel::storage::fat32::Fat32;

mod fat32_write;

/// Fuzz対象のparser。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuzzTarget {
    /// `Fat32::mount`＋root走査＋root file読み出し。
    Fat32,
    /// `ElfImage::parse`＋program header走査＋`LoadPlan`。
    Elf,
    /// `BootPayload::parse`＋image走査。
    BootPayload,
    /// `Stack::poll`による受信frameのdemux＋socket queueの取り出し。
    Net,
    /// `MachineSpec::from_dtb`によるDTBの検証＋kernelが使う導出値の計算。
    Fdt,
    /// `Fat32`のcreate・write・mkdir・rename・unlink・rmdirを順に流す。
    Fat32Write,
}

impl FuzzTarget {
    /// CLIが受け付ける全対象。usageとerror messageの一覧はこの順に並ぶ。
    pub const ALL: [Self; 6] = [
        Self::Fat32,
        Self::Elf,
        Self::BootPayload,
        Self::Net,
        Self::Fdt,
        Self::Fat32Write,
    ];

    /// CLI名から対象を解決する。
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|target| target.name() == name)
    }

    /// 全対象のCLI名を`|`でつないだ一覧。usageとerror messageに載せる。
    pub fn cli_names() -> String {
        Self::ALL.map(Self::name).join("|")
    }

    /// CLI名とcorpus directory名を返す。
    pub fn name(self) -> &'static str {
        match self {
            Self::Fat32 => "fat32",
            Self::Elf => "elf",
            Self::BootPayload => "boot-payload",
            Self::Net => "net",
            Self::Fdt => "fdt",
            Self::Fat32Write => "fat32-write",
        }
    }
}

/// 既定の乱数seed。
pub const DEFAULT_SEED: u64 = 27;
/// 既定の入力数。
pub const DEFAULT_ITERS: u64 = 10_000;
/// 既定の入力上限(bytes)。FAT32 imageは複数sectorを要するため大きめに取る。
pub const DEFAULT_MAX_BYTES: usize = 128 * 1024;
/// 既定の入力あたりtimeout。
pub const DEFAULT_INPUT_TIMEOUT: Duration = Duration::from_secs(5);
/// 既定のallocation上限(bytes)。
pub const DEFAULT_ALLOC_CAP: usize = 16 * 1024 * 1024;

/// Fuzz実行の条件。
#[derive(Debug, Clone)]
pub struct FuzzConfig {
    /// 対象parser。
    pub target: FuzzTarget,
    /// 乱数seed。同じseedは同じ入力列を生成する。
    pub seed: u64,
    /// 生成する入力数。replay時は無視する。
    pub iters: u64,
    /// 生成入力の上限(bytes)。corpusのseedはこの長さへ切り詰める。
    pub max_bytes: usize,
    /// 入力あたりのtimeout。
    pub input_timeout: Duration,
    /// 全体の制限時間。`None`は無制限。
    pub time_limit: Option<Duration>,
    /// 入力あたりのallocation上限(bytes)。
    pub alloc_cap: usize,
    /// seed corpusのdirectory。`<corpus>/<target>/` を読む。
    pub corpus_dir: PathBuf,
    /// findingの入力を保存するdirectory。
    pub output_dir: PathBuf,
    /// 指定時はこの一つのfileをそのまま再生する。
    pub replay_input: Option<PathBuf>,
}

/// 一つの入力の実行結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputOutcome {
    /// parserが復帰した。errorも正常終了に含める。
    Pass {
        /// 実行中に確保したpeak(bytes)。
        peak_alloc: usize,
    },
    /// parserがpanicした。
    Panic {
        /// panicのmessage。
        message: String,
    },
    /// timeoutを超過した。
    Timeout,
    /// allocation上限を超過した。
    OverAlloc {
        /// 観測したpeak(bytes)。
        peak: usize,
        /// 適用した上限(bytes)。
        cap: usize,
    },
}

/// findingのないfuzz実行の報告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzReport {
    /// 対象parser。
    pub target: FuzzTarget,
    /// 使用した乱数seed。
    pub seed: u64,
    /// 実行した入力数。
    pub iters_run: u64,
}

/// Fuzz実行の失敗。
#[derive(Debug, PartialEq, Eq)]
pub enum FuzzError {
    /// 設定値が不正である。
    InvalidConfig(&'static str),
    /// `--target`の名前がどの対象にも当たらない。
    UnknownTarget(String),
    /// fileの読み書きに失敗した。
    Io {
        /// 操作の内容。
        context: &'static str,
        /// 対象のpath。
        path: PathBuf,
        /// OSのmessage。
        message: String,
    },
    /// 対象が使うhostのtoolが見つからない。導入方法の案内を持つ。
    MissingTool(&'static str),
    /// corpus directoryが存在しない。
    MissingCorpus {
        /// 期待したpath。
        path: PathBuf,
    },
    /// failing入力を検出した。詳細と再現commandを含む。
    FindingFound {
        /// 対象parser名。
        target: &'static str,
        /// 検出時の詳細。
        detail: String,
        /// 再現用の入力file。生成入力は保存先、replayは指定file。
        repro_path: PathBuf,
    },
}

impl fmt::Display for FuzzError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(reason) => {
                write!(formatter, "invalid fuzz configuration: {reason}")
            }
            Self::UnknownTarget(name) => write!(
                formatter,
                "unknown fuzz target: {name} (expected {})",
                FuzzTarget::cli_names()
            ),
            Self::Io {
                context,
                path,
                message,
            } => write!(formatter, "{} {}: {message}", context, path.display()),
            Self::MissingTool(message) => formatter.write_str(message),
            Self::MissingCorpus { path } => write!(
                formatter,
                "fuzz corpus directory not found: {}",
                path.display()
            ),
            Self::FindingFound {
                target,
                detail,
                repro_path,
            } => write!(
                formatter,
                "fuzz {target} found a failing input ({detail}); reproduce with: cargo xtask fuzz --target {target} --input '{}'",
                repro_path.display()
            ),
        }
    }
}

impl std::error::Error for FuzzError {}

/// Fuzzを実行する。findingがあれば保存して`FindingFound`を返す。
pub fn run(config: &FuzzConfig) -> Result<FuzzReport, FuzzError> {
    validate(config)?;
    // `fat32-write`は操作の前後のvolumeを`fsck.fat`で比べる。見つからない
    // まま始めると、最初の入力がtoolの不在をfindingとして報告してしまう。
    if config.target == FuzzTarget::Fat32Write && crate::disk::find_fsck().is_none() {
        return Err(FuzzError::MissingTool(crate::tools::missing_fsck_message()));
    }
    if let Some(input) = &config.replay_input {
        return replay(config, input);
    }
    let seeds = load_corpus(&config.corpus_dir, config.target, config.max_bytes)?;
    fs::create_dir_all(&config.output_dir)
        .map_err(|error| io_error("could not create", &config.output_dir, &error))?;
    let mut inputs = InputStream::new(seeds, config.seed, config.max_bytes);
    let started = Instant::now();
    let mut iters_run = 0;
    while iters_run < config.iters {
        if config
            .time_limit
            .is_some_and(|limit| started.elapsed() >= limit)
        {
            break;
        }
        let Some(input) = inputs.next() else {
            break;
        };
        match run_input(
            config.target,
            &input,
            config.input_timeout,
            config.alloc_cap,
        ) {
            InputOutcome::Pass { .. } => {}
            outcome => {
                let artifact = config.output_dir.join(format!(
                    "{}-{:016x}-{iters_run}.bin",
                    config.target.name(),
                    config.seed
                ));
                fs::write(&artifact, &input)
                    .map_err(|error| io_error("could not write", &artifact, &error))?;
                return Err(FuzzError::FindingFound {
                    target: config.target.name(),
                    detail: describe(&outcome, config),
                    repro_path: artifact,
                });
            }
        }
        iters_run += 1;
    }
    Ok(FuzzReport {
        target: config.target,
        seed: config.seed,
        iters_run,
    })
}

/// 一つのfileを変異なしで再生する。replayは入力を切り詰めない。
fn replay(config: &FuzzConfig, path: &Path) -> Result<FuzzReport, FuzzError> {
    let bytes = fs::read(path).map_err(|error| io_error("could not read", path, &error))?;
    match run_input(
        config.target,
        &bytes,
        config.input_timeout,
        config.alloc_cap,
    ) {
        InputOutcome::Pass { .. } => Ok(FuzzReport {
            target: config.target,
            seed: config.seed,
            iters_run: 1,
        }),
        outcome => Err(FuzzError::FindingFound {
            target: config.target.name(),
            detail: describe(&outcome, config),
            repro_path: path.to_owned(),
        }),
    }
}

fn validate(config: &FuzzConfig) -> Result<(), FuzzError> {
    if config.replay_input.is_none() && config.iters == 0 {
        return Err(FuzzError::InvalidConfig("iters must be at least 1"));
    }
    if config.max_bytes == 0 {
        return Err(FuzzError::InvalidConfig("max-bytes must be at least 1"));
    }
    if config.input_timeout.is_zero() {
        return Err(FuzzError::InvalidConfig("input-timeout must be positive"));
    }
    if config.alloc_cap == 0 {
        return Err(FuzzError::InvalidConfig("alloc-cap must be at least 1"));
    }
    Ok(())
}

fn describe(outcome: &InputOutcome, config: &FuzzConfig) -> String {
    match outcome {
        InputOutcome::Pass { .. } => "passed".to_owned(),
        InputOutcome::Panic { message } => format!("panic: {message}"),
        InputOutcome::Timeout => format!("timeout after {:.1?}", config.input_timeout),
        InputOutcome::OverAlloc { peak, cap } => {
            format!("peak allocation {peak} exceeds cap {cap}")
        }
    }
}

fn io_error(context: &'static str, path: &Path, error: &std::io::Error) -> FuzzError {
    FuzzError::Io {
        context,
        path: path.to_owned(),
        message: error.to_string(),
    }
}

/// 組み込みseedにcorpus directoryのfileを足した一覧を返す。
/// file名順に読むため、corpusが同じなら順序も同じである。
fn load_corpus(
    corpus_dir: &Path,
    target: FuzzTarget,
    max_bytes: usize,
) -> Result<Vec<Vec<u8>>, FuzzError> {
    let mut seeds = builtin_seeds(target);
    let dir = corpus_dir.join(target.name());
    if !dir.is_dir() {
        return Err(FuzzError::MissingCorpus { path: dir });
    }
    let mut entries: Vec<PathBuf> = Vec::new();
    let listing = fs::read_dir(&dir).map_err(|error| io_error("could not list", &dir, &error))?;
    for entry in listing {
        let path = entry
            .map_err(|error| io_error("could not list", &dir, &error))?
            .path();
        if path.is_file() {
            entries.push(path);
        }
    }
    entries.sort();
    for path in entries {
        let mut bytes =
            fs::read(&path).map_err(|error| io_error("could not read", &path, &error))?;
        bytes.truncate(max_bytes);
        seeds.push(bytes);
    }
    Ok(seeds)
}

/// 一つの入力をguard付きで実行する。
///
/// peakはparserを実行するworker threadの確保だけを測り、入力buffer自体は
/// 含めない。peakを入れる計測器はprocessに一つなので、guard付きの実行を
/// 同時に複数走らせてはならない。CLIは入力を一つずつ流し、testは直列化する。
pub fn run_input(
    target: FuzzTarget,
    bytes: &[u8],
    timeout: Duration,
    alloc_cap: usize,
) -> InputOutcome {
    let owned = bytes.to_vec();
    let outcome = run_guarded(
        move || match target {
            FuzzTarget::Fat32 => execute_fat32(&owned),
            FuzzTarget::Elf => execute_elf(&owned),
            FuzzTarget::BootPayload => execute_boot_payload(&owned),
            FuzzTarget::Net => execute_net(&owned),
            FuzzTarget::Fdt => execute_fdt(&owned),
            FuzzTarget::Fat32Write => fat32_write::execute(&owned),
        },
        timeout,
    );
    match outcome {
        GuardOutcome::Done { peak } if peak > alloc_cap => InputOutcome::OverAlloc {
            peak,
            cap: alloc_cap,
        },
        GuardOutcome::Done { peak } => InputOutcome::Pass { peak_alloc: peak },
        GuardOutcome::Panic { message } => InputOutcome::Panic { message },
        GuardOutcome::Timeout => InputOutcome::Timeout,
    }
}

/// fuzz入力をそのままvolume imageとして読ませるsector backend。
/// 512 byteに満たない末尾や存在しないlbaはMissingSectorとして報告する。
struct SliceReader<'a> {
    bytes: &'a [u8],
}

impl SectorReader for SliceReader<'_> {
    type Error = ();

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Self::Error> {
        let start = (lba as usize).checked_mul(512).ok_or(())?;
        let end = start.checked_add(512).ok_or(())?;
        destination.copy_from_slice(self.bytes.get(start..end).ok_or(())?);
        Ok(())
    }
}

/// mount、root走査、root fileの読み出しまでを一連で試す。mountが通った
/// imageだけがFAT走査とdir entryのparserを踏むため、単にparse失敗を
/// 重ねるより深い経路を検査できる。
fn execute_fat32(bytes: &[u8]) {
    let mut fs = match Fat32::mount(SliceReader { bytes }) {
        Ok(fs) => fs,
        Err(_) => return,
    };
    let mut names = std::vec::Vec::new();
    let _ = fs.for_each_root_entry(|entry| {
        if names.len() < 16 {
            names.push(entry.name().to_owned());
        }
    });
    for name in names {
        let _ = fs.read_root_file(&name, |_| {});
    }
}

fn execute_elf(bytes: &[u8]) {
    let Ok(image) = ElfImage::parse(bytes) else {
        return;
    };
    for header in image.program_headers() {
        let _ = header;
    }
    let _ = LoadPlan::new(&image);
}

fn execute_boot_payload(bytes: &[u8]) {
    let Ok(payload) = BootPayload::parse(bytes) else {
        return;
    };
    for image in payload.images() {
        let _ = payload.image_elf(&image);
    }
}

/// net harnessのstackが名乗るMACとIPv4の設定。QEMU `virt`の
/// `-netdev user`でguestが受け取る既定値と同じにする。
const NET_OUR_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
const NET_CONFIG: Ipv4Config = Ipv4Config::QEMU_USER_NET;
const NET_OUR_IP: [u8; 4] = NET_CONFIG.address;
/// seed frameの送信元。slirpのgatewayに当たる。
const NET_PEER_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
const NET_PEER_IP: [u8; 4] = NET_CONFIG.gateway;
/// harnessが開く二つのsocketのlocal port。stackはephemeral範囲の先頭から
/// socket indexの順に割り当てる。
const NET_SOCKET_PORTS: [u16; 2] = [49152, 49153];
/// 実deviceのrx ringへpostするbuffer数。1回のdrainで返すframeはこれまで。
const NET_RX_BATCH: usize = 8;

/// fuzz入力を受信frameの列として返すlink。入力は「little-endianの2 byte長
/// ＋frame」の繰り返しで、宣言長が残りを超えるframeは残り全部を、2 byteに
/// 満たない末尾はそのbyte列を1 frameとして扱う。送信frameは数えるだけで
/// 捨てるが、ethernet frameの長さを外れる送信はstackの不変条件違反として
/// panicさせ、findingにする。
struct FrameFeed<'a> {
    rest: &'a [u8],
    transmitted: &'a Cell<usize>,
}

impl<'a> FrameFeed<'a> {
    fn next_frame(&mut self) -> Option<&'a [u8]> {
        if self.rest.is_empty() {
            return None;
        }
        let frame = match self.rest {
            [low, high, body @ ..] => {
                let len = usize::from(u16::from_le_bytes([*low, *high])).min(body.len());
                let (frame, rest) = body.split_at(len);
                self.rest = rest;
                frame
            }
            tail => {
                self.rest = &[];
                tail
            }
        };
        Some(frame)
    }
}

impl Link for FrameFeed<'_> {
    fn mac(&self) -> [u8; 6] {
        NET_OUR_MAC
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        assert!(
            (14..=ETH_FRAME_MAX).contains(&frame.len()),
            "stack transmitted a {}-byte frame",
            frame.len()
        );
        self.transmitted.set(self.transmitted.get() + 1);
        Ok(())
    }

    fn drain_rx(&mut self, sink: &mut impl FnMut(&[u8])) -> Result<usize, NetError> {
        let mut drained = 0;
        while drained < NET_RX_BATCH {
            let Some(frame) = self.next_frame() else {
                break;
            };
            sink(frame);
            drained += 1;
        }
        Ok(drained)
    }
}

/// socketを二つ開いたstackへ入力のframe列を全てpollさせる。戻り値は
/// stackと、その間に送信されたframe数。
fn feed_net<'a>(
    bytes: &'a [u8],
    transmitted: &'a Cell<usize>,
) -> (Stack<FrameFeed<'a>>, [Option<usize>; 2]) {
    let mut stack = Stack::new(
        FrameFeed {
            rest: bytes,
            transmitted,
        },
        NET_CONFIG,
    );
    // UDPのdemuxが宛先portを照合する経路を踏むよう、socketを開いておく。
    let sockets = [stack.socket_open(1), stack.socket_open(2)];
    // 1回のpollはfeedから最大`NET_RX_BATCH`個を取る。入力は有限なので
    // drainが0を返した時点で必ず止まる。
    while stack.poll().is_ok_and(|drained| drained > 0) {}
    (stack, sockets)
}

/// frame列をpollした後、積まれたdatagramを短いbufferと十分なbufferの両方で
/// 取り出す。短いbufferは切り詰めの経路を踏む。
fn execute_net(bytes: &[u8]) {
    let transmitted = Cell::new(0);
    let (mut stack, sockets) = feed_net(bytes, &transmitted);
    let mut short = [0u8; 3];
    let mut full = [0u8; MAX_DATAGRAM_LEN];
    for (owner, index) in [1, 2].into_iter().zip(sockets) {
        let Some(index) = index else {
            continue;
        };
        let _ = stack.socket_recv_from(owner, index, &mut short);
        while let Ok(Some(_)) = stack.socket_recv_from(owner, index, &mut full) {}
    }
}

/// `frames`をnet harnessの入力形式（2 byte長＋frame）へ並べる。
fn frame_sequence(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for frame in frames {
        let len = u16::try_from(frame.len()).expect("seed frames fit in u16");
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(frame);
    }
    bytes
}

fn ethernet_frame(dst: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&NET_PEER_MAC);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// gatewayからのARP。`op`は1がrequest、2がreply。
fn arp_frame(op: u16, dst: [u8; 6], target_mac: [u8; 6]) -> Vec<u8> {
    let mut arp = Vec::with_capacity(28);
    arp.extend_from_slice(&1u16.to_be_bytes()); // ethernet
    arp.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
    arp.extend_from_slice(&[6, 4]);
    arp.extend_from_slice(&op.to_be_bytes());
    arp.extend_from_slice(&NET_PEER_MAC);
    arp.extend_from_slice(&NET_PEER_IP);
    arp.extend_from_slice(&target_mac);
    arp.extend_from_slice(&NET_OUR_IP);
    ethernet_frame(dst, ETH_TYPE_ARP, &arp)
}

/// gatewayから自分宛のIPv4 packet。header checksumは正しく埋める。
fn ipv4_frame(protocol: u8, payload: &[u8]) -> Vec<u8> {
    let total = u16::try_from(20 + payload.len()).expect("seed packets fit in u16");
    let mut packet = vec![0x45, 0];
    packet.extend_from_slice(&total.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0, 0, 64, protocol, 0, 0]);
    packet.extend_from_slice(&NET_PEER_IP);
    packet.extend_from_slice(&NET_OUR_IP);
    let sum = checksum(&packet);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet.extend_from_slice(payload);
    ethernet_frame(NET_OUR_MAC, ETH_TYPE_IPV4, &packet)
}

/// checksumの正しいICMP echo。`kind`は8がrequest、0がreply。
fn icmp_echo(kind: u8, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut message = vec![kind, 0, 0, 0, 0x12, 0x34];
    message.extend_from_slice(&seq.to_be_bytes());
    message.extend_from_slice(data);
    let sum = checksum(&message);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
    message
}

/// pseudo headerを含むchecksumを付けたUDP datagram。stackは0でない
/// checksumを検証してから、socketのqueueへ積む。
fn udp_datagram_with_checksum(dst_port: u16, data: &[u8]) -> Vec<u8> {
    let mut datagram = vec![0; 8 + data.len()];
    let len = encode_datagram(&mut datagram, NET_PEER_IP, NET_OUR_IP, 7777, dst_port, data)
        .expect("seed datagrams fit in u16");
    datagram.truncate(len);
    datagram
}

/// checksumを省略（0）したUDP datagram。
fn udp_datagram(dst_port: u16, data: &[u8]) -> Vec<u8> {
    let len = u16::try_from(8 + data.len()).expect("seed datagrams fit in u16");
    let mut datagram = Vec::with_capacity(usize::from(len));
    datagram.extend_from_slice(&7777u16.to_be_bytes());
    datagram.extend_from_slice(&dst_port.to_be_bytes());
    datagram.extend_from_slice(&len.to_be_bytes());
    datagram.extend_from_slice(&[0, 0]);
    datagram.extend_from_slice(data);
    datagram
}

/// ARP request/reply、ICMP echo request/reply、二つのsocketへのUDPを順に
/// 並べたseed。UDPの一つ目はchecksumを省略し、二つ目はchecksumを付ける。
/// どのframeもstackが受理する形で、変異はそれぞれの分岐の内側から始まる。
fn net_seed() -> Vec<u8> {
    frame_sequence(&[
        arp_frame(1, [0xff; 6], [0; 6]),
        arp_frame(2, NET_OUR_MAC, NET_OUR_MAC),
        ipv4_frame(PROTO_ICMP, &icmp_echo(8, 1, b"ping")),
        ipv4_frame(PROTO_ICMP, &icmp_echo(0, 2, b"pong")),
        ipv4_frame(PROTO_UDP, &udp_datagram(NET_SOCKET_PORTS[0], b"first")),
        ipv4_frame(
            PROTO_UDP,
            &udp_datagram_with_checksum(NET_SOCKET_PORTS[1], b"second"),
        ),
    ])
}

/// DTBを`MachineSpec::from_dtb`へ通し、受理したmachine記述ではkernelが使う
/// 導出値をすべて計算する。kernelは`virtio_mmio[..virtio_mmio_count]`を
/// sliceする。FDTが宣言したPLICのsource番号からpriorityとenableの
/// registerの位置を、hartのcontext番号からenableとthresholdとclaimの
/// registerの位置を計算する。payload窓とframe allocatorの上端はRAMの範囲
/// から引き算で求める。これらの前提を破る記述を受理したら、panicで
/// findingにする。
fn execute_fdt(bytes: &[u8]) {
    let Ok(spec) = MachineSpec::from_dtb(bytes) else {
        return;
    };
    assert!(
        spec.virtio_mmio_count <= VIRTIO_MMIO_MAX,
        "accepted {} virtio-mmio slots (max {VIRTIO_MMIO_MAX})",
        spec.virtio_mmio_count
    );
    for irq in spec.virtio_mmio_irq[..spec.virtio_mmio_count]
        .iter()
        .chain([&spec.rtc_irq])
    {
        assert!(
            *irq < PLIC_SOURCES_MAX,
            "accepted PLIC source {irq} (sources are below {PLIC_SOURCES_MAX})"
        );
    }
    for hart in 0..=PLIC_HARTS_MAX {
        if let Some(context) = spec.plic_s_context(hart) {
            assert!(
                context < PLIC_CONTEXTS_MAX,
                "accepted PLIC context {context} for hart {hart} (contexts are below {PLIC_CONTEXTS_MAX})"
            );
        }
    }
    let window = spec.payload_window();
    let fdt = spec.fdt_region();
    assert!(
        spec.ram.start < spec.managed_end() && window.end == fdt.start && fdt.end == spec.ram.end,
        "inconsistent memory layout: ram {:#x?}, payload {window:#x?}, fdt {fdt:#x?}",
        spec.ram
    );
}

/// FDTのstructure blockとstrings blockを書いていくseed専用のbuilder。
/// propertyの名前は初出の順にstrings blockへ並べる。
#[derive(Default)]
struct DtbBuilder {
    structure: Vec<u8>,
    strings: Vec<u8>,
    names: Vec<(String, u32)>,
}

impl DtbBuilder {
    const BEGIN_NODE: u32 = 1;
    const END_NODE: u32 = 2;
    const PROP: u32 = 3;
    const END: u32 = 9;

    fn begin(&mut self, name: &str) -> &mut Self {
        self.word(Self::BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        self.pad();
        self
    }

    fn end(&mut self) -> &mut Self {
        self.word(Self::END_NODE);
        self
    }

    fn prop(&mut self, name: &str, value: &[u8]) -> &mut Self {
        let offset = self.name_offset(name);
        self.word(Self::PROP);
        self.word(u32::try_from(value.len()).expect("seed property fits in u32"));
        self.word(offset);
        self.structure.extend_from_slice(value);
        self.pad();
        self
    }

    /// big endianの32 bit cellを並べたproperty。
    fn cells(&mut self, name: &str, cells: &[u32]) -> &mut Self {
        let value: Vec<u8> = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
        self.prop(name, &value)
    }

    fn word(&mut self, value: u32) {
        self.structure.extend_from_slice(&value.to_be_bytes());
    }

    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }

    fn name_offset(&mut self, name: &str) -> u32 {
        if let Some((_, offset)) = self.names.iter().find(|(known, _)| known == name) {
            return *offset;
        }
        let offset = u32::try_from(self.strings.len()).expect("seed strings fit in u32");
        self.strings.extend_from_slice(name.as_bytes());
        self.strings.push(0);
        self.names.push((name.to_owned(), offset));
        offset
    }

    /// headerと空のmemory reservation mapを前に付け、DTB全体を返す。
    fn finish(mut self) -> Vec<u8> {
        self.word(Self::END);
        const HEADER_LEN: usize = 40;
        const RESERVE_MAP_LEN: usize = 16;
        let off_struct = HEADER_LEN + RESERVE_MAP_LEN;
        let off_strings = off_struct + self.structure.len();
        let total = off_strings + self.strings.len();
        let mut dtb = Vec::with_capacity(total);
        for field in [
            0xd00d_feed,
            total,
            off_struct,
            off_strings,
            HEADER_LEN,
            17, // version
            16, // last_comp_version
            0,  // boot_cpuid_phys
            self.strings.len(),
            self.structure.len(),
        ] {
            let field = u32::try_from(field).expect("seed header field fits in u32");
            dtb.extend_from_slice(&field.to_be_bytes());
        }
        dtb.extend_from_slice(&[0; RESERVE_MAP_LEN]);
        dtb.extend_from_slice(&self.structure);
        dtb.extend_from_slice(&self.strings);
        dtb
    }
}

/// `-smp 2`のQEMU `virt`に倣ったDTB。memory、2 hartとそれぞれのcpu-intc、
/// RTC、UART、virtio-mmio 1 slot、2 hartのM-modeとS-modeのcontextを持つPLICを
/// 並べ、`from_dtb`が見る全ての種類のnodeへ変異を届かせる。
fn fdt_seed() -> Vec<u8> {
    let mut dtb = DtbBuilder::default();
    dtb.begin("")
        .cells("#address-cells", &[2])
        .cells("#size-cells", &[2])
        .prop("compatible", b"riscv-virtio\0");
    dtb.begin("memory@80000000")
        .prop("device_type", b"memory\0")
        .cells("reg", &[0, 0x8000_0000, 0, 0x0800_0000])
        .end();
    dtb.begin("cpus")
        .cells("#address-cells", &[1])
        .cells("#size-cells", &[0])
        .cells("timebase-frequency", &[10_000_000]);
    for hart in 0..2u32 {
        dtb.begin(&format!("cpu@{hart}"))
            .prop("device_type", b"cpu\0")
            .cells("reg", &[hart])
            .prop("compatible", b"riscv\0")
            .begin("interrupt-controller")
            .cells("#interrupt-cells", &[1])
            .prop("interrupt-controller", &[])
            .prop("compatible", b"riscv,cpu-intc\0")
            .cells("phandle", &[hart + 1])
            .end()
            .end();
    }
    dtb.end();
    dtb.begin("soc")
        .cells("#address-cells", &[2])
        .cells("#size-cells", &[2])
        .prop("compatible", b"simple-bus\0");
    for (name, base, size, irq, compatible) in [
        (
            "rtc@101000",
            0x0010_1000,
            0x1000,
            11,
            &b"google,goldfish-rtc\0"[..],
        ),
        ("serial@10000000", 0x1000_0000, 0x100, 10, b"ns16550a\0"),
        (
            "virtio_mmio@10001000",
            0x1000_1000,
            0x1000,
            1,
            b"virtio,mmio\0",
        ),
    ] {
        dtb.begin(name)
            .cells("interrupts", &[irq])
            .cells("interrupt-parent", &[3])
            .cells("reg", &[0, base, 0, size])
            .prop("compatible", compatible)
            .end();
    }
    // `<phandle cause>`の組の位置がcontext番号になる。cause 11がM-mode、
    // 9がS-modeのexternal割り込みで、hart 0のS-modeはcontext 1、hart 1は3。
    dtb.begin("plic@c000000")
        .cells("phandle", &[3])
        .cells("reg", &[0, 0x0c00_0000, 0, 0x0060_0000])
        .cells("interrupts-extended", &[1, 11, 1, 9, 2, 11, 2, 9])
        .prop("interrupt-controller", &[])
        .prop("compatible", b"sifive,plic-1.0.0\0riscv,plic0\0")
        .cells("#interrupt-cells", &[1])
        .end();
    dtb.end();
    dtb.end();
    dtb.finish()
}

/// 対象の最小seed。corpus fileがなくてもharnessは動作する。
pub fn builtin_seeds(target: FuzzTarget) -> Vec<Vec<u8>> {
    match target {
        FuzzTarget::Fat32 => vec![fat32_image_seed()],
        FuzzTarget::Elf => vec![elf_seed()],
        FuzzTarget::BootPayload => vec![
            crate::bundle::build_bundle(
                &crate::bundle::render_manifest("fuzz", &[])
                    .expect("static manifest seed must build"),
                b"fuzz-elf",
            )
            .expect("static bundle seed must build")
            .bytes()
            .to_vec(),
        ],
        FuzzTarget::Net => vec![net_seed()],
        FuzzTarget::Fdt => vec![fdt_seed()],
        FuzzTarget::Fat32Write => vec![fat32_write::builtin_seed()],
    }
}

/// BPBが矛盾しない最小のFAT32 image。boot+FAT+root dirの3 sectorで、
/// mountからroot走査まで到達する。実際のcluster数要件(65,525)を満たす
/// volume sizeをBPBに宣言する。
fn fat32_image_seed() -> Vec<u8> {
    let mut boot = [0u8; 512];
    boot[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"MSWIN4.1");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = 1;
    boot[14..16].copy_from_slice(&32u16.to_le_bytes());
    boot[16] = 1;
    boot[21] = 0xf8;
    boot[32..36].copy_from_slice(&66_000u32.to_le_bytes());
    boot[36..40].copy_from_slice(&1u32.to_le_bytes());
    boot[44..48].copy_from_slice(&2u32.to_le_bytes());
    boot[48..50].copy_from_slice(&1u16.to_le_bytes());
    boot[50..52].copy_from_slice(&6u16.to_le_bytes());
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);

    let mut fat = [0u8; 512];
    fat[0..4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
    fat[4..8].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    fat[8..12].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());

    let mut image = Vec::with_capacity(512 * 34);
    image.extend_from_slice(&boot);
    image.extend_from_slice(&[0; 512 * 31]);
    image.extend_from_slice(&fat);
    image.extend_from_slice(&[0; 512]);
    image
}

/// program headerが1本の最小ELF64 (little-endian, RISC-V, EXEC)。
fn elf_seed() -> Vec<u8> {
    let mut bytes = vec![0u8; 64 + 56];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // little-endian
    bytes[6] = 1; // version
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes()); // RISC-V
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&0x0010_0000u64.to_le_bytes()); // entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R|PF_X
    bytes[80..88].copy_from_slice(&0x0010_0000u64.to_le_bytes()); // vaddr
    bytes[96..104].copy_from_slice(&0x100u64.to_le_bytes()); // filesz
    bytes[104..112].copy_from_slice(&0x100u64.to_le_bytes()); // memsz
    bytes[112..120].copy_from_slice(&0x1000u64.to_le_bytes()); // align
    bytes
}

/// seedと設定から決定性の入力列を生成するiterator。
#[derive(Debug)]
pub struct InputStream {
    seeds: Vec<Vec<u8>>,
    rng: FuzzRng,
    max_bytes: usize,
}

impl InputStream {
    /// 入力列を作る。同じ引数は同じ列を生成する。
    pub fn new(seeds: Vec<Vec<u8>>, seed: u64, max_bytes: usize) -> Self {
        Self {
            seeds,
            rng: FuzzRng::new(seed),
            max_bytes,
        }
    }
}

impl Iterator for InputStream {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        if self.seeds.is_empty() {
            return None;
        }
        let seed = &self.seeds[self.rng.below(self.seeds.len())];
        Some(mutate(&mut self.rng, seed, self.max_bytes))
    }
}

/// 決定性の乱数生成器。xorshift64*。
#[derive(Debug, Clone)]
struct FuzzRng(u64);

impl FuzzRng {
    fn new(seed: u64) -> Self {
        // xorshiftは0へ吸着するため、0だけを固定の奇数へ写す。
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// `bound`未満を返す。呼び出し側は1以上を渡す。
    /// 剰余の偏りはfuzz用途で無視する。
    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while out.len() < len {
            out.extend_from_slice(&self.next_u64().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

/// seedを変異させて一つの入力を作る。結果は`max_bytes`以下である。
fn mutate(rng: &mut FuzzRng, seed: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut bytes = seed.to_vec();
    bytes.truncate(max_bytes);
    // 空seedに有効な操作は挿入だけである。
    let op = if bytes.is_empty() { 2 } else { rng.below(8) };
    match op {
        0 => {
            let index = rng.below(bytes.len());
            bytes[index] ^= 1 << rng.below(8);
        }
        1 => {
            let index = rng.below(bytes.len());
            bytes[index] = rng.bytes(1)[0];
        }
        2 => {
            let count = 1 + rng.below(8);
            let position = rng.below(bytes.len() + 1);
            bytes.splice(position..position, rng.bytes(count));
        }
        3 => {
            let start = rng.below(bytes.len());
            let end = start + 1 + rng.below(bytes.len() - start);
            bytes.drain(start..end);
        }
        4 => {
            bytes.truncate(rng.below(bytes.len() + 1));
        }
        5 => {
            let start = rng.below(bytes.len());
            let width = 1 + rng.below((bytes.len() - start).min(32));
            let chunk = bytes[start..start + width].to_vec();
            let position = rng.below(bytes.len() + 1);
            bytes.splice(position..position, chunk);
        }
        6 => {
            let first = rng.below(bytes.len());
            let second = rng.below(bytes.len());
            bytes.swap(first, second);
        }
        _ => {
            const INTERESTING: [u32; 8] = [
                0,
                1,
                0xFF,
                0xFFFF,
                64 * 1024 - 1,
                64 * 1024,
                64 * 1024 + 1,
                u32::MAX,
            ];
            let value = INTERESTING[rng.below(INTERESTING.len())];
            let width = if rng.below(2) == 0 { 2 } else { 4 };
            if bytes.len() >= width {
                let position = rng.below(bytes.len() - width + 1);
                let encoded = value.to_le_bytes();
                bytes[position..position + width].copy_from_slice(&encoded[..width]);
            } else {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    bytes.truncate(max_bytes);
    bytes
}

/// 割り当ての現在量とpeakを数える計測器。
#[derive(Debug)]
struct PeakTracker {
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl PeakTracker {
    const fn new() -> Self {
        Self {
            current: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    fn alloc(&self, size: usize) {
        let current = self.current.fetch_add(size, Ordering::SeqCst);
        self.peak
            .fetch_max(current.saturating_add(size), Ordering::SeqCst);
    }

    /// 計測開始前の確保の解放に対応するため飽和減算する。
    fn free(&self, size: usize) {
        let mut current = self.current.load(Ordering::SeqCst);
        while let Err(actual) = self.current.compare_exchange_weak(
            current,
            current.saturating_sub(size),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            current = actual;
        }
    }

    fn reset(&self) {
        self.current.store(0, Ordering::SeqCst);
        self.peak.store(0, Ordering::SeqCst);
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

struct CountingAlloc;

static TRACKER: PeakTracker = PeakTracker::new();

thread_local! {
    /// このthreadの確保を`TRACKER`へ数えるか。`run_guarded`のworker threadだけが
    /// 立てる。計測中にほかのthread（並列に走るtestなど）が確保しても、peakへ
    /// 混ざらない。const初期化の`Cell<bool>`は確保もdestructorも伴わないため、
    /// allocatorの中から読んでも再帰しない。
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}

/// 今のthreadの確保を数えるか。TLSを読めない時は数えない。
fn counted() -> bool {
    COUNTED.try_with(Cell::get).unwrap_or(false)
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Systemへ委譲し、成功時のlayout sizeだけを数える。
        unsafe {
            let pointer = System.alloc(layout);
            if !pointer.is_null() && counted() {
                TRACKER.alloc(layout.size());
            }
            pointer
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: Systemへ委譲し、確保と同じsizeを戻す。
        unsafe {
            System.dealloc(pointer, layout);
            if counted() {
                TRACKER.free(layout.size());
            }
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Systemへ委譲し、成功時に差分だけを数える。
        unsafe {
            let grown = System.realloc(pointer, layout, new_size);
            if !grown.is_null() && counted() {
                if new_size >= layout.size() {
                    TRACKER.alloc(new_size - layout.size());
                } else {
                    TRACKER.free(layout.size() - new_size);
                }
            }
            grown
        }
    }
}

/// guard付きtaskの結果。
#[derive(Debug)]
enum GuardOutcome {
    Done { peak: usize },
    Panic { message: String },
    Timeout,
}

/// taskを分離threadで実行し、panicとtimeoutを検出する。
/// timeout時はworker threadを残したまま復帰する。CLIはprocess終了で回収し、
/// testは失敗後にbinary終了で回収する。
#[cfg(test)]
static GUARD_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_guarded(task: impl FnOnce() + Send + 'static, timeout: Duration) -> GuardOutcome {
    // test binaryは並列実行のため、peak計測だけを直列化する。本番は単threadである。
    #[cfg(test)]
    let _serial = GUARD_SERIAL.lock().expect("fuzz guard lock must be free");
    TRACKER.reset();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        COUNTED.with(|counted| counted.set(true));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(())) => GuardOutcome::Done {
            peak: TRACKER.peak(),
        },
        Ok(Err(payload)) => GuardOutcome::Panic {
            message: panic_message(&payload),
        },
        Err(_) => GuardOutcome::Timeout,
    }
}

fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else {
        "unknown panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_targets_by_cli_name() {
        assert_eq!(FuzzTarget::parse("fat32"), Some(FuzzTarget::Fat32));
        assert_eq!(FuzzTarget::parse("elf"), Some(FuzzTarget::Elf));
        assert_eq!(
            FuzzTarget::parse("boot-payload"),
            Some(FuzzTarget::BootPayload)
        );
        assert_eq!(FuzzTarget::parse("qemu"), None);
        assert_eq!(FuzzTarget::parse(""), None);
        assert_eq!(FuzzTarget::Fat32.name(), "fat32");
        assert_eq!(FuzzTarget::Elf.name(), "elf");
        assert_eq!(FuzzTarget::BootPayload.name(), "boot-payload");
        assert_eq!(FuzzTarget::parse("net"), Some(FuzzTarget::Net));
        assert_eq!(FuzzTarget::Net.name(), "net");
        assert_eq!(FuzzTarget::parse("fdt"), Some(FuzzTarget::Fdt));
        assert_eq!(FuzzTarget::Fdt.name(), "fdt");
        assert_eq!(
            FuzzTarget::parse("fat32-write"),
            Some(FuzzTarget::Fat32Write)
        );
        assert_eq!(FuzzTarget::Fat32Write.name(), "fat32-write");
        for target in FuzzTarget::ALL {
            assert_eq!(FuzzTarget::parse(target.name()), Some(target));
        }
        assert_eq!(
            FuzzTarget::cli_names(),
            "fat32|elf|boot-payload|net|fdt|fat32-write"
        );
        assert_eq!(
            FuzzError::UnknownTarget("qemu".to_owned()).to_string(),
            "unknown fuzz target: qemu (expected fat32|elf|boot-payload|net|fdt|fat32-write)"
        );
    }

    #[test]
    fn fdt_seed_describes_a_two_hart_qemu_virt_machine() {
        let spec = MachineSpec::from_dtb(&fdt_seed()).expect("the seed is a valid machine");
        assert_eq!(spec.ram, 0x8000_0000..0x8800_0000);
        assert_eq!(spec.uart_base, 0x1000_0000);
        assert_eq!(spec.timebase_hz, 10_000_000);
        assert_eq!(spec.virtio_mmio[..spec.virtio_mmio_count], [0x1000_1000]);
        assert_eq!(spec.virtio_mmio_irq[..spec.virtio_mmio_count], [1]);
        assert_eq!(spec.plic_base, 0x0c00_0000);
        assert_eq!(spec.plic_s_context(0), Some(1));
        assert_eq!(spec.plic_s_context(1), Some(3));
        assert_eq!((spec.rtc_base, spec.rtc_irq), (0x0010_1000, 11));
    }

    #[test]
    fn the_qemu_dtb_in_the_corpus_lists_virtio_slots_in_node_order() {
        // QEMU `virt`（`-smp 2 -m 128M`）が実際に渡したDTBである。virtio-mmioの
        // nodeはaddressの降順に並ぶため、slotの並びからirqを推測するparserは
        // ここで食い違う。
        let path = crate::workspace_root().join("xtask/corpus/fdt/qemu-virt-smp2.bin");
        let dtb = std::fs::read(&path).expect("the corpus holds the QEMU DTB");
        let spec = MachineSpec::from_dtb(&dtb).expect("QEMU's own DTB is a valid machine");
        assert_eq!(spec.ram, 0x8000_0000..0x8800_0000);
        assert_eq!(spec.uart_base, 0x1000_0000);
        assert_eq!(spec.timebase_hz, 10_000_000);
        assert_eq!(spec.virtio_mmio_count, VIRTIO_MMIO_MAX);
        assert_eq!(
            spec.virtio_mmio,
            [
                0x1000_8000,
                0x1000_7000,
                0x1000_6000,
                0x1000_5000,
                0x1000_4000,
                0x1000_3000,
                0x1000_2000,
                0x1000_1000
            ]
        );
        assert_eq!(spec.virtio_mmio_irq, [8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(spec.plic_base, 0x0c00_0000);
        assert_eq!(spec.plic_s_context(0), Some(1));
        assert_eq!(spec.plic_s_context(1), Some(3));
        assert_eq!((spec.rtc_base, spec.rtc_irq), (0x0010_1000, 11));
    }

    /// corpusは変異の起点であり、組み込みseedもcorpusのfileも、それぞれの
    /// harnessをそのまま通る。空の入力はどのparserも拒否し、findingにならない。
    #[test]
    fn every_corpus_seed_and_empty_input_pass_their_target() {
        let corpus = crate::workspace_root().join("xtask/corpus");
        for target in FuzzTarget::ALL {
            let seeds = load_corpus(&corpus, target, DEFAULT_MAX_BYTES)
                .expect("every target has a corpus directory");
            assert!(
                seeds.len() > builtin_seeds(target).len(),
                "{target:?} has no corpus file"
            );
            for input in seeds.iter().map(Vec::as_slice).chain([&[][..]]) {
                let outcome = run_input(target, input, Duration::from_secs(5), DEFAULT_ALLOC_CAP);
                assert!(
                    matches!(outcome, InputOutcome::Pass { .. }),
                    "{target:?}: {outcome:?}"
                );
            }
        }
    }

    #[test]
    fn net_seed_reaches_arp_icmp_and_udp_paths() {
        let seed = net_seed();
        let transmitted = Cell::new(0);
        let (mut stack, sockets) = feed_net(&seed, &transmitted);

        // ARP requestとICMP echo requestにだけ応答する。replyは応答しない。
        assert_eq!(transmitted.get(), 2);
        // ARP replyはcacheへ入り、解決は送信もpollもせずに返る。
        assert_eq!(stack.resolve(NET_PEER_IP), Ok(NET_PEER_MAC));
        assert_eq!(transmitted.get(), 2);
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        for ((owner, index), (port, data)) in [1, 2]
            .into_iter()
            .zip(sockets)
            .zip(NET_SOCKET_PORTS.into_iter().zip([&b"first"[..], b"second"]))
        {
            let index = index.expect("the stack has room for two sockets");
            assert_eq!(stack.socket_local_port(owner, index), Some(port));
            assert_eq!(
                stack.socket_recv_from(owner, index, &mut buf),
                Ok(Some((NET_PEER_IP, 7777, data.len())))
            );
            assert_eq!(&buf[..data.len()], data);
        }
    }

    #[test]
    fn net_feed_splits_frames_and_keeps_a_truncated_tail() {
        let transmitted = Cell::new(0);
        let mut feed = FrameFeed {
            rest: &[2, 0, 0xaa, 0xbb, 5, 0, 0xcc, 0xdd, 0xee],
            transmitted: &transmitted,
        };
        assert_eq!(feed.next_frame(), Some(&[0xaa, 0xbb][..]));
        // 宣言長5に対して残りは3 byteしかない。
        assert_eq!(feed.next_frame(), Some(&[0xcc, 0xdd, 0xee][..]));
        assert_eq!(feed.next_frame(), None);

        let mut feed = FrameFeed {
            rest: &[7],
            transmitted: &transmitted,
        };
        assert_eq!(feed.next_frame(), Some(&[7][..]));
        assert_eq!(feed.next_frame(), None);
    }

    #[test]
    fn net_harness_passes_its_seed_and_empty_input() {
        for input in [net_seed(), Vec::new()] {
            assert!(matches!(
                run_input(
                    FuzzTarget::Net,
                    &input,
                    Duration::from_secs(5),
                    DEFAULT_ALLOC_CAP
                ),
                InputOutcome::Pass { .. }
            ));
        }
    }

    #[test]
    fn rng_replays_the_same_stream_for_the_same_seed() {
        let first = FuzzRng::new(27);
        let second = FuzzRng::new(27);
        let third = FuzzRng::new(28);

        let first_stream = stream(first, 64);
        let second_stream = stream(second, 64);
        let third_stream = stream(third, 64);

        assert_eq!(first_stream, second_stream);
        assert_ne!(first_stream, third_stream);
        assert!(first_stream.iter().any(|value| *value != 0));
    }

    #[test]
    fn rng_seed_zero_does_not_stick_at_zero() {
        let values = stream(FuzzRng::new(0), 8);

        assert!(values.iter().all(|value| *value != 0));
    }

    #[test]
    fn mutate_stays_within_max_bytes() {
        let mut rng = FuzzRng::new(11);
        let seed = vec![7u8; 100];
        for _ in 0..500 {
            let output = mutate(&mut rng, &seed, 64);
            assert!(output.len() <= 64);
        }
        let empty = mutate(&mut rng, &[], 64);
        assert!(empty.len() <= 64);
    }

    #[test]
    fn mutate_replays_identically_for_the_same_seed() {
        let seed = vec![3u8; 80];
        let mut first = FuzzRng::new(9);
        let mut second = FuzzRng::new(9);
        for _ in 0..20 {
            assert_eq!(
                mutate(&mut first, &seed, 128),
                mutate(&mut second, &seed, 128)
            );
        }
    }

    #[test]
    fn run_input_passes_and_reports_alloc_peak() {
        for target in [FuzzTarget::Fat32, FuzzTarget::Elf, FuzzTarget::BootPayload] {
            let seeds = builtin_seeds(target);
            let outcome = run_input(target, &seeds[0], Duration::from_secs(5), DEFAULT_ALLOC_CAP);
            assert!(
                matches!(outcome, InputOutcome::Pass { .. }),
                "{target:?}: {outcome:?}"
            );
        }
    }

    #[test]
    fn run_input_treats_rejected_input_as_pass() {
        let outcome = run_input(
            FuzzTarget::Elf,
            b"not an elf",
            Duration::from_secs(5),
            DEFAULT_ALLOC_CAP,
        );
        assert!(matches!(outcome, InputOutcome::Pass { .. }));
    }

    #[test]
    fn panic_messages_extract_text() {
        let text: Box<dyn Any + Send> = Box::new("boom".to_owned());
        assert_eq!(panic_message(&text), "boom");
        let raw: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(panic_message(&raw), "boom");
    }

    /// 計測は`run_guarded`のworker threadの確保だけを数える。並列に走るtestが
    /// 計測中に大きく確保しても（`disk`のtestは約34 MiBのimageを作る）、
    /// 別のtestの入力が上限超過と判定されてはならない。
    #[test]
    fn run_guarded_ignores_allocations_on_other_threads() {
        let (started, wait_started) = mpsc::channel();
        let (allocated, wait_allocated) = mpsc::channel();
        let other = std::thread::spawn(move || {
            wait_started.recv().expect("the task starts");
            let large = vec![1u8; 64 << 20];
            allocated.send(()).expect("the task waits");
            large.len()
        });
        let outcome = run_guarded(
            move || {
                started.send(()).expect("the other thread waits");
                wait_allocated.recv().expect("the other thread allocates");
            },
            Duration::from_secs(5),
        );
        assert_eq!(other.join().expect("the other thread finishes"), 64 << 20);
        assert!(
            matches!(outcome, GuardOutcome::Done { peak } if peak < 1 << 20),
            "{outcome:?}"
        );
    }

    #[test]
    fn run_guarded_reports_a_panicking_task_with_its_message() {
        let outcome = run_guarded(|| panic!("planted finding"), Duration::from_secs(5));
        assert!(
            matches!(&outcome, GuardOutcome::Panic { message } if message == "planted finding"),
            "{outcome:?}"
        );
    }

    /// `cargo xtask fuzz`はdev profileでbuildされる。profileが`panic = "abort"`を
    /// 指定すると、panicした入力は`run_guarded`のcatch_unwindへ届く前にprocessを
    /// 止める。findingは保存されず、再現commandも表示されない。testはprofileの
    /// 指定にかかわらずunwindでbuildされ、上のtestでは気づけないため、profileを
    /// 書けるfileを直接検査する。
    #[test]
    fn cargo_profiles_leave_the_panic_strategy_to_each_target() {
        let root = crate::workspace_root();
        let manifest = std::fs::read_to_string(root.join("Cargo.toml"))
            .expect("must read the workspace manifest");
        // 読む先を取り違えると空の結果で素通りするため、workspaceの宣言へ届いたことを確かめる。
        assert!(manifest.contains("[workspace]"), "{manifest}");
        let config = std::fs::read_to_string(root.join(".cargo/config.toml")).unwrap_or_default();
        let mut offending = Vec::new();
        for (file, text) in [("Cargo.toml", &manifest), (".cargo/config.toml", &config)] {
            let mut table = "";
            for line in text.lines().map(str::trim) {
                if line.starts_with('[') {
                    table = line;
                } else if table.starts_with("[profile")
                    && line.split('=').next().map(str::trim) == Some("panic")
                {
                    offending.push(format!("{file}: {table} {line}"));
                }
            }
        }
        assert!(
            offending.is_empty(),
            "a profile must not fix the panic strategy; the RISC-V targets already abort, \
             and `cargo xtask fuzz` needs unwinding to save panicking inputs: {offending:?}"
        );
    }

    #[test]
    fn run_rejects_missing_corpus_and_zero_iters() {
        let config = FuzzConfig {
            target: FuzzTarget::Elf,
            seed: 1,
            iters: 0,
            max_bytes: 128,
            input_timeout: Duration::from_secs(1),
            time_limit: None,
            alloc_cap: DEFAULT_ALLOC_CAP,
            corpus_dir: PathBuf::from("nonexistent-corpus-dir"),
            output_dir: PathBuf::from("unused"),
            replay_input: None,
        };
        assert_eq!(
            run(&config),
            Err(FuzzError::InvalidConfig("iters must be at least 1"))
        );

        let config = FuzzConfig { iters: 1, ..config };
        assert!(
            matches!(run(&config), Err(FuzzError::MissingCorpus { .. })),
            "missing corpus must fail before generating inputs"
        );
    }

    #[test]
    fn run_replays_one_input_from_a_file() {
        let path = std::env::temp_dir().join(format!("minios-fuzz-seed-{}", std::process::id()));
        std::fs::write(&path, elf_seed()).unwrap();
        let config = FuzzConfig {
            target: FuzzTarget::Elf,
            seed: 1,
            iters: 1,
            max_bytes: 128,
            input_timeout: Duration::from_secs(5),
            time_limit: None,
            alloc_cap: DEFAULT_ALLOC_CAP,
            corpus_dir: PathBuf::from("unused"),
            output_dir: PathBuf::from("unused"),
            replay_input: Some(path.clone()),
        };
        let report = run(&config).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(report.iters_run, 1);
    }

    fn stream(mut rng: FuzzRng, count: usize) -> Vec<u64> {
        (0..count).map(|_| rng.next_u64()).collect()
    }
}
