//! MMT/TLV 境界合わせ (純粋関数)。
//!
//! 生 TLV のストリームを、先頭がパケット境界に乗るようにそろえる。
//! 同期点は「`0x7F` + 有効なパケット型」が長さどおりの間隔で
//! [`SYNC_CHAIN`] 個続く位置とする。2 個だけだと、パケットの中身に偶然
//! 現れる `7F 02 ..` の並びで偽の同期を取りやすい (EDCB で TS を TLV と
//! 誤判定した不具合と同じ種類の誤り)。パケットの中身は検査しない
//! (EPGStation 側で行う)。
//!
//! この判定は「TLV と分かっているストリーム」の境界合わせだけに使う。
//! TS か TLV かの判別には使わない (それは選局時の設定で決まる)。

use bytes::Bytes;

/// TLV パケットの同期バイト。
pub const TLV_SYNC: u8 = 0x7F;

/// 同期とみなすのに必要な、連続して並ぶパケットヘッダの数。
const SYNC_CHAIN: usize = 3;

/// carry がこのサイズを超えたら、同期点を探せない前半を捨てる。
const CARRY_LIMIT: usize = 256 * 1024;

/// 判定に必要な末尾: 最大長パケット (ヘッダ 4 + 65535) が `SYNC_CHAIN - 1` 個と、
/// 最後のヘッダ 2 バイト。
const KEEP_TAIL: usize = 65539 * (SYNC_CHAIN - 1) + 2;

/// TLV パケット型として有効な値か (0x01|0x02|0x03|0xFE|0xFF)。
pub fn is_tlv_packet_type(t: u8) -> bool {
    matches!(t, 0x01 | 0x02 | 0x03 | 0xFE | 0xFF)
}

/// 同期点を探した結果。
enum Scan {
    /// 同期点が見つかった位置。
    Found(usize),
    /// 判定に必要なバイトがまだ届いていない。この位置から先を残す。
    Undecided(usize),
    /// 同期点がなく、判定保留もない。全部捨ててよい。
    NotFound,
}

/// `i` から始まるヘッダの連鎖を調べる。`Some(true)` = 同期、`Some(false)` = 偽、
/// `None` = バイト不足で未決。
fn chain_at(buf: &[u8], i: usize) -> Option<bool> {
    let n = buf.len();
    let mut pos = i;
    for k in 0..SYNC_CHAIN {
        if pos + 1 >= n {
            return None;
        }
        if buf[pos] != TLV_SYNC || !is_tlv_packet_type(buf[pos + 1]) {
            return Some(false);
        }
        if k + 1 == SYNC_CHAIN {
            break;
        }
        if pos + 4 > n {
            return None;
        }
        let len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4 + len;
    }
    Some(true)
}

fn scan_sync(buf: &[u8]) -> Scan {
    for i in 0..buf.len() {
        if buf[i] != TLV_SYNC {
            continue;
        }
        match chain_at(buf, i) {
            Some(true) => return Scan::Found(i),
            Some(false) => continue,
            None => return Scan::Undecided(i),
        }
    }
    Scan::NotFound
}

/// 生 TLV の先頭をパケット境界にそろえる状態機械。
pub struct TlvAligner {
    carry: Vec<u8>,
    synced: bool,
}

impl TlvAligner {
    pub fn new() -> Self {
        Self {
            carry: Vec::new(),
            synced: false,
        }
    }

    /// 未同期なら同期点を探し、そこから後ろを返す。同期後は入力をそのまま返す。
    /// まだ判定できなければ空の Vec を返す。
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.push_into(chunk, &mut out);
        out
    }

    /// [`Self::push`] の出力を呼び出し側のバッファへ直接追加する。
    /// `TlvPacketizer` が同期済みの各チャンクごとに一時 Vec を作らずに済む。
    fn push_into(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        if self.synced {
            out.extend_from_slice(chunk);
            return;
        }
        self.carry.extend_from_slice(chunk);
        match scan_sync(&self.carry) {
            Scan::Found(i) => {
                self.synced = true;
                out.extend_from_slice(&self.carry[i..]);
                self.carry.clear();
            }
            Scan::Undecided(i) => {
                self.carry.drain(..i);
                if self.carry.len() > CARRY_LIMIT {
                    let cut = self.carry.len() - KEEP_TAIL;
                    self.carry.drain(..cut);
                }
            }
            Scan::NotFound => {
                self.carry.clear();
            }
        }
    }

    /// [`Self::push`] の `Bytes` 版。同期後は受け取った塊をコピーせずに返す。
    pub fn push_bytes(&mut self, chunk: Bytes) -> Bytes {
        if self.synced {
            return chunk;
        }
        Bytes::from(self.push(&chunk))
    }

    /// Lagged の後に呼ぶ。carry を捨てて未同期に戻す。捨てたバイト数を返す。
    pub fn reset(&mut self) -> usize {
        let dropped = self.carry.len();
        self.carry.clear();
        self.synced = false;
        dropped
    }
}

