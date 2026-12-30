//! 4K/8K の HLG (BT.2020) をブラウザー向けの SDR (BT.709) にする。
//!
//! 変換せずに 8bit の H.264 にすると、色が灰色がかって薄くなる。変換の式は
//! libaribtlv の BT.2446 Method C を、3D LUT にして ffmpeg の `lut3d` に渡す。

use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

const SIZE: usize = 33;

extern "C" {
    fn mmtsi_hlg_sdr_lut(out: *mut f32, size: usize);
}

fn cube() -> String {
    let mut table = vec![0f32; SIZE * SIZE * SIZE * 3];
    // SAFETY: 渡した大きさは SIZE^3 * 3。
    unsafe { mmtsi_hlg_sdr_lut(table.as_mut_ptr(), SIZE) };
    let mut text = format!("LUT_3D_SIZE {SIZE}\n");
    for rgb in table.chunks_exact(3) {
        text.push_str(&format!("{:.6} {:.6} {:.6}\n", rgb[0], rgb[1], rgb[2]));
    }
    text
}

fn cube_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::temp_dir().join(format!("recisdb-hlg-sdr-{}.cube", std::process::id()));
        let written = std::fs::File::create(&path).and_then(|mut f| f.write_all(cube().as_bytes()));
        match written {
            Ok(()) => Some(path),
            Err(e) => {
                log::warn!("HLG→SDR の LUT を書けない ({}): {e}", path.display());
                None
            }
        }
    })
    .as_ref()
}

/// ffmpeg の引数の `-vf` に HLG→SDR の変換を足す。
///
/// 自動生成の引数と同じく `setsar=1` を含むときだけ足し (縮小の後、
/// `hwupload` の前になる)、色を変換する指定が既にあれば何もしない。
pub fn add_hlg_to_sdr(args: &mut [String]) -> bool {
    let Some(index) = args.iter().position(|a| a == "-vf").map(|i| i + 1) else {
        return false;
    };
    let Some(filter) = args.get(index) else {
        return false;
    };
    if !filter.contains("setsar=1") || ["lut3d", "tonemap", "zscale", "libplacebo"].iter().any(|f| filter.contains(f)) {
        return false;
    }
    let Some(path) = cube_path() else {
        return false;
    };
    args[index] = with_lut(filter, &path.to_string_lossy());
    true
}

fn with_lut(filter: &str, path: &str) -> String {
    // filtergraph では `\` と `:` が区切りになる (Windows のドライブ名)。
    let path = path.replace('\\', "/").replace(':', "\\:");
    filter.replacen(
        "setsar=1",
        &format!(
            "setsar=1,format=gbrp10le,lut3d=file='{path}':interp=tetrahedral,\
             scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,\
             setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
        ),
        1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lut_keeps_black_and_white() {
        let text = cube();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1 + SIZE * SIZE * SIZE);
        assert_eq!(lines[1], "0.000000 0.000000 0.000000");
        let white: Vec<f32> = lines.last().unwrap().split(' ').map(|v| v.parse().unwrap()).collect();
        assert!(white.iter().all(|v| *v > 0.95), "{white:?}");
    }

    #[test]
    fn filter_is_inserted_before_hwupload_and_windows_path_is_escaped() {
        let out = with_lut("scale=1280:720,setsar=1,format=nv12,hwupload", r"C:\Temp\a.cube");
        assert!(out.starts_with("scale=1280:720,setsar=1,format=gbrp10le,lut3d=file='C\\:/Temp/a.cube'"));
        assert!(out.ends_with(",format=nv12,hwupload"));
    }

    #[test]
    fn custom_colour_filters_are_left_alone() {
        let mut args = vec!["-vf".to_owned(), "tonemap=hable,setsar=1".to_owned()];
        assert!(!add_hlg_to_sdr(&mut args));
    }
}
