//! MMT/TLV (ARIB STD-B60) を読み、MPEG-2 TS に組み直す。
//!
//! 番組情報 (MMT-SI) はスキャンと番組表が TS と同じ経路で読めるようにする。
//! `with_media` なら HEVC と AAC もそのまま PES に詰めるので、TS しか扱えない
//! クライアントとプレビューのエンコーダーが使える。
//! 解析は同梱の libaribtlv (`vendor/aribtlv`、MIT) が行う。

mod mux;
mod synth;

use std::ffi::c_void;

pub use synth::SiSynthesizer;

type Callback = unsafe extern "C" fn(*mut c_void, i32, *const u8, usize);

extern "C" {
    fn mmtsi_new(callback: Callback, opaque: *mut c_void) -> *mut c_void;
    fn mmtsi_push(parser: *mut c_void, data: *const u8, size: usize) -> i32;
    fn mmtsi_enable_media(parser: *mut c_void);
    fn mmtsi_set_media_enabled(parser: *mut c_void, enabled: bool);
    fn mmtsi_free(parser: *mut c_void);
}

unsafe extern "C" fn on_record(opaque: *mut c_void, kind: i32, data: *const u8, size: usize) {
    // `opaque` は `MmtSi` が所有する Box で、呼び出しは `mmtsi_push` の中だけ。
    let synth = &mut *(opaque as *mut SiSynthesizer);
    let record = std::slice::from_raw_parts(data, size);
    // C++ のフレームを越えて巻き戻さない。
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| synth.record(kind, record)));
}

/// TLV を入力して番組情報の TS を出力する。
pub struct MmtSi {
    parser: *mut c_void,
    synth: *mut SiSynthesizer,
    media_supported: bool,
    media_enabled: bool,
}

// 内部の状態はこの構造体だけが持ち、`&mut self` でしか触らない。
unsafe impl Send for MmtSi {}

impl MmtSi {
    pub fn new() -> std::io::Result<Self> {
        let synth = Box::into_raw(Box::new(SiSynthesizer::default()));
        let parser = unsafe { mmtsi_new(on_record, synth.cast()) };
        if parser.is_null() {
            unsafe { drop(Box::from_raw(synth)) };
            return Err(std::io::Error::other("MMT-SI parser could not be created"));
        }
        Ok(Self {
            parser,
            synth,
            media_supported: false,
            media_enabled: false,
        })
    }

    /// 放送が映像を SDR と示しているか。まだ分からなければ `None`。
    pub fn sdr_video(&self) -> Option<bool> {
        // SAFETY: `synth` は `&self` の間は書き換わらない。
        unsafe { &*self.synth }.sdr_video()
    }

    /// 映像と音声も TS に詰める (再符号化はしない)。TLV は復号済みであること。
    pub fn with_media() -> std::io::Result<Self> {
        let mut this = Self::new()?;
        unsafe { mmtsi_enable_media(this.parser) };
        this.media_supported = true;
        this.media_enabled = true;
        Ok(this)
    }

    /// Enable or pause media access-unit delivery while continuing MMT-SI
    /// collection. Re-enabling requests fresh PAT/PMT before media is used.
    pub fn set_media_enabled(&mut self, enabled: bool) {
        if !self.media_supported || self.media_enabled == enabled {
            return;
        }
        unsafe { mmtsi_set_media_enabled(self.parser, enabled) };
        self.media_enabled = enabled;
        if enabled {
            unsafe { &mut *self.synth }.force_psi();
        }
    }

    /// TLV のバイト列 (区切り位置は任意) を与え、できた TS を返す。
    pub fn push(&mut self, tlv: &[u8]) -> std::io::Result<Vec<u8>> {
        if unsafe { mmtsi_push(self.parser, tlv.as_ptr(), tlv.len()) } != 0 {
            return Err(std::io::Error::other("MMT-SI parser failed"));
        }
        let synth = unsafe { &mut *self.synth };
        Ok(synth.take(tlv.len()))
    }
}

impl Drop for MmtSi {
    fn drop(&mut self) {
        unsafe {
            mmtsi_free(self.parser);
            drop(Box::from_raw(self.synth));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts_analyzer::{EitTable, PsiSection, SectionCollector, TsAnalyzer};
    use std::io::Read;

    #[test]
    fn media_mux_can_pause_and_resume_while_si_parser_stays_alive() {
        let mut mmt = MmtSi::with_media().expect("MMT parser");
        mmt.set_media_enabled(false);
        mmt.set_media_enabled(true);
        mmt.set_media_enabled(true);
    }

    /// 録画した TLV で確かめる:
    /// `MMT_SI_SAMPLE=<file> cargo test -p recisdb-proxy --lib mmt_si::tests -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a recorded MMT/TLV file"]
    fn recorded_tlv_yields_services_and_events() {
        let path = std::env::var("MMT_SI_SAMPLE").expect("MMT_SI_SAMPLE");
        let mut file = std::fs::File::open(path).expect("sample");
        let mut mmt = if std::env::var_os("MMT_SI_MEDIA").is_some() {
            MmtSi::with_media()
        } else {
            MmtSi::new()
        }
        .expect("parser");
        let mut analyzer = TsAnalyzer::new_default();
        let mut ts = Vec::new();
        let mut buffer = vec![0u8; 188 * 1024];
        loop {
            let n = file.read(&mut buffer).expect("read");
            if n == 0 {
                break;
            }
            let out = mmt.push(&buffer[..n]).expect("push");
            analyzer.feed(&out);
            ts.extend_from_slice(&out);
        }
        println!("sdr_video {:?}", mmt.sdr_video());
        println!("ts bytes {}, complete {}", ts.len(), analyzer.is_complete());
        println!("{:#?}", analyzer.result());
        std::fs::write(std::env::temp_dir().join("mmt_si_out.ts"), &ts).expect("write");
        println!("network {:?}", analyzer.result().network_name);
        let mut collector = SectionCollector::new();
        let (mut tables, mut events) = (0, 0);
        let mut seen = std::collections::HashSet::new();
        for packet in ts.chunks(188) {
            let pid = u16::from_be_bytes([packet[1] & 0x1F, packet[2]]);
            if pid != 0x12 {
                continue;
            }
            for section in collector.add_data(&packet[4..], packet[3] & 0x0F, packet[1] & 0x40 != 0) {
                let section = PsiSection::parse(&section).expect("psi");
                let eit = EitTable::parse(&section).expect("eit");
                tables += 1;
                for event in &eit.events {
                    if seen.insert((eit.service_id, event.event_id)) {
                        events += 1;
                        if events <= 3 {
                            println!("{event:#?}");
                        }
                    }
                }
            }
        }
        println!("eit sections {tables}, events {events}");
        assert!(!ts.is_empty());
    }
}
