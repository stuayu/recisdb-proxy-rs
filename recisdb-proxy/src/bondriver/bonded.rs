//! 複数搬送波の BS8K を、搬送波ごとの BonDriver から受けて 1 本の TLV にする。
//!
//! ケーブルテレビの BS8K は 3 搬送波に分けて送られる (拡張 TSMF、`tsmf_bond` を参照)。
//! px4daemon は同じ DriverHost の受信機を自分で開いて合成するが (`px4_daemon` の空間 5)、
//! Windows の BonDriver (BonDriverProxyEx 経由を含む) にはその手段がない。そこで、
//! 搬送波ごとに別の BonDriver を開き、ここで合成する。
//!
//! チューナーパス:
//!
//! ```text
//! tsmfbond:<空間>/<ch1>,<ch2>,<ch3>|<BonDriver 1>|<BonDriver 2>|<BonDriver 3>
//! ```
//!
//! - `<空間>/<chN>` は、N 本目の BonDriver で選局する空間とチャンネル (その BonDriver の
//!   番号)。各チャンネルは、TSMF ヘッダーを含む全スロットをそのまま出すもの (TSMF の TS
//!   選択や TLV への組み直しをしないもの) を指す。搬送波の順序は TSMF ヘッダーの
//!   `carrier_sequence` で決めるので、並べる順は問わない。
//! - BonDriver は搬送波ごとに別のファイル (別の DLL の複製) にする。同じ DLL を 2 回
//!   読み込むと同じモジュールが返り、インスタンスを共有する BonDriver があるため。
//! - `|` は Windows のパスに使えない文字なので、区切りに使う。
//!
//! このドライバは空間 0・チャンネル 0 だけを持つ (`BS8K`)。出力は合成した生 TLV で、
//! 受信機側で復号していない (B61 は合成の後でしか掛けられない)。登録は
//! `stream_format='mmttlv'` で、復号には `[mmttlv] bond_descrambler_command` を使う。
//!
//! 搬送波が 1 本でも欠けると合成できない。一定時間 TLV が出なければ位相を
//! 取り直し、それでも出力が戻らなければ読み出しをエラーにしてリーダーを止める。

use std::cell::RefCell;
use std::io;
use std::time::{Duration, Instant};

use log::{info, warn};

use super::tsmf_bond::{find_last_header, BondCombiner, ExtHeader};
use crate::tuner::ts_source::TsSource;

/// チューナーパスの接頭辞。
pub const PATH_PREFIX: &str = "tsmfbond:";

/// 選局の後、各搬送波の TSMF ヘッダーを待つ時間。
const HEADER_WAIT: Duration = Duration::from_secs(5);
/// 合成した TLV がこの間まったく出なければ、搬送波が欠けたとみなす。
pub const STALL_LIMIT: Duration = Duration::from_secs(10);
/// 起動直後は位相の取得に時間がかかるため、最初の取り直しまで長く待つ。
const STARTUP_STALL_LIMIT: Duration = Duration::from_secs(20);

/// 合成停止は一時的な読み出しタイムアウトではなく、リーダーを閉じて取り直す。
#[derive(Debug)]
struct BondStalled(String);

impl std::fmt::Display for BondStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BondStalled {}

pub(crate) fn is_bond_stalled(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<BondStalled>())
}

#[cfg(test)]
pub(crate) fn test_bond_stalled() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        BondStalled("テスト用の合成停止".into()),
    )
}
/// 1 搬送波の読み出し 1 回の大きさ。
const SCRATCH: usize = 1 << 20;
/// 1 回の `get_ts_stream` で、1 搬送波から読む回数の上限 (他の搬送波を待たせない)。
const MAX_READS_PER_CALL: usize = 16;

/// チューナーパスを分解した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BondSpec {
    /// 各 BonDriver で選局する空間。
    pub space: u32,
    /// N 本目の BonDriver で選局するチャンネル。
    pub channels: Vec<u32>,
    /// N 本目の BonDriver のパス。
    pub members: Vec<String>,
}

/// `path` が合成ドライバのパスか。
pub fn is_bond_path(path: &str) -> bool {
    path.starts_with(PATH_PREFIX)
}

