//! ブラウザープレビューの ffmpeg 引数を、復号・縮小・色変換・符号化まで
//! GPU で行う形に組み直す (Intel QSV / NVIDIA)。
//!
//! 対象は自動生成した引数だけで、管理者が書いた引数は変えない。4K/8K の HLG は
//! SDR (BT.709) にしないと色が薄く見えるため、OpenCL の `tonemap_opencl` を通す。

use std::sync::Mutex;

const TONEMAP: &str = "tonemap_opencl=tonemap=hable:desat=0:t=bt709:m=bt709:p=bt709:format=nv12";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gpu {
    Qsv,
    Nvenc,
}

impl Gpu {
    fn encoder(self) -> &'static str {
        match self {
            Gpu::Qsv => "h264_qsv",
            Gpu::Nvenc => "h264_nvenc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// MPEG-2 などのインターレース放送。
    Interlaced,
    /// 4K の SDR (HEVC)。
    Hevc,
    /// 4K/8K の HLG (HEVC)。
    HevcHlg,
}

/// 組み直しの対象になる引数から、今のエンコーダー名と `-vf` を読む。
fn inspect(args: &[String]) -> Option<(&str, &str)> {
    let value = |flag: &str| {
        args.iter()
            .rposition(|a| a == flag)
            .and_then(|i| args.get(i + 1))
    };
    Some((value("-c:v")?.as_str(), value("-vf")?.as_str()))
}

/// `scale=W:H` を読む。4K は色変換の速度に合わせて 720p までにする。
fn output_size(filter: &str) -> (u32, u32) {
    filter
        .split(',')
        .find_map(|f| {
            let mut parts = f.strip_prefix("scale=")?.split(':');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .unwrap_or((1280, 720))
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split_whitespace().map(str::to_owned)
}

/// `args` を GPU だけで処理する形にする。`-i` と `-vf` が無ければ何もしない。
pub fn rewrite(args: &mut Vec<String>, gpu: Gpu, source: Source, windows: bool) -> bool {
    let Some((_, filter)) = inspect(args) else {
        return false;
    };
    let (mut width, mut height) = output_size(filter);
    if source != Source::Interlaced && height > 720 {
        (width, height) = (1280, 720);
    }

    // ソフトウェア処理と、前の GPU 指定を外す。
    const DROP: [&str; 9] = [
        "-hwaccel",
        "-hwaccel_device",
        "-hwaccel_output_format",
        "-init_hw_device",
        "-filter_hw_device",
        "-vaapi_device",
        "-skip_loop_filter:v",
        "-skip_frame:v",
        "-pix_fmt",
    ];
    let Some(input) = args.iter().position(|a| a == "-i") else {
        return false;
    };
    let mut kept = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let decoder = i < input && args[i] == "-c:v";
        if decoder || DROP.contains(&args[i].as_str()) {
            i += 2;
            continue;
        }
        kept.push(args[i].clone());
        i += 1;
    }

    const TONEMAP: &str =
        "tonemap_opencl=tonemap=hable:desat=0:t=bt709:m=bt709:p=bt709:format=nv12";
    let hlg = source == Source::HevcHlg;
    let (devices, decode, chain) = match gpu {
        Gpu::Qsv => {
            let devices = match (hlg, windows) {
                (false, true) => "-init_hw_device qsv=qs:hw,child_device_type=d3d11va -filter_hw_device qs",
                (false, false) => "-init_hw_device qsv=qs:hw -filter_hw_device qs",
                (true, true) => "-init_hw_device d3d11va=dx:,vendor=0x8086 -init_hw_device qsv=qs@dx -init_hw_device opencl=ocl@dx -filter_hw_device ocl",
                (true, false) => "-init_hw_device vaapi=va -init_hw_device qsv=qs@va -init_hw_device opencl=ocl@va -filter_hw_device ocl",
            };
            let mut decode =
                "-hwaccel qsv -hwaccel_device qs -hwaccel_output_format qsv".to_owned();
            // HEVC は QSV デコーダーの指定が要る。
            if source != Source::Interlaced {
                decode.push_str(" -c:v hevc_qsv");
            }
            let chain = match source {
                Source::Interlaced => format!("vpp_qsv=deinterlace=2:w={width}:h={height}:format=nv12"),
                Source::Hevc => format!("vpp_qsv=w={width}:h={height}:format=nv12"),
                // 色変換は縮小して 30fps にしてから。GPU 内蔵でも実時間に収めるため。
                Source::HevcHlg => format!(
                    "vpp_qsv=w={width}:h={height}:format=p010,fps=30000/1001,hwdownload,format=p010,\
                     hwupload,{TONEMAP},hwdownload,format=nv12"
                ),
            };
            (devices, decode, chain)
        }
        Gpu::Nvenc => {
            // 内蔵 GPU もある機器では、OpenCL の機器を指定しないと失敗する。
            let devices = if hlg {
                "-init_hw_device opencl=ocl:,platform_vendor=NVIDIA -filter_hw_device ocl"
            } else {
                ""
            };
            let decode = "-hwaccel cuda -hwaccel_output_format cuda".to_owned();
            let chain = match source {
                Source::Interlaced => format!("yadif_cuda=0:-1:1,scale_cuda={width}:{height}:format=nv12"),
                Source::Hevc => format!("scale_cuda={width}:{height}:format=nv12"),
                Source::HevcHlg => format!(
                    "scale_cuda={width}:{height}:format=p010le,fps=30000/1001,hwdownload,format=p010le,\
                     hwupload,{TONEMAP},hwdownload,format=nv12"
                ),
            };
            (devices, decode, chain)
        }
    };

    // 入力の指定は `-f mpegts -i` の前に置く。
    let mut at = kept.iter().position(|a| a == "-i").unwrap_or(0);
    if at >= 2 && kept[at - 2] == "-f" {
        at -= 2;
    }
    kept.splice(at..at, words(devices).chain(words(&decode)));

    if let Some(i) = kept.iter().position(|a| a == "-vf") {
        kept[i + 1] = format!("{chain},setsar=1");
    }
    if let Some(i) = kept.iter().rposition(|a| a == "-c:v") {
        if kept[i + 1] != gpu.encoder() {
            // ソフトウェアエンコーダー固有の指定も一緒に置き換える。
            let mut end = i + 2;
            while end + 1 < kept.len()
                && ["-preset", "-tune", "-profile:v"].contains(&kept[end].as_str())
            {
                end += 2;
            }
            let tuning = crate::database::video_encoder_tuning(gpu.encoder());
            let mut replacement = words(tuning).collect::<Vec<_>>();
            if !replacement.iter().any(|a| a == "-profile:v") {
                replacement.extend(words("-profile:v high"));
            }
            kept.splice(
                i + 1..end,
                std::iter::once(gpu.encoder().to_owned()).chain(replacement),
            );
        }
    }
    // まれにしか届かないデータ (4K の番組情報) を待って書き出しが止まらないようにする。
    if let Some(i) = kept.iter().rposition(|a| a == "-f") {
        kept.splice(i..i, words("-max_interleave_delta 500000"));
    }
    *args = kept;
    true
}

fn run_quietly(ffmpeg: &str, args: &[String]) -> bool {
    std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-v", "error", "-y"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success())
}

/// 本番と同じ組み立ての引数で、短い MPEG-2 を復号から符号化まで通す。
/// エンコーダー単体は動いても、フレームの受け渡しで失敗する ffmpeg と
/// ドライバーの組があるため。
fn test_video(ffmpeg: &str, gpu: Gpu, sample: &str) -> bool {
    let mut args: Vec<String> = [
        "-f",
        "mpegts",
        "-i",
        sample,
        "-vf",
        "scale=640:360,setsar=1",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(words(&format!("-c:v {} -f null -", gpu.encoder())))
    .collect();
    rewrite(&mut args, gpu, Source::Interlaced, cfg!(windows)) && run_quietly(ffmpeg, &args)
}

/// HLG の色変換 (OpenCL) が通るか。
fn test_tonemap(ffmpeg: &str, gpu: Gpu) -> bool {
    let devices = match gpu {
        Gpu::Qsv if cfg!(windows) => {
            "-init_hw_device d3d11va=dx:,vendor=0x8086 -init_hw_device opencl=ocl@dx"
        }
        Gpu::Qsv => "-init_hw_device vaapi=va -init_hw_device opencl=ocl@va",
        Gpu::Nvenc => "-init_hw_device opencl=ocl:,platform_vendor=NVIDIA",
    };
    let mut args: Vec<String> = words(devices)
        .chain(words("-filter_hw_device ocl -f lavfi -i"))
        .collect();
    // 色変換は、HLG と指定した入力でないと通らない。
    args.push(
        "testsrc2=s=1280x720:d=0.3,format=p010,\
         setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc"
            .to_owned(),
    );
    args.push("-vf".to_owned());
    args.push(format!(
        "format=p010,hwupload,{TONEMAP},hwdownload,format=nv12"
    ));
    args.extend(words(&format!("-c:v {} -f null -", gpu.encoder())));
    run_quietly(ffmpeg, &args)
}

/// GPU ごとの、通る処理。
#[derive(Clone, Copy, Default)]
struct Support {
    video: bool,
    tonemap: bool,
}

#[derive(Clone, Copy)]
struct Capabilities {
    qsv: Support,
    nvenc: Support,
}

/// この ffmpeg で GPU の処理が通るか。実行ファイルごとに一度だけ調べる。
fn capabilities(ffmpeg: &str) -> Capabilities {
    static CACHE: Mutex<Vec<(String, Capabilities)>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, found)) = cache.iter().find(|c| c.0 == ffmpeg) {
        return *found;
    }
    let sample = std::env::temp_dir().join(format!("recisdb-gpu-test-{}.ts", std::process::id()));
    let path = sample.to_string_lossy().into_owned();
    let mut make: Vec<String> =
        words("-f lavfi -i testsrc2=s=1280x720:d=0.3 -c:v mpeg2video -f mpegts").collect();
    make.push(path.clone());
    let made = run_quietly(ffmpeg, &make);
    let support = |gpu| {
        let video = made && test_video(ffmpeg, gpu, &path);
        Support {
            video,
            tonemap: video && test_tonemap(ffmpeg, gpu),
        }
    };
    let found = Capabilities {
        qsv: support(Gpu::Qsv),
        nvenc: support(Gpu::Nvenc),
    };
    let _ = std::fs::remove_file(&sample);
    cache.push((ffmpeg.to_owned(), found));
    found
}

/// 使う GPU を選ぶ。4K/8K は NVIDIA の方が速いので、あれば優先する
/// (GTX 1660 Ti の 8K は、内蔵の UHD 730 の約 2 倍)。
fn choose(encoder: &str, source: Source, found: Capabilities) -> Option<Gpu> {
    let usable = |s: Support| s.video && (source != Source::HevcHlg || s.tonemap);
    let (nvenc, qsv) = if source == Source::HevcHlg && !found.nvenc.tonemap && !found.qsv.tonemap {
        (found.nvenc.video, found.qsv.video)
    } else {
        (usable(found.nvenc), usable(found.qsv))
    };
    let prefer_nvenc = source != Source::Interlaced || encoder == "h264_nvenc";
    match (nvenc, qsv) {
        (true, _) if prefer_nvenc => Some(Gpu::Nvenc),
        (_, true) => Some(Gpu::Qsv),
        (true, false) => Some(Gpu::Nvenc),
        (false, false) => None,
    }
}

/// 自動生成の引数か。4K の旧版には `setsar=1` が無い。
fn is_generated(filter: &str, joined: &str) -> bool {
    const GPU_OR_COLOUR: [&str; 7] = [
        "vpp_",
        "_cuda",
        "tonemap",
        "lut3d",
        "zscale",
        "libplacebo",
        "hwupload",
    ];
    filter.contains("scale=")
        && !GPU_OR_COLOUR.iter().any(|f| filter.contains(f))
        && (filter.contains("setsar=1")
            || (filter == "scale=1280:720:flags=fast_bilinear"
                && joined.contains("-skip_loop_filter:v")))
}

/// プレビュー起動時に呼ぶ。外部コマンドを実行するのでブロッキングスレッドで使う。
///
/// `mmt` は 4K/8K の MMT/TLV (映像は HEVC)、`hlg` はその映像が HLG であること。
pub fn apply(ffmpeg: &str, args: &mut Vec<String>, mmt: bool, hlg: bool) {
    let Some((encoder, filter)) = inspect(args) else {
        return;
    };
    if !is_generated(filter, &args.join(" ")) {
        return;
    }
    let software = encoder == "libx264";
    if !software && encoder != "h264_qsv" && encoder != "h264_nvenc" {
        return;
    }
    let source = if hlg {
        Source::HevcHlg
    } else if mmt || !filter.contains("yadif") {
        Source::Hevc
    } else {
        Source::Interlaced
    };
    let found = capabilities(ffmpeg);
    let Some(gpu) = choose(encoder, source, found) else {
        log::warn!(
            "[preview] {ffmpeg} では GPU の変換が通らないため、引数を変えない (別の版の ffmpeg を指定する)"
        );
        return;
    };
    let tonemap = match gpu {
        Gpu::Qsv => found.qsv.tonemap,
        Gpu::Nvenc => found.nvenc.tonemap,
    };
    let source = if source == Source::HevcHlg && !tonemap {
        log::warn!("[preview] {ffmpeg} は tonemap_opencl が通らないため、HLG の色を変換できない");
        Source::Hevc
    } else {
        source
    };
    rewrite(args, gpu, source, cfg!(windows));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(text: &str) -> Vec<String> {
        words(text).collect()
    }

    #[test]
    fn hlg_runs_entirely_on_the_gpu() {
        let mut args = split(&crate::database::preview_4k_encode_args_ffmpeg("libx264"));
        assert!(rewrite(&mut args, Gpu::Qsv, Source::HevcHlg, true));
        let line = args.join(" ");
        println!("{line}");
        assert!(line.contains("-c:v hevc_qsv -f mpegts -i pipe:0"), "{line}");
        assert!(line.contains("-c:v h264_qsv"), "{line}");
        assert!(line.contains("tonemap_opencl="), "{line}");
        assert!(line.contains("-max_interleave_delta 500000 -f mpegts"), "{line}");
        assert!(
            !line.contains("libx264") && !line.contains("zerolatency"),
            "{line}"
        );
        assert!(
            !line.contains("-skip_frame") && !line.contains("-pix_fmt"),
            "{line}"
        );
    }

    #[test]
    fn interlaced_preview_uses_gpu_deinterlace() {
        for (gpu, filter) in [
            (Gpu::Qsv, "vpp_qsv=deinterlace=2:w=1280:h=720"),
            (Gpu::Nvenc, "yadif_cuda=0:-1:1,scale_cuda=1280:720"),
        ] {
            let mut args = split(&crate::database::preview_encode_args_ffmpeg(gpu.encoder()));
            assert!(rewrite(&mut args, gpu, Source::Interlaced, true));
            let line = args.join(" ");
            println!("{line}");
            assert!(line.contains(filter), "{line}");
            assert!(
                !line.contains(" yadif=") && !line.contains("hevc_"),
                "{line}"
            );
        }
    }

    #[test]
    fn old_4k_row_without_setsar_is_recognized() {
        let filter = "scale=1280:720:flags=fast_bilinear";
        assert!(is_generated(filter, "-skip_loop_filter:v all -i pipe:0"));
        assert!(!is_generated(filter, "-i pipe:0"));
        assert!(!is_generated("scale=640:360", "-skip_loop_filter:v all"));
    }

    #[test]
    fn four_k_prefers_nvidia_and_interlaced_keeps_the_configured_gpu() {
        let both = Support {
            video: true,
            tonemap: true,
        };
        let found = Capabilities {
            qsv: both,
            nvenc: both,
        };
        assert_eq!(choose("h264_qsv", Source::HevcHlg, found), Some(Gpu::Nvenc));
        assert_eq!(
            choose("h264_qsv", Source::Interlaced, found),
            Some(Gpu::Qsv)
        );
        let intel_only = Capabilities {
            qsv: both,
            nvenc: Support::default(),
        };
        assert_eq!(
            choose("h264_nvenc", Source::Hevc, intel_only),
            Some(Gpu::Qsv)
        );
    }

    /// この機器の GPU 判定を確かめる:
    /// `GPU_TEST_FFMPEG=<ffmpeg> cargo test --lib gpu_preview -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a GPU and ffmpeg"]
    fn probe_this_machine() {
        let found = capabilities(&std::env::var("GPU_TEST_FFMPEG").expect("GPU_TEST_FFMPEG"));
        println!(
            "qsv video={} tonemap={} nvenc video={} tonemap={}",
            found.qsv.video, found.qsv.tonemap, found.nvenc.video, found.nvenc.tonemap
        );
    }

    #[test]
    fn custom_filters_are_left_alone() {
        let original =
            split("-i pipe:0 -vf tonemap=hable,scale=640:360,setsar=1 -c:v h264_qsv pipe:1");
        let mut args = original.clone();
        apply("ffmpeg-that-does-not-exist", &mut args, true, true);
        assert_eq!(args, original);
    }
}
