//! `mmt_si_wrap.cpp` のレコードから ARIB STD-B10 の PSI/SI を組み立てる。

use std::collections::HashMap;

use super::mux::{Muxer, Track};
use crate::aribb24::UTF8_MARKER;
use crate::ts_analyzer::psi::crc32_mpeg2;

const KIND_SDT: i32 = 1;
const KIND_EIT: i32 = 2;
const KIND_TOT: i32 = 3;
const KIND_NIT: i32 = 4;
const KIND_MPT: i32 = 5;
const KIND_UNIT: i32 = 6;

/// PAT/PMT/SDT/NIT/TOT を出し直す間隔 (入力 TLV のバイト数)。
const PSI_INTERVAL: usize = 1024 * 1024;
const PMT_PID_BASE: u16 = 0x1000;
/// セクション全体の上限。
const MAX_SECTION: usize = 4096;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i64(&mut self) -> Option<i64> {
        let low = u64::from(self.u32()?);
        let high = u64::from(self.u32()?);
        Some((low | high << 32) as i64)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
}

struct Service {
    id: u16,
    kind: u8,
    eit_flags: u8,
    free_ca: bool,
    provider: String,
    name: String,
}

struct Sdt {
    onid: u16,
    tsid: u16,
    services: Vec<Service>,
}

struct Nit {
    network_id: u16,
    name: Vec<u8>,
    /// (tlv_stream_id, original_network_id, service_list_descriptor の本体)
    streams: Vec<(u16, u16, Vec<u8>)>,
}

#[derive(Default)]
pub struct SiSynthesizer {
    sdt: Option<Sdt>,
    nit: Option<Nit>,
    tot_ms: Option<i64>,
    continuity: HashMap<u16, u8>,
    out: Vec<u8>,
    input_since_psi: usize,
    psi_sent: bool,
    version: u8,
    muxer: Muxer,
}

impl SiSynthesizer {
    pub(super) fn force_psi(&mut self) {
        self.psi_sent = false;
    }

    pub fn sdr_video(&self) -> Option<bool> {
        self.muxer.sdr_video()
    }

    pub(super) fn record(&mut self, kind: i32, data: &[u8]) {
        let mut r = Reader(data);
        match kind {
            KIND_SDT => {
                if let Some(sdt) = parse_sdt(&mut r) {
                    let changed = self.sdt.as_ref().is_none_or(|old| {
                        old.services.len() != sdt.services.len()
                            || old
                                .services
                                .iter()
                                .zip(&sdt.services)
                                .any(|(a, b)| a.id != b.id || a.name != b.name)
                    });
                    self.sdt = Some(sdt);
                    if changed {
                        self.version = (self.version + 1) & 0x1F;
                        self.psi_sent = false;
                    }
                }
            }
            KIND_NIT => {
                if let Some(nit) = parse_nit(&mut r) {
                    if self.nit.is_none() {
                        self.psi_sent = false;
                    }
                    self.nit = Some(nit);
                }
            }
            KIND_TOT => self.tot_ms = r.i64(),
            KIND_MPT => {
                if let Some((service_id, tracks)) = parse_mpt(&mut r) {
                    if self.muxer.set_tracks(service_id, tracks) {
                        self.version = (self.version + 1) & 0x1F;
                        self.psi_sent = false;
                    }
                }
            }
            KIND_UNIT => {
                // PAT/PMT より前の映像は、受け側で使えないので捨てる。
                if self.psi_sent {
                    write_unit(&mut r, &self.muxer, &mut self.continuity, &mut self.out);
                }
            }
            KIND_EIT => {
                if let Some(section) = build_eit(&mut r) {
                    self.packetize(0x0012, &section);
                }
            }
            _ => {}
        }
    }

    /// ここまでにできた TS を取り出す。`input` は今回与えた TLV のバイト数。
    pub(super) fn take(&mut self, input: usize) -> Vec<u8> {
        self.input_since_psi += input;
        if self.sdt.is_some() && (!self.psi_sent || self.input_since_psi >= PSI_INTERVAL) {
            let events = std::mem::take(&mut self.out);
            self.emit_psi();
            self.out.extend_from_slice(&events);
            self.input_since_psi = 0;
            self.psi_sent = true;
        }
        // SDT より前の EIT は、PAT が無いと解析側で使えないので捨てる。
        if !self.psi_sent {
            self.out.clear();
        }
        std::mem::take(&mut self.out)
    }