/// `tsmfbond:<空間>/<ch1>,<ch2>,...|<BonDriver 1>|<BonDriver 2>|...` を分解する。
pub fn parse_path(path: &str) -> io::Result<BondSpec> {
    let invalid = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "tsmfbond: {why} (expected tsmfbond:<space>/<ch1>,<ch2>,...|<dll1>|<dll2>|...)"
            ),
        )
    };
    let rest = path
        .strip_prefix(PATH_PREFIX)
        .ok_or_else(|| invalid("missing prefix"))?;
    let mut parts = rest.split('|');
    let tune = parts.next().unwrap_or_default().trim();
    let (space, chs) = tune
        .split_once('/')
        .ok_or_else(|| invalid("missing <space>/<channels>"))?;
    let space: u32 = space.trim().parse().map_err(|_| invalid("bad space"))?;
    let channels = chs
        .split(',')
        .map(|c| c.trim().parse::<u32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("bad channel number"))?;
    let members: Vec<String> = parts
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    if channels.len() < 2 {
        return Err(invalid("at least two carriers are needed"));
    }
    if members.len() != channels.len() {
        return Err(invalid(
            "the number of BonDrivers must equal the number of channels",
        ));
    }
    if members.iter().any(|m| is_bond_path(m)) {
        return Err(invalid("a member cannot itself be a tsmfbond path"));
    }
    Ok(BondSpec {
        space,
        channels,
        members,
    })
}

/// 選局できた搬送波の組の検証結果: `order[k]` は `carrier_sequence == k + 1` の BonDriver。
fn order_carriers(headers: &[Option<ExtHeader>]) -> io::Result<Vec<usize>> {
    let n = headers.len();
    let unavailable = |why: String| io::Error::new(io::ErrorKind::AddrNotAvailable, why);
    let mut order = vec![usize::MAX; n];
    let mut group = None;
    for (i, h) in headers.iter().enumerate() {
        let h = h.as_ref().ok_or_else(|| {
            unavailable(format!("tsmfbond: no TSMF header on BonDriver {}", i + 1))
        })?;
        if !h.is_multi_carrier() {
            return Err(unavailable(format!(
                "tsmfbond: BonDriver {} is not on a multi-carrier (extended TSMF) carrier",
                i + 1
            )));
        }
        if h.number_of_carriers as usize != n {
            return Err(unavailable(format!(
                "tsmfbond: group {} has {} carriers but {} BonDrivers are configured",
                h.group_id, h.number_of_carriers, n
            )));
        }
        if *group.get_or_insert(h.group_id) != h.group_id {
            return Err(unavailable(format!(
                "tsmfbond: BonDriver {} is on group {}, not group {}",
                i + 1,
                h.group_id,
                group.unwrap_or_default()
            )));
        }
        let k = h.carrier_sequence as usize - 1;
        if order[k] != usize::MAX {
            return Err(unavailable(format!(
                "tsmfbond: BonDrivers {} and {} both receive carrier {}",
                order[k] + 1,
                i + 1,
                k + 1
            )));
        }
        order[k] = i;
    }
    Ok(order)
}

struct State {
    /// 選局済みのとき `Some`。`order[k]` は第 k+1 搬送波の BonDriver。
    order: Option<Vec<usize>>,
    combiner: BondCombiner,
    scratch: Vec<u8>,
    /// 最後に TLV を出した時刻 (選局直後は選局の時刻)。
    last_output: Instant,
    /// 最後に TLV を出してから受け取った入力のバイト数 (搬送波ごと)。
    input_since_output: Vec<u64>,
    /// 出力が戻るまでの位相取り直しの有無。
    resync_attempted: bool,
    has_output: bool,
}

/// 搬送波ごとの BonDriver を合成して、1 本の TLV を読ませる。
pub(crate) struct BondedSource<T: TsSource> {
    spec: BondSpec,
    members: Vec<T>,
    state: RefCell<State>,
    /// 受信時刻の源。合成器は搬送波間の到着のずれを時刻で比べるので、テストでは
    /// 進み方を決めた時計に差し替える。
    clock: Box<dyn Fn() -> Instant>,
}

