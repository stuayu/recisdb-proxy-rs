//! libaribtlv が取り出した HEVC (Annex B) と AAC (LOAS) を MPEG-2 TS の PES に詰める。
//! 再符号化はしない。

use std::collections::HashMap;

const ES_PID_BASE: u16 = 0x0100;
/// 時刻の先頭を 1 秒にする (PCR が DTS より前に来られるように)。
const TIME_OFFSET: i64 = 90_000;
/// PCR は DTS より 0.5 秒前。
const PCR_LEAD: i64 = 45_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Track {
    pub id: u32,
    pub video: bool,
    pub component_tag: u8,
    /// 22.2ch。多くのデコーダーが扱えない。
    pub surround_22_2: bool,
    /// 映像の伝達特性 (MH-映像コンポーネント記述子)。1〜3 は SDR、5 は HLG。0 は不明。
    pub transfer: u8,
    pub pid: u16,
}

#[derive(Default)]
pub(super) struct Muxer {
    /// サービスごとのトラック。
    services: HashMap<u16, Vec<Track>>,
    pids: HashMap<u32, u16>,
}

impl Muxer {
    /// MPT の内容を反映する。変わったら `true`。
    pub fn set_tracks(&mut self, service_id: u16, mut tracks: Vec<Track>) -> bool {
        // 他の音声があるなら 22.2ch は出さない (再生側が先頭の音声しか選ばないと無音になる)。
        if tracks.iter().any(|t| !t.video && !t.surround_22_2) {
            tracks.retain(|t| !t.surround_22_2);
        }
        for track in &mut tracks {
            let next = ES_PID_BASE + self.pids.len() as u16;
            track.pid = *self.pids.entry(track.id).or_insert(next);
        }
        tracks.sort_by_key(|t| (!t.video, t.component_tag));
        if self.services.get(&service_id) == Some(&tracks) {
            return false;
        }
        self.services.insert(service_id, tracks);
        true
    }

    /// MPT が映像を SDR と示しているか。不明は `false` (4K/8K の放送は HLG)。
    pub fn sdr_video(&self) -> bool {
        let mut videos = self
            .services
            .values()
            .flatten()
            .filter(|t| t.video)
            .peekable();
        videos.peek().is_some() && videos.all(|t| (1..=3).contains(&t.transfer))
    }

    /// PMT の本体 (PCR_PID から)。
    pub fn pmt_body(&self, service_id: u16) -> Vec<u8> {
        let tracks = self
            .services
            .get(&service_id)
            .map_or(&[][..], Vec::as_slice);
        let pcr = tracks.iter().find(|t| t.video).map_or(0x1FFF, |t| t.pid);
        let mut body = (0xE000 | pcr).to_be_bytes().to_vec();
        body.extend_from_slice(&[0xF0, 0x00]);
        for t in tracks {
            // 0x24 = HEVC、0x11 = AAC (LATM)。
            body.push(if t.video { 0x24 } else { 0x11 });
            body.extend_from_slice(&(0xE000 | t.pid).to_be_bytes());
            // stream_identifier_descriptor
            body.extend_from_slice(&[0xF0, 0x03, 0x52, 0x01, t.component_tag]);
        }
        body
    }