    fn emit_psi(&mut self) {
        let Some(sdt) = self.sdt.take() else { return };
        let version = self.version;

        let mut pat = vec![0x00, 0x00, 0xE0, 0x10];
        for (i, service) in sdt.services.iter().enumerate() {
            pat.extend_from_slice(&service.id.to_be_bytes());
            pat.extend_from_slice(&(0xE000 | (PMT_PID_BASE + i as u16)).to_be_bytes());
        }
        let section = long_section(0x00, sdt.tsid, version, 0, 0, &pat);
        self.packetize(0x0000, &section);

        for (i, service) in sdt.services.iter().enumerate() {
            let body = self.muxer.pmt_body(service.id);
            let section = long_section(0x02, service.id, version, 0, 0, &body);
            self.packetize(PMT_PID_BASE + i as u16, &section);
        }

        let mut body = sdt.onid.to_be_bytes().to_vec();
        body.push(0xFF);
        for service in &sdt.services {
            let provider = text(&service.provider, 100);
            let name = text(&service.name, 150);
            let mut d = vec![service.kind, provider.len() as u8];
            d.extend_from_slice(&provider);
            d.push(name.len() as u8);
            d.extend_from_slice(&name);
            let mut descriptors = Vec::new();
            descriptor(&mut descriptors, 0x48, &d);
            body.extend_from_slice(&service.id.to_be_bytes());
            body.push(0xE0 | service.eit_flags);
            let running_free = 0x8000 | u16::from(service.free_ca) << 12;
            body.extend_from_slice(&(running_free | descriptors.len() as u16).to_be_bytes());
            body.extend_from_slice(&descriptors);
        }
        let section = long_section(0x42, sdt.tsid, version, 0, 0, &body);
        self.packetize(0x0011, &section);
        self.sdt = Some(sdt);

        if let Some(nit) = self.nit.take() {
            let mut network = Vec::new();
            let mut name = vec![UTF8_MARKER];
            name.extend_from_slice(&nit.name[..nit.name.len().min(200)]);
            descriptor(&mut network, 0x40, &name);
            let mut streams = Vec::new();
            for (tsid, onid, services) in &nit.streams {
                let mut descriptors = Vec::new();
                if !services.is_empty() && services.len() <= 255 {
                    descriptor(&mut descriptors, 0x41, services);
                }
                streams.extend_from_slice(&tsid.to_be_bytes());
                streams.extend_from_slice(&onid.to_be_bytes());
                streams.extend_from_slice(&(0xF000 | descriptors.len() as u16).to_be_bytes());
                streams.extend_from_slice(&descriptors);
            }
            let mut body = (0xF000 | network.len() as u16).to_be_bytes().to_vec();
            body.extend_from_slice(&network);
            body.extend_from_slice(&(0xF000 | streams.len() as u16).to_be_bytes());
            body.extend_from_slice(&streams);
            if body.len() + 12 <= 1024 {
                let section = long_section(0x40, nit.network_id, version, 0, 0, &body);
                self.packetize(0x0010, &section);
            }
            self.nit = Some(nit);
        }

        if let Some(ms) = self.tot_ms {
            let mut section = vec![0x73, 0x70, 0x0B];
            section.extend_from_slice(&jst_time(ms));
            section.extend_from_slice(&[0xF0, 0x00]);
            let crc = crc32_mpeg2(&section);
            section.extend_from_slice(&crc.to_be_bytes());
            self.packetize(0x0014, &section);
        }
    }