impl<T: TsSource> BondedSource<T> {
    pub fn new(spec: BondSpec, members: Vec<T>) -> Self {
        let n = members.len();
        Self {
            spec,
            members,
            state: RefCell::new(State {
                order: None,
                combiner: BondCombiner::new(n),
                scratch: vec![0u8; SCRATCH],
                last_output: Instant::now(),
                input_since_output: vec![0; n],
                resync_attempted: false,
                has_output: false,
            }),
            clock: Box::new(Instant::now),
        }
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: impl Fn() -> Instant + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// 選局の直後、TSMF ヘッダーが読めるまで (最大 [`HEADER_WAIT`]) 各搬送波を読む。
    fn read_header(&self, member: &T, scratch: &mut [u8]) -> io::Result<Option<ExtHeader>> {
        let deadline = Instant::now() + HEADER_WAIT;
        let mut acc: Vec<u8> = Vec::new();
        while Instant::now() < deadline {
            member.wait_ts_stream(100);
            loop {
                let (n, rem) = member.get_ts_stream(scratch)?;
                if n == 0 {
                    break;
                }
                acc.extend_from_slice(&scratch[..n]);
                if rem == 0 {
                    break;
                }
            }
            // ヘッダーは 53 パケットに 1 回。数フレーム分あれば足りる。
            if acc.len() >= 188 * 53 * 8 {
                if let Some(h) = find_last_header(&acc) {
                    return Ok(Some(h));
                }
                let keep = acc.len() - 188 * 53 * 2;
                acc.drain(..keep);
            }
        }
        Ok(find_last_header(&acc))
    }

    fn not_tuned() -> io::Error {
        io::Error::other("tsmfbond: not tuned")
    }
}

impl<T: TsSource> TsSource for BondedSource<T> {
    fn set_channel(&self, space: u32, channel: u32) -> io::Result<()> {
        if (space, channel) != (0, 0) {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("tsmfbond: only space 0 / channel 0 exists (asked {space}/{channel})"),
            ));
        }
        let mut st = self.state.borrow_mut();
        st.order = None;
        for (member, &ch) in self.members.iter().zip(&self.spec.channels) {
            member.set_channel(self.spec.space, ch)?;
        }
        let mut headers = Vec::with_capacity(self.members.len());
        for member in &self.members {
            headers.push(self.read_header(member, &mut st.scratch)?);
        }
        let order = order_carriers(&headers)?;
        info!(
            "[tsmfbond] combining group {} ({} carriers, BonDriver order {:?})",
            headers[0].as_ref().map_or(0, |h| h.group_id),
            order.len(),
            order.iter().map(|i| i + 1).collect::<Vec<_>>()
        );
        // ヘッダー探しで読んだ分は捨て、全搬送波を新しいデータからそろえる。
        for member in &self.members {
            member.purge_ts_stream();
        }
        st.combiner.clear();
        st.order = Some(order);
        st.last_output = (self.clock)();
        st.input_since_output.iter_mut().for_each(|b| *b = 0);
        st.resync_attempted = false;
        st.has_output = false;
        Ok(())
    }

    fn purge_ts_stream(&self) {
        for member in &self.members {
            member.purge_ts_stream();
        }
        let mut st = self.state.borrow_mut();
        st.combiner.clear();
        st.last_output = (self.clock)();
        st.input_since_output.iter_mut().for_each(|b| *b = 0);
        st.resync_attempted = false;
    }

    fn wait_ts_stream(&self, timeout_ms: u32) -> bool {
        if self.state.borrow().combiner.pending() > 0 {
            return true;
        }
        let per = (timeout_ms / self.members.len() as u32).max(1);
        let mut any = false;
        for member in &self.members {
            any |= member.wait_ts_stream(per);
        }
        any
    }

    fn get_ts_stream(&self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
        let mut guard = self.state.borrow_mut();
        let st = &mut *guard;
        let order = st.order.clone().ok_or_else(Self::not_tuned)?;
        let now = (self.clock)();
        for (k, &m) in order.iter().enumerate() {
            for _ in 0..MAX_READS_PER_CALL {
                let (n, rem) = self.members[m].get_ts_stream(&mut st.scratch)?;
                if n == 0 {
                    break;
                }
                st.combiner.push(k, &st.scratch[..n], now);
                st.input_since_output[k] += n as u64;
                if rem == 0 {
                    break;
                }
            }
        }
        st.combiner.pump();
        let n = st.combiner.read(buf);
        if n > 0 {
            st.last_output = now;
            st.input_since_output.iter_mut().for_each(|b| *b = 0);
            st.has_output = true;
            if st.resync_attempted {
                info!("[tsmfbond] carriers are combining again");
                st.resync_attempted = false;
            }
        } else if now.duration_since(st.last_output)
            >= if !st.has_output && !st.resync_attempted {
                STARTUP_STALL_LIMIT
            } else {
                STALL_LIMIT
            }
        {
            // 出力が止まった: 搬送波が来ていないか、位相が取れない。
            // まず位相を取り直し、それでも戻らなければ終了する。
            // 最後に出してからの入力が、一番多い搬送波の 4 分の 1 に満たない搬送波を
            // 「来ていない」とみなす (止まる直前に少し届いた分があるので 0 とは限らない)。
            let most = st.input_since_output.iter().copied().max().unwrap_or(0);
            let silent: Vec<usize> = st
                .input_since_output
                .iter()
                .enumerate()
                .filter(|(_, &b)| most == 0 || b < most / 4)
                .map(|(k, _)| k + 1)
                .collect();
            let stats = st.combiner.stats();
            if !st.resync_attempted {
                warn!(
                    "[tsmfbond] no TLV for {:?}; retrying phase alignment; silent carriers {:?}, input {:?}, stats {:?}",
                    now.duration_since(st.last_output), silent, st.input_since_output, stats
                );
                st.combiner.clear();
                st.resync_attempted = true;
                st.last_output = now;
                return Ok((0, 0));
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                BondStalled(format!(
                    "tsmfbond: carriers stopped combining (carriers without data: {silent:?}, resyncs {})",
                    stats.resyncs
                )),
            ));
        }
        Ok((n, st.combiner.pending()))
    }

    fn get_signal_level(&self) -> f32 {
        // 一番弱い搬送波が合成の質を決める。
        self.members
            .iter()
            .map(|m| m.get_signal_level())
            .fold(f32::INFINITY, f32::min)
            .min(f32::MAX)
    }
}