    /// 1 アクセスユニットを TS にして `out` に足す。`pts` `dts` は 90kHz。
    #[allow(clippy::too_many_arguments)]
    pub fn write_unit(
        &self,
        track_id: u32,
        pts: i64,
        dts: i64,
        random_access: bool,
        data: &[u8],
        continuity: &mut HashMap<u16, u8>,
        out: &mut Vec<u8>,
    ) {
        let Some(track) = self.services.values().flatten().find(|t| t.id == track_id) else {
            return;
        };
        let pts = pts + TIME_OFFSET;
        let dts = dts + TIME_OFFSET;
        let mut pes = vec![0, 0, 1, if track.video { 0xE0 } else { 0xC0 }, 0, 0, 0x80];
        let header_len: u8 = if pts == dts { 5 } else { 10 };
        pes.push(if pts == dts { 0x80 } else { 0xC0 });
        pes.push(header_len);
        if pts == dts {
            pes.extend_from_slice(&timestamp(0x2, pts));
        } else {
            pes.extend_from_slice(&timestamp(0x3, pts));
            pes.extend_from_slice(&timestamp(0x1, dts));
        }
        // 映像の長さは 0 (不定) でよい。
        if !track.video {
            let length = (3 + usize::from(header_len) + data.len()).min(0xFFFF) as u16;
            pes[4..6].copy_from_slice(&length.to_be_bytes());
        }
        pes.extend_from_slice(data);

        let mut rest = pes.as_slice();
        let mut first = true;
        while !rest.is_empty() {
            // adaptation_field の中身 (長さのバイトは含まない)。
            let mut adaptation = Vec::new();
            if first && track.video {
                adaptation.push(0x10 | if random_access { 0x40 } else { 0 });
                let base = (dts - PCR_LEAD).max(0) as u64 & 0x1_FFFF_FFFF;
                adaptation.extend_from_slice(&[
                    (base >> 25) as u8,
                    (base >> 17) as u8,
                    (base >> 9) as u8,
                    (base >> 1) as u8,
                    ((base as u8 & 1) << 7) | 0x7E,
                    0,
                ]);
            }
            let mut field = if adaptation.is_empty() {
                0
            } else {
                adaptation.len() + 1
            };
            // 余りは adaptation_field の詰め物にする。
            if rest.len() < 184 - field {
                let needed = 184 - rest.len();
                if field == 0 && needed > 1 {
                    adaptation.push(0x00);
                }
                field = needed;
                adaptation.resize(needed - 1, 0xFF);
            }
            let cc = continuity.entry(track.pid).or_insert(0);
            out.extend_from_slice(&[
                0x47,
                if first { 0x40 } else { 0 } | (track.pid >> 8) as u8,
                track.pid as u8,
                if field == 0 { 0x10 } else { 0x30 } | *cc,
            ]);
            *cc = (*cc + 1) & 0x0F;
            if field > 0 {
                out.push((field - 1) as u8);
                out.extend_from_slice(&adaptation);
            }
            let n = 184 - field;
            out.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            first = false;
        }
    }
}

fn timestamp(prefix: u8, value: i64) -> [u8; 5] {
    let v = value as u64 & 0x1_FFFF_FFFF;
    [
        prefix << 4 | ((v >> 29) as u8 & 0x0E) | 1,
        (v >> 22) as u8,
        ((v >> 14) as u8 & 0xFE) | 1,
        (v >> 7) as u8,
        ((v << 1) as u8) | 1,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: u32, video: bool, surround_22_2: bool) -> Track {
        Track {
            id,
            video,
            component_tag: id as u8,
            surround_22_2,
            transfer: 0,
            pid: 0,
        }
    }

    #[test]
    fn units_of_any_length_become_whole_packets_with_their_payload_intact() {
        let mut muxer = Muxer::default();
        muxer.set_tracks(1, vec![track(7, true, false)]);
        for length in [1usize, 150, 160, 161, 162, 163, 164, 165, 184, 1000] {
            let data: Vec<u8> = (0..length).map(|i| i as u8).collect();
            let (mut continuity, mut out) = (HashMap::new(), Vec::new());
            muxer.write_unit(7, 3000, 0, true, &data, &mut continuity, &mut out);
            assert_eq!(out.len() % 188, 0, "{length}");
            let mut payload = Vec::new();
            for packet in out.chunks(188) {
                assert_eq!(packet[0], 0x47);
                let start = if packet[3] & 0x20 != 0 {
                    5 + usize::from(packet[4])
                } else {
                    4
                };
                payload.extend_from_slice(&packet[start..]);
            }
            assert!(payload.ends_with(&data), "{length}");
            // PES ヘッダ 9 バイト + PTS と DTS。
            assert_eq!(payload.len(), 19 + length);
        }
    }

    #[test]
    fn the_22_2_track_is_left_out_when_another_audio_exists() {
        let mut muxer = Muxer::default();
        muxer.set_tracks(1, vec![track(1, false, true), track(2, false, false)]);
        assert_eq!(muxer.pmt_body(1).len(), 4 + 8);
        muxer.set_tracks(2, vec![track(3, false, true)]);
        assert_eq!(muxer.pmt_body(2).len(), 4 + 8);
    }
}