    fn packetize(&mut self, pid: u16, section: &[u8]) {
        let mut payload = Vec::with_capacity(section.len() + 1);
        payload.push(0); // pointer_field
        payload.extend_from_slice(section);
        for (i, chunk) in payload.chunks(184).enumerate() {
            let cc = self.continuity.entry(pid).or_insert(0);
            let pusi = if i == 0 { 0x40 } else { 0x00 };
            self.out
                .extend_from_slice(&[0x47, pusi | (pid >> 8) as u8, pid as u8, 0x10 | *cc]);
            *cc = (*cc + 1) & 0x0F;
            self.out.extend_from_slice(chunk);
            self.out.resize(self.out.len() + 184 - chunk.len(), 0xFF);
        }
    }
}

fn parse_mpt(r: &mut Reader) -> Option<(u16, Vec<Track>)> {
    let service_id = r.u16()?;
    let count = r.u8()?;
    let mut tracks = Vec::new();
    for _ in 0..count {
        tracks.push(Track {
            id: r.u32()?,
            video: r.u8()? != 0,
            component_tag: r.u8()?,
            surround_22_2: r.u8()? != 0,
            transfer: r.u8()?,
            pid: 0,
        });
    }
    Some((service_id, tracks))
}

fn write_unit(
    r: &mut Reader,
    muxer: &Muxer,
    continuity: &mut HashMap<u16, u8>,
    out: &mut Vec<u8>,
) -> Option<()> {
    let id = r.u32()?;
    let pts = r.i64()?;
    let dts = r.i64()?;
    let random_access = r.u8()? != 0;
    muxer.write_unit(id, pts, dts, random_access, r.bytes()?, continuity, out);
    Some(())
}

fn parse_sdt(r: &mut Reader) -> Option<Sdt> {
    let onid = r.u16()?;
    let tsid = r.u16()?;
    let count = r.u16()?;
    let mut services = Vec::new();
    for _ in 0..count {
        let id = r.u16()?;
        let kind = r.u8()?;
        let schedule = r.u8()?;
        let present_following = r.u8()?;
        let free_ca = r.u8()? != 0;
        services.push(Service {
            id,
            kind,
            eit_flags: schedule << 1 | present_following,
            free_ca,
            provider: r.str()?.to_owned(),
            name: r.str()?.to_owned(),
        });
    }
    // PMT の PID と SDT の長さに収まる数。
    services.truncate(16);
    Some(Sdt {
        onid,
        tsid,
        services,
    })
}

fn parse_nit(r: &mut Reader) -> Option<Nit> {
    let network_id = r.u16()?;
    let name = r.bytes()?.to_vec();
    let count = r.u16()?;
    let mut streams = Vec::new();
    for _ in 0..count {
        let tsid = r.u16()?;
        let onid = r.u16()?;
        streams.push((tsid, onid, r.bytes()?.to_vec()));
    }
    Some(Nit {
        network_id,
        name,
        streams,
    })
}

struct Event {
    head: [u8; 10],
    /// 落とせない記述子 (短形式、ジャンル、コンポーネント、グループ)。
    main: Vec<u8>,
    /// セクションに収まらないときに落とす拡張形式。
    extended: Vec<u8>,
    free_ca: bool,
    running: u8,
}

fn build_eit(r: &mut Reader) -> Option<Vec<u8>> {
    let table_id = map_table_id(r.u8()?)?;
    let version = r.u8()?;
    let section_number = r.u8()?;
    let last_section_number = r.u8()?;
    let service_id = r.u16()?;
    let tsid = r.u16()?;
    let onid = r.u16()?;
    let segment_last = r.u8()?;
    let last_table_id = map_table_id(r.u8()?).unwrap_or(table_id);
    let count = r.u16()?;
    let mut events = Vec::new();
    for _ in 0..count {
        events.push(parse_event(r)?);
    }

    let mut body = tsid.to_be_bytes().to_vec();
    body.extend_from_slice(&onid.to_be_bytes());
    body.push(segment_last);
    body.push(last_table_id);
    // 長いヘッダ 8 + CRC 4。
    let limit = MAX_SECTION - 12;
    let mut reserved: usize = body.len() + events.iter().map(|e| 12 + e.main.len()).sum::<usize>();
    for event in events {
        reserved -= 12 + event.main.len();
        let mut descriptors = event.main;
        if body.len() + 12 + descriptors.len() + event.extended.len() + reserved <= limit {
            descriptors.extend_from_slice(&event.extended);
        }
        if body.len() + 12 + descriptors.len() > limit {
            break;
        }
        body.extend_from_slice(&event.head);
        let flags = u16::from(event.running) << 13 | u16::from(event.free_ca) << 12;
        body.extend_from_slice(&(flags | descriptors.len() as u16).to_be_bytes());
        body.extend_from_slice(&descriptors);
    }
    Some(long_section(
        table_id,
        service_id,
        version,
        section_number,
        last_section_number,
        &body,
    ))
}