impl Default for TlvAligner {
    fn default() -> Self {
        Self::new()
    }
}

/// 生 TLV を「完全な TLV パケットだけの塊」に切り出す。ノード間中継用。
///
/// ノード間のフレームはパケット境界で切っておく。こうすると、VIEW の中継で
/// フレームが抜けても (DISCONTINUITY)、受け側のバイト列はパケット境界で
/// つながり、途中から読めなくなることがない。
pub struct TlvPacketizer {
    aligner: TlvAligner,
    carry: Vec<u8>,
    resynced: bool,
}

impl TlvPacketizer {
    pub fn new() -> Self {
        Self {
            aligner: TlvAligner::new(),
            carry: Vec::new(),
            resynced: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.aligner.push_into(chunk, &mut self.carry);
    }

    /// 先頭から完全なパケットだけを、合計 `max` バイトまで切り出す。
    /// 1 パケットも完成していなければ `None`。同期が外れていたら探し直す。
    pub fn take(&mut self, max: usize) -> Option<Vec<u8>> {
        loop {
            let mut pos = 0usize;
            let mut lost_sync = false;
            while pos + 4 <= self.carry.len() {
                if self.carry[pos] != TLV_SYNC || !is_tlv_packet_type(self.carry[pos + 1]) {
                    lost_sync = true;
                    break;
                }
                let len = u16::from_be_bytes([self.carry[pos + 2], self.carry[pos + 3]]) as usize;
                let end = pos + 4 + len;
                if end > self.carry.len() || (end > max && pos > 0) {
                    break;
                }
                pos = end;
            }
            if pos > 0 {
                return Some(self.carry.drain(..pos).collect());
            }
            if !lost_sync {
                return None;
            }
            // 先頭がパケットの頭でない: 1 バイト進めて同期を探し直す。
            let rest = std::mem::take(&mut self.carry);
            self.aligner.reset();
            self.resynced = true;
            self.push(&rest[1..]);
        }
    }

    /// Lagged の後に呼ぶ。未完成のパケットを捨てて未同期に戻す。
    pub fn reset(&mut self) {
        self.carry.clear();
        self.aligner.reset();
    }

    /// 前回呼んでから、ストリームの途中で同期を探し直したか。
    pub fn take_resynced(&mut self) -> bool {
        std::mem::take(&mut self.resynced)
    }
}

impl Default for TlvPacketizer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 長さ `payload` のダミーパケットを作る (ヘッダ 4 バイト + ペイロード)。
    fn packet(ptype: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![TLV_SYNC, ptype];
        v.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn stream(packets: &[Vec<u8>]) -> Vec<u8> {
        packets.concat()
    }

    fn feed(aligner: &mut TlvAligner, data: &[u8]) -> Vec<u8> {
        aligner.push(data)
    }

    #[test]
    fn drops_leading_garbage() {
        let p1 = packet(0x02, &[1, 2, 3]);
        let p2 = packet(0x02, &[4, 5]);
        let p3 = packet(0x02, &[6]);
        let mut input = vec![0x00, 0x11, 0x22, 0x7F, 0x55]; // 偽の同期 (型が不正)
        input.extend(stream(&[p1.clone(), p2.clone(), p3.clone()]));

        let mut a = TlvAligner::new();
        let out = feed(&mut a, &input);
        assert_eq!(out, stream(&[p1, p2, p3]));
    }

    #[test]
    fn byte_by_byte_gives_the_same_result() {
        let p1 = packet(0x01, &[9; 10]);
        let p2 = packet(0x02, &[8; 3]);
        let p3 = packet(0xFE, &[]);
        let p4 = packet(0xFF, &[7; 20]);
        let mut input = vec![0x00, 0x7F, 0x55, 0x00]; // 型が不正な 0x7F を含むゴミ
        input.extend(stream(&[p1.clone(), p2.clone(), p3.clone(), p4.clone()]));
        let expected = stream(&[p1, p2, p3, p4]);

        let mut whole = TlvAligner::new();
        let whole_out = feed(&mut whole, &input);
        assert_eq!(whole_out, expected);

        let mut split = TlvAligner::new();
        let mut split_out = Vec::new();
        for b in &input {
            split_out.extend(split.push(std::slice::from_ref(b)));
        }
        assert_eq!(split_out, expected);
    }

    #[test]
    fn zero_length_packet_is_accepted_as_sync() {
        // 7F FF 00 00 は長さ 0 の NULL 相当パケット。
        let zero = vec![0x7F, 0xFF, 0x00, 0x00];
        let p = packet(0x02, &[1, 2]);
        let mut input = vec![0xAA]; // 先頭のゴミ
        input.extend(stream(&[zero.clone(), p.clone(), zero.clone()]));

        let mut a = TlvAligner::new();
        let out = feed(&mut a, &input);
        assert_eq!(out, stream(&[zero, p, vec![0x7F, 0xFF, 0x00, 0x00]]));
    }

    #[test]
    fn false_sync_is_skipped_when_the_next_position_is_not_sync() {
        // 0x7F と有効な型が並んでいても、長さ分先の位置が 0x7F でなければ偽。
        // 偽の候補: 7F 02 00 01 AA BB ... (j = 4+1 = 5 で BB は 0x7F ではない)
        let fake = vec![0x7F, 0x02, 0x00, 0x01, 0xAA, 0xBB];
        let p = packet(0x03, &[5, 5, 5]);
        let mut input = fake.clone();
        input.extend(p.clone());
        input.extend(packet(0x03, &[6]));
        input.extend(packet(0x03, &[7]));

        let mut a = TlvAligner::new();
        let out = feed(&mut a, &input);
        // 偽を読み飛ばし、本物の p から出る。
        assert_eq!(&out[..p.len()], &p[..]);
        assert_eq!(out.len(), input.len() - fake.len());
    }

    /// 回帰: パケットの中身に偶然「`7F 02` + 長さ」が 2 個つながって現れても、
    /// そこで同期を取らない (EDCB で見つかった、ペイロード中の 0x7F+種別で
    /// 誤判定して処理が止まる不具合と同じ種類)。
    #[test]
    fn a_two_header_coincidence_in_garbage_is_not_taken_as_sync() {
        // 偽の連鎖: 7F 02 00 02 xx xx | 7F 01 00 03 xx xx xx | (次は 0x7F ではない)
        let fake = vec![
            0x7F, 0x02, 0x00, 0x02, 0x11, 0x22, 0x7F, 0x01, 0x00, 0x03, 0x33, 0x44, 0x55, 0x00,
            0x66,
        ];
        let p1 = packet(0x02, &[1; 7]);
        let p2 = packet(0x03, &[2; 3]);
        let p3 = packet(0xFF, &[]);
        let real = stream(&[p1, p2, p3]);
        let mut input = fake.clone();
        input.extend_from_slice(&real);

        let mut a = TlvAligner::new();
        assert_eq!(feed(&mut a, &input), real);

        // 1 バイトずつ流しても同じ。
        let mut split = TlvAligner::new();
        let mut out = Vec::new();
        for b in &input {
            out.extend(split.push(std::slice::from_ref(b)));
        }
        assert_eq!(out, real);
    }

    #[test]
    fn push_bytes_is_zero_copy_once_synced() {
        let mut a = TlvAligner::new();
        let first = stream(&[packet(0x02, &[1]), packet(0x02, &[2]), packet(0x02, &[3])]);
        assert_eq!(a.push_bytes(Bytes::from(first.clone())), first);
        let next = Bytes::from(packet(0x02, &[4; 32]));
        let out = a.push_bytes(next.clone());
        assert_eq!(out.as_ptr(), next.as_ptr(), "同期後はコピーしない");
    }

    #[test]
    fn stays_empty_until_the_sync_is_decidable() {
        // 同期点候補はあるが、次のパケット先頭がまだ届いていない。
        let p1 = packet(0x02, &[1, 2, 3]);
        let p2 = packet(0x02, &[4]);
        let p3 = packet(0x02, &[5]);
        let mut a = TlvAligner::new();
        let out = feed(&mut a, &p1[..p1.len()]);
        assert!(out.is_empty(), "p2 の先頭が来るまで判定しない");
        let out = feed(&mut a, &p2);
        assert!(out.is_empty(), "連鎖が SYNC_CHAIN 個そろうまで判定しない");
        let out = feed(&mut a, &p3);
        assert_eq!(out, stream(&[p1, p2, p3]));
    }

    #[test]
    fn reset_then_resyncs_on_the_next_packet() {
        let p1 = packet(0x02, &[1, 2, 3]);
        let p2 = packet(0x02, &[4, 5]);
        let p3 = packet(0x02, &[6]);

        // 未同期のまま、判定できない断片 (p1 の先頭 3 バイト) を carry に残す。
        let mut a = TlvAligner::new();
        assert!(feed(&mut a, &p1[..3]).is_empty());

        // Lagged: carry を捨てて未同期に戻す。捨てたバイト数が返る。
        assert_eq!(a.reset(), 3);

        // 先頭が中途半端な断片の後ろから、次のパケットで再同期する。
        let mut resumed = vec![0x33, 0x44];
        resumed.extend(stream(&[p2.clone(), p3.clone(), p2.clone()]));
        let out = feed(&mut a, &resumed);
        assert_eq!(out, stream(&[p2.clone(), p3, p2]));

        // 同期後は reset を挟むまで入力をそのまま返す。
        assert_eq!(feed(&mut a, &p1), p1);
    }

    #[test]
    fn carry_is_capped_and_keeps_only_the_tail() {
        // 同期点がない大量のデータ (0x7F だけで型が不正) を流しても上限を超えない。
        let mut a = TlvAligner::new();
        let junk = vec![0x7Fu8; 4096];
        for _ in 0..(CARRY_LIMIT / 4096 + 4) {
            assert!(feed(&mut a, &junk).is_empty());
        }
        assert!(
            a.carry.len() <= CARRY_LIMIT,
            "carry {} bytes",
            a.carry.len()
        );

        // 上限を超えた後でも、末尾に来た正しいパケットから同期する。
        let p = packet(0x02, &[1, 2, 3, 4]);
        let p_next = packet(0x02, &[9]);
        let out = feed(
            &mut a,
            &stream(&[p.clone(), p_next.clone(), p_next.clone()]),
        );
        assert_eq!(out, stream(&[p, p_next.clone(), p_next]));
    }

    #[test]
    fn packetizer_emits_only_whole_packets() {
        let p1 = packet(0x02, &[1; 10]);
        let p2 = packet(0x02, &[2; 20]);
        let p3 = packet(0x02, &[3; 5]);
        let all = stream(&[p1.clone(), p2.clone(), p3.clone()]);
        let mut pk = TlvPacketizer::new();
        let mut input = vec![0x00, 0x01];
        input.extend_from_slice(&all[..all.len() - 2]);
        pk.push(&input);
        // p3 は末尾が欠けているので p1+p2 だけが出る。
        assert_eq!(pk.take(1 << 20).unwrap(), stream(&[p1, p2]));
        assert!(pk.take(1 << 20).is_none());
        pk.push(&all[all.len() - 2..]);
        let p9 = packet(0x02, &[9]);
        pk.push(&p9);
        assert_eq!(pk.take(1 << 20).unwrap(), stream(&[p3, p9]));
        assert!(!pk.take_resynced());
    }

    #[test]
    fn packetizer_respects_the_size_cap_but_always_moves_forward() {
        let p1 = packet(0x02, &[1; 100]);
        let p2 = packet(0x02, &[2; 100]);
        let mut pk = TlvPacketizer::new();
        pk.push(&stream(&[p1.clone(), p2.clone(), packet(0x02, &[])]));
        // 上限が 1 パケットより小さくても、先頭の 1 パケットは出す。
        assert_eq!(pk.take(10).unwrap(), p1);
        assert_eq!(pk.take(p2.len()).unwrap(), p2);
    }

    #[test]
    fn packetizer_resyncs_after_corruption() {
        let p1 = packet(0x02, &[1; 4]);
        let p2 = packet(0x02, &[2; 4]);
        let p3 = packet(0x02, &[3; 4]);
        let mut pk = TlvPacketizer::new();
        let zero = packet(0x02, &[]);
        pk.push(&stream(&[p1.clone(), zero.clone(), zero.clone()]));
        assert_eq!(
            pk.take(1 << 20).unwrap(),
            stream(&[p1, zero.clone(), zero.clone()])
        );
        // 同期後に壊れたバイトが入る。
        pk.push(&[0xAA, 0xBB, 0xCC]);
        pk.push(&stream(&[p2.clone(), p3.clone(), zero.clone()]));
        let out = pk.take(1 << 20).unwrap();
        assert!(pk.take_resynced());
        // ゴミを飛ばし、p2 から続く。
        assert_eq!(out, stream(&[p2, p3, zero]));
    }
}