impl<T: TsSource> BondedSource<T> {
    pub fn last_channel_locked(&self) -> Option<bool> {
        Some(self.state.borrow().order.is_some())
    }

    pub fn enum_tuning_space(&self, space: u32) -> Option<String> {
        (space == 0).then(|| "BS8K".to_string())
    }

    pub fn enum_channel_name(&self, space: u32, channel: u32) -> Option<String> {
        ((space, channel) == (0, 0)).then(|| "BS8K".to_string())
    }
}

/// 合成ドライバ (`tsmfbond:`) だけが復号器を通す。復号器が無いと合成した TLV は
/// スクランブルされたままなので、TLV のクライアントには渡さない。番組情報は
/// スクランブルされないので、スキャンと番組表はそのまま動く。
pub fn mmt_config_for(
    path: &str,
    config: &crate::tuner::mmt_pipe::MmtTlvConfig,
) -> crate::tuner::mmt_pipe::MmtTlvConfig {
    let mut config = config.clone();
    if !is_bond_path(path) {
        config.tlv_descrambler = None;
        config.withhold_raw_tlv = false;
        return config;
    }
    config.withhold_raw_tlv = config.tlv_descrambler.is_none();
    if config.withhold_raw_tlv {
        warn!(
            "[tsmfbond] [mmttlv] bond_descrambler_command が無いため、合成した TLV は配信しません"
        );
    }
    config
}

/// 開いたチューナー: 通常の BonDriver か、搬送波を合成するドライバ (`tsmfbond:`)。
///
/// リーダー・ウォームアップ・スキャンは、チューナーをここから開く。メソッドは
/// `BonDriverTuner` と同じ形にしてあるので、呼び出し側はどちらかを意識しない。
pub(crate) enum OpenedTuner {
    Single(super::BonDriverTuner),
    Bonded(BondedSource<super::BonDriverTuner>),
}

impl OpenedTuner {
    /// `path` を開く。`tsmfbond:` なら、搬送波ごとの BonDriver をすべて開く。
    pub fn open(path: &str) -> io::Result<Self> {
        if !is_bond_path(path) {
            return Ok(Self::Single(super::BonDriverTuner::new(path)?));
        }
        let spec = parse_path(path)?;
        let mut members = Vec::with_capacity(spec.members.len());
        for member in &spec.members {
            // 1 本でも開けなければ、開いた分は drop で閉じる。
            members.push(super::BonDriverTuner::new(member)?);
        }
        Ok(Self::Bonded(BondedSource::new(spec, members)))
    }

    pub fn set_channel(&self, space: u32, channel: u32) -> io::Result<()> {
        match self {
            Self::Single(t) => t.set_channel(space, channel),
            Self::Bonded(t) => TsSource::set_channel(t, space, channel),
        }
    }

    pub fn get_signal_level(&self) -> f32 {
        match self {
            Self::Single(t) => t.get_signal_level(),
            Self::Bonded(t) => TsSource::get_signal_level(t),
        }
    }

    pub fn last_channel_locked(&self) -> Option<bool> {
        match self {
            Self::Single(t) => t.last_channel_locked(),
            Self::Bonded(t) => t.last_channel_locked(),
        }
    }

    pub fn signal_measurement_unsupported(&self) -> bool {
        match self {
            Self::Single(t) => t.signal_measurement_unsupported(),
            Self::Bonded(_) => false,
        }
    }

    pub fn wait_ts_stream(&self, timeout_ms: u32) -> bool {
        match self {
            Self::Single(t) => t.wait_ts_stream(timeout_ms),
            Self::Bonded(t) => TsSource::wait_ts_stream(t, timeout_ms),
        }
    }

    pub fn get_ts_stream(&self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
        match self {
            Self::Single(t) => t.get_ts_stream(buf),
            Self::Bonded(t) => TsSource::get_ts_stream(t, buf),
        }
    }

    pub fn get_ts_stream_stats(&self) -> Option<(u64, u64, u64, u64)> {
        match self {
            Self::Single(t) => t.get_ts_stream_stats(),
            Self::Bonded(_) => None,
        }
    }