/// MH-EIT の table_id (p/f 0x8B、スケジュール 0x8C..=0x9B) を EIT のものにする。
fn map_table_id(id: u8) -> Option<u8> {
    match id {
        0x8B => Some(0x4E),
        0x8C..=0x9B => Some(0x50 + (id - 0x8C)),
        _ => None,
    }
}

fn parse_event(r: &mut Reader) -> Option<Event> {
    let event_id = r.u16()?;
    let has_start = r.u8()? != 0;
    let start = r.i64()?;
    let has_duration = r.u8()? != 0;
    let duration = r.u32()?;
    let running = r.u8()? & 0x07;
    let free_ca = r.u8()? != 0;
    let language = lang(r.str()?);
    let title = r.str()?;
    let description = r.str()?;
    let extended_text = r.str()?;

    let mut head = [0xFF; 10];
    head[..2].copy_from_slice(&event_id.to_be_bytes());
    if has_start {
        head[2..7].copy_from_slice(&jst_time(start));
    }
    if has_duration {
        head[7] = bcd(duration / 3600 % 100);
        head[8] = bcd(duration / 60 % 60);
        head[9] = bcd(duration % 60);
    }

    let mut main = Vec::new();
    let name = text(title, 96);
    let summary = text(description, 248 - name.len());
    let mut short = language.to_vec();
    short.push(name.len() as u8);
    short.extend_from_slice(&name);
    short.push(summary.len() as u8);
    short.extend_from_slice(&summary);
    descriptor(&mut main, 0x4D, &short);

    let mut items: Vec<(&str, &str)> = Vec::new();
    // 短形式に収まらない概要は、全文を項目にする。
    if !description.is_empty() && summary.len() < description.len() + 1 {
        items.push(("概要", description));
    }
    let item_count = r.u16()?;
    for _ in 0..item_count {
        let item = (r.str()?, r.str()?);
        if !item.1.is_empty() {
            items.push(item);
        }
    }
    if item_count == 0 && !extended_text.is_empty() {
        items.push(("詳細", extended_text));
    }
    let extended = extended_descriptors(&language, &items);

    let genre_count = r.u8()?;
    let mut content = Vec::new();
    for _ in 0..genre_count {
        let g = r.take(4)?;
        if content.len() < 14 {
            content.push(g[0] << 4 | (g[1] & 0x0F));
            content.push(g[2] << 4 | (g[3] & 0x0F));
        }
    }
    if !content.is_empty() {
        descriptor(&mut main, 0x54, &content);
    }

    let audio_count = r.u8()?;
    for _ in 0..audio_count {
        let fixed = r.take(5)?;
        let language = lang(r.str()?);
        let second = r.str()?;
        let comment = text(r.str()?, 64);
        // stream_content は音声 (0x02)。
        let mut d = vec![0xF2];
        d.extend_from_slice(fixed);
        d.extend_from_slice(&language);
        if fixed[4] & 0x80 != 0 {
            d.extend_from_slice(&lang(second));
        }
        d.extend_from_slice(&comment);
        descriptor(&mut main, 0xC4, &d);
    }

    let video_count = r.u8()?;
    for _ in 0..video_count {
        if let Some(d) = video_component(r.bytes()?) {
            descriptor(&mut main, 0x50, &d);
        }
    }
    let group_count = r.u8()?;
    for _ in 0..group_count {
        // MH と B10 で本体の並びは同じ。
        let group = r.bytes()?;
        if group.len() <= 255 {
            descriptor(&mut main, 0xD6, group);
        }
    }

    Some(Event {
        head,
        main,
        extended,
        free_ca,
        running,
    })
}

/// MH の映像コンポーネント記述子を component_descriptor の本体にする。
fn video_component(mh: &[u8]) -> Option<Vec<u8>> {
    if mh.len() < 8 {
        return None;
    }
    let progressive = mh[1] & 0x80 != 0;
    let aspect = mh[0] & 0x0F;
    let component_type = match mh[0] >> 4 {
        1 => 0xF0 | aspect,
        2 => 0xD0 | aspect,
        3 if progressive => 0xA0 | aspect,
        3 => aspect,
        4 => 0xC0 | aspect,
        5 if progressive => 0xE0 | aspect,
        5 => 0xB0 | aspect,
        6 => 0x90 | aspect,
        7 => 0x83,
        _ => return None,
    };
    // stream_content 0x09 は HEVC。component_tag は下位 8 ビット。
    let mut d = vec![0xF9, component_type, mh[3]];
    d.extend_from_slice(&mh[5..8]);
    let comment = std::str::from_utf8(&mh[8..]).unwrap_or("");
    d.extend_from_slice(&text(comment, 64));
    Some(d)
}

/// 拡張形式記述子。長い本文は項目名なしの続きに分ける (分割位置は文字境界でなくてよい)。
fn extended_descriptors(language: &[u8; 3], items: &[(&str, &str)]) -> Vec<u8> {
    // 本体 255 バイトから、番号 1 + 言語 3 + 項目長 1 + 本文長 1 を引いた残り。
    const ROOM: usize = 249;
    let mut bodies: Vec<Vec<u8>> = vec![Vec::new()];
    for (name, value) in items {
        let name = text(name, 64);
        let mut value_bytes = vec![UTF8_MARKER];
        value_bytes.extend_from_slice(value.as_bytes());
        let mut rest = value_bytes.as_slice();
        let mut head = name.as_slice();
        while !rest.is_empty() {
            let used = bodies.last().map_or(0, Vec::len);
            if ROOM.saturating_sub(used) < head.len() + 2 + 1 {
                if bodies.len() == 16 {
                    break;
                }
                bodies.push(Vec::new());
                continue;
            }
            let n = rest.len().min(ROOM - used - head.len() - 2);
            let body = bodies.last_mut().expect("bodies is never empty");
            body.push(head.len() as u8);
            body.extend_from_slice(head);
            body.push(n as u8);
            body.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            head = &[];
        }
    }
    let mut out = Vec::new();
    if bodies[0].is_empty() {
        return out;
    }
    let last = (bodies.len() - 1) as u8;
    for (i, items) in bodies.iter().enumerate() {
        let mut d = vec![(i as u8) << 4 | last];
        d.extend_from_slice(language);
        d.push(items.len() as u8);
        d.extend_from_slice(items);
        d.push(0);
        descriptor(&mut out, 0x4E, &d);
    }
    out
}

/// UTF-8 の目印を付け、文字境界で `max` バイト以内に切る。空文字列は空のまま。
fn text(value: &str, max: usize) -> Vec<u8> {
    if value.is_empty() || max < 2 {
        return Vec::new();
    }
    let mut end = value.len().min(max - 1);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = vec![UTF8_MARKER];
    out.extend_from_slice(&value.as_bytes()[..end]);
    out
}

fn lang(value: &str) -> [u8; 3] {
    <[u8; 3]>::try_from(value.as_bytes()).unwrap_or(*b"jpn")
}

fn descriptor(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    let n = body.len().min(255);
    out.push(tag);
    out.push(n as u8);
    out.extend_from_slice(&body[..n]);
}