    pub fn purge_ts_stream(&self) {
        match self {
            Self::Single(t) => t.purge_ts_stream(),
            Self::Bonded(t) => TsSource::purge_ts_stream(t),
        }
    }

    pub fn enum_tuning_space(&self, space: u32) -> Option<String> {
        match self {
            Self::Single(t) => t.enum_tuning_space(space),
            Self::Bonded(t) => t.enum_tuning_space(space),
        }
    }

    pub fn enum_channel_name(&self, space: u32, channel: u32) -> Option<String> {
        match self {
            Self::Single(t) => t.enum_channel_name(space, channel),
            Self::Bonded(t) => t.enum_channel_name(space, channel),
        }
    }

    pub fn version(&self) -> u8 {
        match self {
            Self::Single(t) => t.version(),
            Self::Bonded(_) => 2,
        }
    }
}

impl TsSource for OpenedTuner {
    fn set_channel(&self, space: u32, channel: u32) -> io::Result<()> {
        OpenedTuner::set_channel(self, space, channel)
    }
    fn purge_ts_stream(&self) {
        OpenedTuner::purge_ts_stream(self)
    }
    fn wait_ts_stream(&self, timeout_ms: u32) -> bool {
        OpenedTuner::wait_ts_stream(self, timeout_ms)
    }
    fn get_ts_stream(&self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
        OpenedTuner::get_ts_stream(self, buf)
    }
    fn get_ts_stream_stats(&self) -> Option<(u64, u64, u64, u64)> {
        OpenedTuner::get_ts_stream_stats(self)
    }
    fn get_signal_level(&self) -> f32 {
        OpenedTuner::get_signal_level(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::VecDeque;

    #[test]
    fn parses_a_windows_style_path() {
        let spec = parse_path(
            r"tsmfbond:2/81, 82,83|C:\DTV\a\BonDriver_A.dll|C:\DTV\b\BonDriver_B.dll|C:\DTV\c\BonDriver_C.dll",
        )
        .unwrap();
        assert_eq!(spec.space, 2);
        assert_eq!(spec.channels, vec![81, 82, 83]);
        assert_eq!(spec.members[1], r"C:\DTV\b\BonDriver_B.dll");
        assert!(is_bond_path("tsmfbond:0/1,2|a|b"));
        assert!(!is_bond_path(r"C:\DTV\BonDriver.dll"));
    }

    #[test]
    fn only_a_bonded_tune_without_a_descrambler_withholds_raw_tlv() {
        use crate::tuner::mmt_pipe::{MmtTlvConfig, TlvFilterCommand};
        let base = MmtTlvConfig {
            tlv_descrambler: Some(TlvFilterCommand {
                command_path: "b61pipe".into(),
                args: Vec::new(),
            }),
            withhold_raw_tlv: false,
        };
        let bonded = mmt_config_for("tsmfbond:0/1,2|a|b", &base);
        assert!(bonded.tlv_descrambler.is_some() && !bonded.withhold_raw_tlv);
        let single = mmt_config_for(r"C:\DTV\BonDriver.dll", &base);
        assert!(single.tlv_descrambler.is_none() && !single.withhold_raw_tlv);
        let none = mmt_config_for("tsmfbond:0/1,2|a|b", &MmtTlvConfig::default());
        assert!(none.withhold_raw_tlv);
    }
    #[test]
    fn rejects_malformed_paths() {
        for bad in [
            "tsmfbond:2|a|b",
            "tsmfbond:x/1,2|a|b",
            "tsmfbond:0/1|a",
            "tsmfbond:0/1,2,3|a|b",
            "tsmfbond:0/1,2|a|tsmfbond:0/1,2|b|c",
        ] {
            let err = parse_path(bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    // ---- 搬送波を作る (tsmf_bond のテストと同じ作り) ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= (b as u32) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04c1_1db7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn tlv_stream(rng: &mut Rng, bytes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while out.len() < bytes {
            let (kind, len) = if rng.next() % 3 == 0 {
                (0xff, (rng.next() % 120) as usize)
            } else {
                (0x03, 900 + (rng.next() % 700) as usize)
            };
            out.extend_from_slice(&[0x7f, kind, (len >> 8) as u8, len as u8]);
            out.extend((0..len).map(|_| rng.next() as u8));
        }
        out
    }

    fn divide(stream: &[u8]) -> Vec<[u8; 188]> {
        let mut starts = Vec::new();
        let mut q = 0;
        while q + 4 <= stream.len() {
            starts.push(q);
            q += 4 + ((stream[q + 2] as usize) << 8 | stream[q + 3] as usize);
        }
        let (mut packets, mut pos, mut si) = (Vec::new(), 0, 0);
        while pos < stream.len() {
            let mut p = [0u8; 188];
            p[0] = 0x47;
            p[2] = 0x2d;
            while si < starts.len() && starts[si] < pos {
                si += 1;
            }
            if let Some(s) = starts.get(si).copied().filter(|&s| s < pos + 184) {
                p[1] = 0x40;
                p[3] = (s - pos) as u8;
                let n = (stream.len() - pos).min(184);
                p[4..4 + n].copy_from_slice(&stream[pos..pos + n]);
                pos += 184;
            } else {
                let n = (stream.len() - pos).min(185);
                p[3..3 + n].copy_from_slice(&stream[pos..pos + n]);
                pos += 185;
            }
            packets.push(p);
        }
        packets
    }

    fn header(carriers: u8, seq: u8, pos: u8) -> [u8; 188] {
        let mut p = [0xffu8; 188];
        p[..9].copy_from_slice(&[0x47, 0x00, 0x2f, 0x10, 0xfa, 0x86, 0xe2, 0x80, 0x01]);
        p[73..99].fill(0x11);
        p[124] = 0xf0;
        p[125] = 0x7f;
        p[126] = 0xfe;
        p[127] = 8;
        p[128] = carriers;
        p[129] = seq;
        p[130] = 0x40 | pos;
        let crc = crc32(&p[4..184]);
        p[184..].copy_from_slice(&crc.to_be_bytes());
        p
    }

    /// 合成済みストリームを `carriers` 波の生 TS に分ける。
    fn carriers(stream: &[u8], carriers: usize) -> Vec<Vec<u8>> {
        let packets = divide(stream);
        let per_frame = 52 * carriers;
        let mut out = vec![Vec::new(); carriers];
        for f in 0..packets.len() / per_frame {
            for (c, o) in out.iter_mut().enumerate() {
                o.extend_from_slice(&header(carriers as u8, c as u8 + 1, (f % 4) as u8));
                for k in 0..52 {
                    o.extend_from_slice(&packets[f * per_frame + k * carriers + c]);
                }
            }
        }
        out
    }

    /// 1 搬送波を返す BonDriver の偽物。`get_ts_stream` のたびに `chunk` バイトずつ返す。
    struct FakeCarrier {
        data: RefCell<VecDeque<u8>>,
        chunk: usize,
        tuned: Cell<Option<(u32, u32)>>,
        /// `true` にすると以後データを返さない (搬送波が落ちた想定)。
        dead: Cell<bool>,
    }

    impl FakeCarrier {
        fn new(data: Vec<u8>, chunk: usize) -> Self {
            Self {
                data: RefCell::new(data.into()),
                chunk,
                tuned: Cell::new(None),
                dead: Cell::new(false),
            }
        }
    }

    impl TsSource for &FakeCarrier {
        fn set_channel(&self, space: u32, channel: u32) -> io::Result<()> {
            self.tuned.set(Some((space, channel)));
            Ok(())
        }
        fn purge_ts_stream(&self) {}
        fn wait_ts_stream(&self, _timeout_ms: u32) -> bool {
            !self.dead.get() && !self.data.borrow().is_empty()
        }
        fn get_ts_stream(&self, buf: &mut [u8]) -> io::Result<(usize, usize)> {
            if self.dead.get() {
                return Ok((0, 0));
            }
            let mut d = self.data.borrow_mut();
            let n = self.chunk.min(buf.len()).min(d.len());
            for (i, b) in d.drain(..n).enumerate() {
                buf[i] = b;
            }
            Ok((n, 0))
        }
        fn get_signal_level(&self) -> f32 {
            30.0
        }
    }

    /// 呼ぶたびに 20 ms 進む時計 (1 回の読み出し = USB 転送 1 回分くらい)。
    fn stepping_clock() -> impl Fn() -> Instant {
        let t0 = Instant::now();
        let step = Cell::new(0u64);
        move || {
            step.set(step.get() + 1);
            t0 + Duration::from_millis(20 * step.get())
        }
    }

    fn drain_all<T: TsSource>(src: &BondedSource<T>, rounds: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        for _ in 0..rounds {
            let (n, _) = src.get_ts_stream(&mut buf)?;
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    /// 搬送波を逆順の BonDriver に割り当てても、ヘッダーの順序で合成する。
    #[test]
    fn combines_carriers_given_in_any_order() {
        let mut rng = Rng(0x5eed);
        let stream = tlv_stream(&mut rng, 3_000_000);
        let raw = carriers(&stream, 3);
        let fakes: Vec<FakeCarrier> = raw
            .into_iter()
            .rev()
            .map(|d| FakeCarrier::new(d, 188 * 64))
            .collect();
        let spec = parse_path("tsmfbond:2/83,82,81|c|b|a").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect()).with_clock(stepping_clock());
        src.set_channel(0, 0).unwrap();
        assert_eq!(fakes[0].tuned.get(), Some((2, 83)));
        assert_eq!(fakes[2].tuned.get(), Some((2, 81)));
        assert_eq!(src.last_channel_locked(), Some(true));
        let out = drain_all(&src, 400).unwrap();
        assert!(out.len() > stream.len() / 3, "out={}", out.len());
        let at = stream
            .windows(64)
            .position(|w| w == &out[..64])
            .expect("output comes from the stream");
        assert_eq!(&stream[at..at + out.len()], &out[..]);
    }

    #[test]
    fn rejects_a_set_without_every_carrier() {
        let mut rng = Rng(7);
        let stream = tlv_stream(&mut rng, 600_000);
        let raw = carriers(&stream, 3);
        // 第 2 搬送波を 2 本の BonDriver で受けている (第 3 搬送波がない)。
        let fakes = [
            FakeCarrier::new(raw[0].clone(), 188 * 1024),
            FakeCarrier::new(raw[1].clone(), 188 * 1024),
            FakeCarrier::new(raw[1].clone(), 188 * 1024),
        ];
        let spec = parse_path("tsmfbond:0/1,2,3|a|b|c").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect());
        let err = src.set_channel(0, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
        assert!(err.to_string().contains("carrier 2"), "{err}");
        assert_eq!(src.last_channel_locked(), Some(false));
        assert!(src.get_ts_stream(&mut [0u8; 188]).is_err(), "not tuned");
    }

    #[test]
    fn only_channel_zero_exists() {
        let spec = parse_path("tsmfbond:0/1,2|a|b").unwrap();
        let fakes = [
            FakeCarrier::new(Vec::new(), 1),
            FakeCarrier::new(Vec::new(), 1),
        ];
        let src = BondedSource::new(spec, fakes.iter().collect());
        assert_eq!(
            src.set_channel(0, 1).unwrap_err().kind(),
            io::ErrorKind::AddrNotAvailable
        );
        assert_eq!(src.enum_tuning_space(0).as_deref(), Some("BS8K"));
        assert_eq!(src.enum_tuning_space(1), None);
        assert_eq!(src.enum_channel_name(0, 0).as_deref(), Some("BS8K"));
        assert_eq!(src.enum_channel_name(0, 1), None);
    }

    /// 1 搬送波が止まると合成も止まる。空を返し続けず、時間切れでエラーにする。
    #[test]
    fn a_dead_carrier_turns_into_an_error_instead_of_silence() {
        let mut rng = Rng(11);
        let stream = tlv_stream(&mut rng, 6_000_000);
        let raw = carriers(&stream, 3);
        let fakes: Vec<FakeCarrier> = raw
            .into_iter()
            .map(|d| FakeCarrier::new(d, 188 * 16))
            .collect();
        let spec = parse_path("tsmfbond:0/1,2,3|a|b|c").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect()).with_clock(stepping_clock());
        src.set_channel(0, 0).unwrap();
        assert!(!drain_all(&src, 100).unwrap().is_empty());
        fakes[1].dead.set(true);
        // 止まった直後は、溜まっていた分を出し切った後、空を返す。
        let _ = drain_all(&src, 5).unwrap();
        // 時間を進める代わりに、最後に出した時刻を過去にずらす。
        src.state.borrow_mut().last_output -= STALL_LIMIT;
        let mut buf = vec![0u8; 1 << 20];
        let mut tries = 0;
        let err = loop {
            tries += 1;
            assert!(tries < 1000, "never reported the dead carrier");
            match src.get_ts_stream(&mut buf) {
                Ok((n, _)) if n > 0 => src.state.borrow_mut().last_output -= STALL_LIMIT,
                Ok(_) if src.state.borrow().resync_attempted => {
                    src.state.borrow_mut().last_output -= STALL_LIMIT;
                }
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("[2]"), "{err}");
        assert!(is_bond_stalled(&err));
        assert!(!is_bond_stalled(&io::Error::new(
            io::ErrorKind::TimedOut,
            "通常の読み出しタイムアウト"
        )));
    }

    #[test]
    fn 初回出力前は三十秒待ち位相を取り直してから停止する() {
        let t0 = Instant::now();
        let now = std::rc::Rc::new(Cell::new(t0));
        let clock = now.clone();
        let fakes = [
            FakeCarrier::new(vec![0; 188 * 8], 188),
            FakeCarrier::new(Vec::new(), 188),
        ];
        let spec = parse_path("tsmfbond:0/1,2|a|b").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect()).with_clock(move || clock.get());
        {
            let mut st = src.state.borrow_mut();
            st.order = Some(vec![0, 1]);
            st.last_output = t0;
        }
        let mut buf = [0; 188];
        now.set(t0 + Duration::from_secs(19));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        assert!(!src.state.borrow().resync_attempted);
        now.set(t0 + Duration::from_secs(20));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        assert!(src.state.borrow().resync_attempted);
        now.set(t0 + Duration::from_secs(29));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        now.set(t0 + Duration::from_secs(30));
        assert!(is_bond_stalled(&src.get_ts_stream(&mut buf).unwrap_err()));
    }

    #[test]
    fn 全搬送波が無入力でも位相を取り直してから停止する() {
        for (出力済み, 取り直し秒, 終了秒) in [(false, 20, 30), (true, 10, 20)] {
            let t0 = Instant::now();
            let now = std::rc::Rc::new(Cell::new(t0));
            let clock = now.clone();
            let fakes = [
                FakeCarrier::new(Vec::new(), 188),
                FakeCarrier::new(Vec::new(), 188),
            ];
            let spec = parse_path("tsmfbond:0/1,2|a|b").unwrap();
            let src =
                BondedSource::new(spec, fakes.iter().collect()).with_clock(move || clock.get());
            {
                let mut st = src.state.borrow_mut();
                st.order = Some(vec![0, 1]);
                st.last_output = t0;
                st.has_output = 出力済み;
            }
            let mut buf = [0; 188];
            now.set(t0 + Duration::from_secs(取り直し秒 - 1));
            assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
            assert!(!src.state.borrow().resync_attempted);
            now.set(t0 + Duration::from_secs(取り直し秒));
            assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
            assert!(src.state.borrow().resync_attempted);
            now.set(t0 + Duration::from_secs(終了秒 - 1));
            assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
            now.set(t0 + Duration::from_secs(終了秒));
            let err = src.get_ts_stream(&mut buf).unwrap_err();
            assert!(is_bond_stalled(&err));
            assert!(err.to_string().contains("[1, 2]"), "{err}");
        }
    }

    #[test]
    fn 出力後の停止は二十秒待ってから終了する() {
        let t0 = Instant::now();
        let now = std::rc::Rc::new(Cell::new(t0));
        let clock = now.clone();
        let fakes = [
            FakeCarrier::new(vec![0; 188 * 8], 188),
            FakeCarrier::new(Vec::new(), 188),
        ];
        let spec = parse_path("tsmfbond:0/1,2|a|b").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect()).with_clock(move || clock.get());
        {
            let mut st = src.state.borrow_mut();
            st.order = Some(vec![0, 1]);
            st.last_output = t0;
            st.has_output = true;
        }
        let mut buf = [0; 188];
        now.set(t0 + Duration::from_secs(9));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        assert!(!src.state.borrow().resync_attempted);
        now.set(t0 + Duration::from_secs(10));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        assert!(src.state.borrow().resync_attempted);
        now.set(t0 + Duration::from_secs(19));
        assert_eq!(src.get_ts_stream(&mut buf).unwrap().0, 0);
        now.set(t0 + Duration::from_secs(20));
        assert!(is_bond_stalled(&src.get_ts_stream(&mut buf).unwrap_err()));
    }

    #[test]
    fn 出力が戻れば次の停止でも位相を取り直す() {
        let mut rng = Rng(23);
        let raw = carriers(&tlv_stream(&mut rng, 3_000_000), 3);
        let fakes: Vec<FakeCarrier> = raw
            .into_iter()
            .map(|d| FakeCarrier::new(d, 188 * 16))
            .collect();
        let spec = parse_path("tsmfbond:0/1,2,3|a|b|c").unwrap();
        let src = BondedSource::new(spec, fakes.iter().collect()).with_clock(stepping_clock());
        src.set_channel(0, 0).unwrap();
        assert!(!drain_all(&src, 100).unwrap().is_empty());
        fakes[1].dead.set(true);
        let mut buf = vec![0; 1 << 20];
        for _ in 0..1000 {
            src.state.borrow_mut().last_output -= STALL_LIMIT;
            src.get_ts_stream(&mut buf).unwrap();
            if src.state.borrow().resync_attempted {
                break;
            }
        }
        assert!(src.state.borrow().resync_attempted);
        fakes[1].dead.set(false);
        for _ in 0..1000 {
            if src.get_ts_stream(&mut buf).unwrap().0 > 0 {
                break;
            }
        }
        assert!(!src.state.borrow().resync_attempted);
        fakes[1].dead.set(true);
        for _ in 0..1000 {
            src.state.borrow_mut().last_output -= STALL_LIMIT;
            src.get_ts_stream(&mut buf).unwrap();
            if src.state.borrow().resync_attempted {
                break;
            }
        }
        assert!(src.state.borrow().resync_attempted);
    }
}