fn long_section(
    table_id: u8,
    extension: u16,
    version: u8,
    number: u8,
    last: u8,
    body: &[u8],
) -> Vec<u8> {
    let length = body.len() + 9;
    let mut s = vec![table_id, 0xB0 | (length >> 8) as u8, length as u8];
    s.extend_from_slice(&extension.to_be_bytes());
    s.extend_from_slice(&[0xC1 | (version & 0x1F) << 1, number, last]);
    s.extend_from_slice(body);
    let crc = crc32_mpeg2(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    s
}

fn bcd(value: u32) -> u8 {
    ((value / 10) << 4 | (value % 10)) as u8
}

/// UNIX 時刻 (ミリ秒) を MJD + BCD の日本標準時にする。
fn jst_time(unix_ms: i64) -> [u8; 5] {
    let seconds = unix_ms.div_euclid(1000) + 9 * 3600;
    let mjd = (seconds.div_euclid(86400) + 40587) as u16;
    let day = seconds.rem_euclid(86400) as u32;
    let [a, b] = mjd.to_be_bytes();
    [a, b, bcd(day / 3600), bcd(day / 60 % 60), bcd(day % 60)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aribb24::decode_arib_string;
    use crate::ts_analyzer::TsAnalyzer;

    #[test]
    fn marked_text_is_decoded_as_utf8_and_cut_on_a_character_boundary() {
        assert_eq!(decode_arib_string(&text("番組表", 64)), "番組表");
        assert_eq!(decode_arib_string(&text("番組表", 8)), "番組");
        assert!(text("", 8).is_empty());
    }

    #[test]
    fn jst_time_uses_the_modified_julian_date() {
        // 1993-10-13 12:45:00 JST (ARIB STD-B10 の例の日付)。
        assert_eq!(jst_time(750_483_900_000), [0xC0, 0x79, 0x12, 0x45, 0x00]);
    }

    #[test]
    fn synthesized_tables_are_readable_by_the_analyzer() {
        let mut synth = SiSynthesizer {
            sdt: Some(Sdt {
                onid: 0x000B,
                tsid: 0xB0E0,
                services: vec![Service {
                    id: 0x0066,
                    kind: 1,
                    eit_flags: 3,
                    free_ca: false,
                    provider: "日本放送協会".into(),
                    name: "NHK BS8K".into(),
                }],
            }),
            nit: Some(Nit {
                network_id: 0x000B,
                name: "高度広帯域衛星デジタル放送".as_bytes().to_vec(),
                streams: vec![(0xB0E0, 0x000B, vec![0x00, 0x66, 0x01])],
            }),
            ..Default::default()
        };
        let ts = synth.take(0);
        assert_eq!(ts.len() % 188, 0);
        let mut analyzer = TsAnalyzer::new_default();
        analyzer.feed(&ts);
        let result = analyzer.result();
        assert!(analyzer.is_complete(), "{result:?}");
        let shown = format!("{result:?}");
        assert!(shown.contains("NHK BS8K"), "{shown}");
        assert!(shown.contains("高度広帯域"), "{shown}");
    }

    #[test]
    fn latest_mpt_received_while_media_is_paused_is_in_resumed_pmt() {
        // MPT records continue to reach the Rust synthesizer while the C++
        // access-unit callback is gated. A later PSI emission must use that
        // newest track set, including tracks added during the pause.
        let mut synth = SiSynthesizer {
            sdt: Some(Sdt {
                onid: 1,
                tsid: 2,
                services: vec![Service {
                    id: 0x0066,
                    kind: 1,
                    eit_flags: 0,
                    free_ca: false,
                    provider: String::new(),
                    name: "test".into(),
                }],
            }),
            ..Default::default()
        };
        // KIND_MPT record: service id, track count, video track then audio.
        let mut mpt = Vec::new();
        mpt.extend_from_slice(&0x0066u16.to_le_bytes());
        mpt.push(2);
        for (id, video, tag) in [(7u32, true, 1u8), (8u32, false, 2u8)] {
            mpt.extend_from_slice(&id.to_le_bytes());
            mpt.extend_from_slice(&[u8::from(video), tag, 0, if video { 5 } else { 0 }]);
        }
        synth.record(KIND_MPT, &mpt);

        let ts = synth.take(1);
        let mut analyzer = TsAnalyzer::new_default();
        analyzer.feed(&ts);
        let pmt = analyzer.result().pmts.get(&0x0066).expect("PMT");
        assert_eq!(pmt.streams.len(), 2);
    }
}
