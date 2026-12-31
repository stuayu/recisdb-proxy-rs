extern crate pkg_config;

use std::env::var;
use std::path::{Path, PathBuf};

/// libaribb25 のソースは submodule (upstream tsukumijima/libaribb25) なので
/// リポジトリ内では直せない。ビルド時に OUT_DIR へコピーし、プラットフォーム固有
/// の不具合修正と SIMD ビルド設定を適用してから cmake に食わせる。
///
/// 1. **PC/SC の出力引数の型** — `b_cas_card.c` は `SCardListReaders` /
///    `SCardTransmit` の長さ引数に `unsigned long` のアドレスを渡している。
///    Linux の pcsclite と Windows では `DWORD == unsigned long` なので正しいが、
///    **macOS の PCSC.framework は `DWORD == uint32_t`**。64bit 変数のアドレスを
///    渡すと下位32bitしか書かれず、上位32bitはスタックのゴミが残る。結果
///    `len` が巨大値になり `prv->sbuf = prv->pool + len` がワイルドポインタと
///    なって、カードリーダー接続時に SIGSEGV で落ちる (実機で確認)。
///    `DWORD` に直せば3プラットフォームとも正しい型になる。
///
/// 2. **`pattern` が const** — `override_card_reader_name_pattern`
///    (= `b25_sys::set_card_reader_name`) は `static const TCHAR pattern[1024]`
///    に `_tcscpy` で書き込む。const オブジェクトへの書き込みは UB で、macOS では
///    読み取り専用セクションに置かれるため SIGBUS で落ちる (実機で確認)。
///    カードリーダーを名前で選ぶ機能そのものが使えないので const を外す。
///
/// 置換対象が見つからない場合は **panic する**。upstream が構造を変えたのに
/// 黙って未修正のままビルドが通ると、また実行時に落ちるため。
fn patched_libaribb25_dir() -> PathBuf {
    let src = Path::new("./externals/libaribb25");
    let dst = PathBuf::from(var("OUT_DIR").expect("OUT_DIR")).join("libaribb25-patched");

    if dst.exists() {
        std::fs::remove_dir_all(&dst).expect("failed to clear the patched libaribb25 copy");
    }
    copy_dir(src, &dst);

    let target = dst.join("aribb25").join("b_cas_card.c");
    let original = std::fs::read_to_string(&target).expect("failed to read b_cas_card.c");
    let mut patched = original.clone();

    // 1. PC/SC 出力引数を DWORD にする。宣言だけを対象にするため行全体で照合する。
    let mut retyped = 0usize;
    for decl in [
        "\tunsigned long len;",
        "\tunsigned long slen;",
        "\tunsigned long rlen;",
        "\tunsigned long rlen,protocol;",
    ] {
        let replacement = decl.replace("unsigned long", "DWORD");
        let hits = patched.matches(decl).count();
        if hits > 0 {
            retyped += hits;
            patched = patched.replace(decl, &replacement);
        }
    }
    assert!(
        retyped >= 10,
        "libaribb25 の PC/SC 長さ変数の宣言が想定と違う (置換できたのは {retyped} 箇所)。\
         upstream の b_cas_card.c を確認して build.rs のパッチを更新すること。"
    );

    // 2. カードリーダー名パターンを書き込み可能にする。
    let const_pattern = "static const TCHAR pattern[1024]";
    assert!(
        patched.contains(const_pattern),
        "libaribb25 の pattern 宣言が想定と違う。build.rs のパッチを更新すること。"
    );
    patched = patched.replace(const_pattern, "static TCHAR pattern[1024]");
    // Empty pattern means libaribb25's documented automatic reader selection.
    // Permit restoring that state after a decoder-specific override.
    let nonempty_guard = "if (_tcslen(name) > 0 && _tcslen(name) < 1024)";
    assert!(
        patched.contains(nonempty_guard),
        "libaribb25 override pattern validation changed; update build.rs patch"
    );
    patched = patched.replace(nonempty_guard, "if (_tcslen(name) < 1024)");
    // 引数側も const のままだと _tcscpy の第1引数で型が合わなくなるため、
    // 代入先だけ書き換える (関数シグネチャの const は入力側なので触らない)。

    std::fs::write(&target, patched).expect("failed to write the patched b_cas_card.c");

    if var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows") {
        patch_windows_pcsc_calls(&target);
    }

    // 3. Windows ARM64 (aarch64-pc-windows-msvc) では multi2_simd.{h,c} が
    //    `__m128i`/`__m256i`/SSE2 intrinsic を無条件 (SIMD 無効時でも) に使っており
    //    ARM64 の MSVC には x86 SIMD 型が存在しないためコンパイルが総崩れになる。
    //    下の x86 パッチで SIMD を有効化するのは x86/x86_64 だけ。
    //    ARM64 では x86 SIMD を除外し、スカラ実装を使う。
    if var("CARGO_CFG_TARGET_OS").ok().as_deref() == Some("windows")
        && var("CARGO_CFG_TARGET_ARCH").ok().as_deref() == Some("aarch64")
    {
        patch_multi2_simd_for_windows_arm64(&dst);
    }

    // x86/x86_64 use libaribb25's C MULTI2 implementation with runtime
    // dispatch. Keep the compiler-specific ISA flags local to multi2_simd.c:
    // adding -mavx2 to the whole library would make the SSE fallback unsafe on
    // older CPUs. ARM targets keep the upstream C++ implementation untouched.
    if matches!(
        var("CARGO_CFG_TARGET_ARCH").ok().as_deref(),
        Some("x86") | Some("x86_64")
    ) {
        patch_multi2_simd_for_x86(&dst);
    }

    println!("cargo:rerun-if-changed=externals/libaribb25");
    dst
}

fn patch_multi2_simd_for_x86(dst: &Path) {
    let aribb25 = dst.join("aribb25");

    let portable_path = aribb25.join("portable.h");
    let portable_original = std::fs::read_to_string(&portable_path)
        .expect("failed to read portable.h")
        .replace("\r\n", "\n");
    let portable_pattern = "#define mem_aligned_alloc(s) aligned_alloc(s, 32)";
    assert!(
        portable_original.contains(portable_pattern),
        "libaribb25 aligned_alloc definition changed; update build.rs patch"
    );
    let portable_patched = portable_original.replace(
        portable_pattern,
        "#define mem_aligned_alloc(s) aligned_alloc(32, (((s) + 31) & ~(size_t)31))",
    );
    std::fs::write(&portable_path, portable_patched).expect("failed to patch portable.h");

    let source_path = aribb25.join("multi2_simd.c");
    let source_original = std::fs::read_to_string(&source_path)
        .expect("failed to read multi2_simd.c")
        .replace("\r\n", "\n");
    let rotate_pattern = "\treturn _lrotl(value, rotate);";
    assert!(
        source_original.contains(rotate_pattern),
        "libaribb25 MULTI2 rotate implementation changed; update build.rs patch"
    );
    let mut source_patched = source_original.replace(
        rotate_pattern,
        "\treturn (value << rotate) | (value >> (32 - rotate));",
    );
    let avx2_check = "\tif (Info[1] & 0x020)\t// bt ebx, 5\n#ifdef _WIN32\n\t\treturn (bool)IsWindows7SP1OrGreater();\n#else\n\t\treturn true;\n#endif";
    assert!(
        source_patched.contains(avx2_check),
        "libaribb25 AVX2 capability check changed; update build.rs patch"
    );
    source_patched = source_patched.replace(avx2_check,
        "\tif ((Info[1] & 0x020) && ((Info[2] & 0x18000000) == 0x18000000)) {\t// AVX2, OSXSAVE, and AVX\n\t\tuint64_t xcr0;\n#ifdef _MSC_VER\n\t\txcr0 = _xgetbv(0);\n#else\n\t\t__asm__ volatile (\"xgetbv\" : \"=a\"(((uint32_t *)&xcr0)[0]), \"=d\"(((uint32_t *)&xcr0)[1]) : \"c\"(0));\n#endif\n\t\tif ((xcr0 & 0x6) == 0x6) {\n#ifdef _WIN32\n\t\t\treturn (bool)IsWindows7SP1OrGreater();\n#else\n\t\t\treturn true;\n#endif\n\t\t}\n\t}");
    // GCC/Clang compile this translation unit with SSSE3 instructions. Do not
    // advertise the SSE2 fallback on those builds: it could execute SSSE3 ops.
    let sse2_fallback = "\t} else if (is_sse2_available()) {\n\t\treturn INSTRUCTION_SSE2;\n\t}\n\treturn INSTRUCTION_NORMAL;";
    assert!(
        source_patched.contains(sse2_fallback),
        "libaribb25 SIMD fallback selection changed; update build.rs patch"
    );
    source_patched = source_patched.replace(sse2_fallback,
        "\t}\n#if defined(_MSC_VER)\n\telse if (is_sse2_available()) { return INSTRUCTION_SSE2; }\n#endif\n\treturn INSTRUCTION_NORMAL;");
    let unaligned32 = "\tconst uint32_t *p = (const uint32_t *)hex_data;\n\tsys_key->key1 = _byteswap_ulong(p[0]);\n\tsys_key->key2 = _byteswap_ulong(p[1]);\n\tsys_key->key3 = _byteswap_ulong(p[2]);\n\tsys_key->key4 = _byteswap_ulong(p[3]);\n\tsys_key->key5 = _byteswap_ulong(p[4]);\n\tsys_key->key6 = _byteswap_ulong(p[5]);\n\tsys_key->key7 = _byteswap_ulong(p[6]);\n\tsys_key->key8 = _byteswap_ulong(p[7]);";
    assert!(
        source_patched.contains(unaligned32),
        "libaribb25 system-key conversion changed; update build.rs patch"
    );
    source_patched = source_patched.replace(unaligned32,
        "\tuint32_t words[8];\n\tmemcpy(words, hex_data, sizeof(words));\n\tsys_key->key1 = _byteswap_ulong(words[0]);\n\tsys_key->key2 = _byteswap_ulong(words[1]);\n\tsys_key->key3 = _byteswap_ulong(words[2]);\n\tsys_key->key4 = _byteswap_ulong(words[3]);\n\tsys_key->key5 = _byteswap_ulong(words[4]);\n\tsys_key->key6 = _byteswap_ulong(words[5]);\n\tsys_key->key7 = _byteswap_ulong(words[6]);\n\tsys_key->key8 = _byteswap_ulong(words[7]);");
    let unaligned64 = "#ifndef _M_X64\n\tdata_key->left  = _byteswap_ulong(*(const uint32_t *)(hex_data + 0));\n\tdata_key->right = _byteswap_ulong(*(const uint32_t *)(hex_data + 4));\n#else\n\tdata_key->data64 = _byteswap_uint64(*(const uint64_t *)(hex_data));\n#endif";
    assert!(
        source_patched.contains(unaligned64),
        "libaribb25 data-key conversion changed; update build.rs patch"
    );
    source_patched = source_patched.replace(unaligned64,
        "#ifndef _M_X64\n\tuint32_t left, right;\n\tmemcpy(&left, hex_data, sizeof(left));\n\tmemcpy(&right, hex_data + 4, sizeof(right));\n\tdata_key->left = _byteswap_ulong(left);\n\tdata_key->right = _byteswap_ulong(right);\n#else\n\tuint64_t value;\n\tmemcpy(&value, hex_data, sizeof(value));\n\tdata_key->data64 = _byteswap_uint64(value);\n#endif");
    let unaligned_store = "#ifndef _M_X64\n\t*(uint32_t *)(hex_data + 0) = _byteswap_ulong(data_key->left);\n\t*(uint32_t *)(hex_data + 4) = _byteswap_ulong(data_key->right);\n#else\n\t*(uint64_t *)(hex_data) = _byteswap_uint64(data_key->data64);\n#endif";
    assert!(
        source_patched.contains(unaligned_store),
        "libaribb25 data-key output changed; update build.rs patch"
    );
    source_patched = source_patched.replace(unaligned_store,
        "#ifndef _M_X64\n\tuint32_t left = _byteswap_ulong(data_key->left), right = _byteswap_ulong(data_key->right);\n\tmemcpy(hex_data, &left, sizeof(left));\n\tmemcpy(hex_data + 4, &right, sizeof(right));\n#else\n\tuint64_t value = _byteswap_uint64(data_key->data64);\n\tmemcpy(hex_data, &value, sizeof(value));\n#endif");
    patch_multi2_simd_init(&mut source_patched);

    // The upstream 184-byte fast path touches 192 bytes. Give it a bounded
    // stack buffer and copy back only the caller-owned 184 bytes.
    let mut source = source_patched;
    for name in ["sse2", "ssse3"] {
        let start = format!("void decrypt_multi2_with_{name}(");
        let begin = source.find(&start).expect("SIMD decrypt function missing");
        let tail = &source[begin..];
        let old = "\t\t// copy and zero-fill last 8 bytes, because this proccess descrambles 192 bytes\n\t\tALIGNAS(16) uint8_t backup[8];\n\t\tmemcpy(backup, data + 184, 8);\n\t\tmemset(data + 184, 0, 8);";
        let at = tail.find(old).expect("184-byte SIMD path changed");
        let abs = begin + at;
        source.replace_range(abs..abs + old.len(), "\t\t// Process in-bounds scratch storage; callers only provide 184 bytes.\n\t\tALIGNAS(16) uint8_t scratch[192] = {0};\n\t\tmemcpy(scratch, data, 184);\n\t\tp = scratch;");
        let tail = &source[abs..];
        let restore = "\t\t// restore last 8 bytes from backup\n\t\tmemcpy(data + 184, backup, 8);";
        let at = tail.find(restore).expect("184-byte SIMD restore changed");
        let abs_restore = abs + at;
        source.replace_range(
            abs_restore..abs_restore + restore.len(),
            "\t\tmemcpy(data, scratch, 184);",
        );
    }
    std::fs::write(&source_path, source).expect("failed to patch bounded SIMD fast path");

    // AVX2 intrinsics are available to MSVC without /arch:AVX2, and dispatch
    // remains runtime guarded. GCC/Clang compile this translation unit for
    // SSSE3 only; AVX2 is deliberately excluded there.
    let header_path = aribb25.join("multi2_simd.h");
    let header_original = std::fs::read_to_string(&header_path)
        .expect("failed to read multi2_simd.h")
        .replace("\r\n", "\n");
    let avx_pattern = "#ifdef ENABLE_MULTI2_SSSE3\n#define ENABLE_MULTI2_AVX2\t\t// enable AVX2 instructions\n#endif";
    assert!(
        header_original.contains(avx_pattern),
        "libaribb25 AVX2 feature guard changed; update build.rs patch"
    );
    let mut header_patched = header_original.replace(
        avx_pattern,
        "#if defined(ENABLE_MULTI2_SSSE3) && defined(_MSC_VER)\n#define ENABLE_MULTI2_AVX2\t\t// enable AVX2 instructions\n#endif",
    );
    replace_upstream_block(
        &mut header_patched,
        "extern bool is_simd_enabled();\n",
        "extern bool is_sse2_available();",
        "",
    );
    replace_upstream_block(
        &mut header_patched,
        "extern bool initialize_multi2_simd(",
        "extern enum INSTRUCTION_TYPE get_supported_simd_instruction();",
        "extern enum INSTRUCTION_TYPE select_multi2_simd_instruction(enum INSTRUCTION_TYPE instruction);\n",
    );
    let simd_data = "} MULTI2_SIMD_DATA /* data set for SIMD */;";
    assert_eq!(header_patched.matches(simd_data).count(), 1);
    header_patched = header_patched.replace(
        simd_data,
        "\tenum INSTRUCTION_TYPE instruction;\n} MULTI2_SIMD_DATA /* data set for SIMD */;",
    );
    header_patched = header_patched.replace(
        "extern void set_round_for_simd(const uint32_t round);\n",
        "",
    );
    std::fs::write(&header_path, header_patched).expect("failed to patch multi2_simd.h");

    // The non-MSVC CMake path selects the newer C++ implementation and never
    // compiles multi2_simd.c. Replace both object-library source lists with
    // the C implementation, then enable SIMD library-wide and scope SSSE3 to
    // the SIMD translation unit only.
    let cmake_path = dst.join("CMakeLists.txt");
    let cmake_original = std::fs::read_to_string(&cmake_path)
        .expect("failed to read libaribb25 CMakeLists.txt")
        .replace("\r\n", "\n");
    let cmake_pattern = "else()\n\tadd_library(aribb1-objlib OBJECT aribb25/arib_std_b25.c aribb25/b_cas_card.c aribb25/multi2.cc aribb25/ts_section_parser.c aribb25/version_b1.c)\nendif()";
    assert!(
        cmake_original.contains(cmake_pattern),
        "libaribb25 non-MSVC aribb1 source list changed; update build.rs patch"
    );
    let cmake_patched = cmake_original.replace(cmake_pattern,
        "else()\n\tadd_library(aribb1-objlib OBJECT aribb25/arib_std_b25.c aribb25/b_cas_card.c aribb25/multi2.c aribb25/multi2_simd.c aribb25/ts_section_parser.c aribb25/version_b1.c)\nendif()");
    let b25_pattern = "else()\n\tadd_library(aribb25-objlib OBJECT aribb25/arib_std_b25.c aribb25/b_cas_card.c aribb25/multi2.cc aribb25/ts_section_parser.c aribb25/version_b25.c)\nendif()";
    assert!(
        cmake_patched.contains(b25_pattern),
        "libaribb25 non-MSVC aribb25 source list changed; update build.rs patch"
    );
    let mut cmake_patched = cmake_patched.replace(b25_pattern,
        "else()\n\tadd_library(aribb25-objlib OBJECT aribb25/arib_std_b25.c aribb25/b_cas_card.c aribb25/multi2.c aribb25/multi2_simd.c aribb25/ts_section_parser.c aribb25/version_b25.c)\nendif()");
    let avx_flags = "\tif(USE_AVX2)\n\t\tset(CMAKE_C_FLAGS   \"-mavx2 ${CMAKE_C_FLAGS}\")\n\t\tset(CMAKE_CXX_FLAGS \"-mavx2 ${CMAKE_CXX_FLAGS}\")\n\tendif()";
    assert!(
        cmake_patched.contains(avx_flags),
        "libaribb25 GCC AVX2 flags changed; update build.rs patch"
    );
    cmake_patched = cmake_patched.replace(avx_flags,
        "\tadd_definitions(\"-DENABLE_MULTI2_SIMD\")\n\tset_source_files_properties(aribb25/multi2_simd.c PROPERTIES COMPILE_OPTIONS \"-mssse3\")");
    let msvc_guard = "elseif(CMAKE_C_COMPILER_ID MATCHES \"MSVC\")\n\tadd_definitions(\"-D_CRT_SECURE_NO_WARNINGS\")";
    assert!(
        cmake_patched.contains(msvc_guard),
        "libaribb25 MSVC CMake branch changed; update build.rs patch"
    );
    cmake_patched = cmake_patched.replace(msvc_guard,
        "elseif(CMAKE_C_COMPILER_ID MATCHES \"MSVC\")\n\tadd_definitions(\"-D_CRT_SECURE_NO_WARNINGS\" \"-DENABLE_MULTI2_SIMD\")");
    let msvc_avx = "\tif(USE_AVX2)\n\t\tadd_definitions(\"-DENABLE_MULTI2_SIMD\")\n\t\tset(CMAKE_C_FLAGS   \"/arch:AVX2 ${CMAKE_C_FLAGS}\")\n\t\tset(CMAKE_CXX_FLAGS \"/arch:AVX2 ${CMAKE_CXX_FLAGS}\")\n\tendif()";
    assert!(
        cmake_patched.contains(msvc_avx),
        "libaribb25 MSVC AVX2 flags changed; update build.rs patch"
    );
    cmake_patched = cmake_patched.replace(msvc_avx, "");
    // pthread_once is provided by libSystem on macOS. Some other Unix builds
    // also need the thread library when CMake links the standalone tools.
    cmake_patched.push_str(
        "\nif(NOT WIN32)\n\tfind_package(Threads REQUIRED)\n\tforeach(target aribb1-static aribb1-shared aribb25-static aribb25-shared)\n\t\ttarget_link_libraries(${target} PRIVATE Threads::Threads)\n\tendforeach()\nendif()\n",
    );
    std::fs::write(&cmake_path, cmake_patched).expect("failed to patch CMakeLists.txt");

    // set_simd() may be called after set_round(). The SIMD implementation is
    // fixed at four rounds, so retain correct behavior for other values by
    // selecting the scalar implementation for that decoder.
    let multi2_path = aribb25.join("multi2.c");
    let multi2_original = std::fs::read_to_string(&multi2_path)
        .expect("failed to read multi2.c")
        .replace("\r\n", "\n");
    let size_type_pattern = "intptr_t size";
    assert_eq!(
        multi2_original.matches(size_type_pattern).count(),
        4,
        "libaribb25 MULTI2 decrypt size declarations changed; update build.rs patch"
    );
    let multi2_original = multi2_original.replace(size_type_pattern, "multi2_decrypt_size_t size");
    let size_type_insert = "#include \"multi2_error_code.h\"\n";
    assert!(
        multi2_original.contains(size_type_insert),
        "libaribb25 multi2.c include block changed; update build.rs patch"
    );
    let mut multi2_patched = multi2_original.replacen(
        size_type_insert,
        "#include \"multi2_error_code.h\"\n\n#if defined(_MSC_VER)\ntypedef intptr_t multi2_decrypt_size_t;\n#else\ntypedef int32_t multi2_decrypt_size_t;\n#endif\n",
        1,
    );
    patch_multi2_simd_dispatch(&mut multi2_patched);
    let round_pattern = "\tprv->round = val;\n\tset_round_for_simd(val);";
    assert!(
        multi2_patched.contains(round_pattern),
        "libaribb25 MULTI2 round setter changed; update build.rs patch"
    );
    let multi2_patched = multi2_patched.replace(round_pattern,
        "\tprv->round = val;\n\tif (val != 4) {\n\t\tMULTI2 *r = (MULTI2 *)(prv+1);\n\t\tr->decrypt = decrypt_multi2;\n\t\trelease_data_for_simd(prv);\n\t}");
    std::fs::write(&multi2_path, multi2_patched).expect("failed to patch multi2.c");
}

fn replace_upstream_block(source: &mut String, start: &str, end: &str, replacement: &str) {
    let begin = source
        .find(start)
        .unwrap_or_else(|| panic!("libaribb25 block beginning with {start:?} changed"));
    let finish = source[begin..]
        .find(end)
        .map(|offset| begin + offset)
        .unwrap_or_else(|| panic!("libaribb25 block ending before {end:?} changed"));
    source.replace_range(begin..finish, replacement);
}

fn patch_multi2_simd_init(source: &mut String) {
    let include = "#include <VersionHelpers.h>\n#endif";
    assert_eq!(source.matches(include).count(), 1);
    *source = source.replace(
        include,
        "#include <VersionHelpers.h>\n#else\n#include <pthread.h>\n#endif",
    );
    replace_upstream_block(
        source,
        "static uint32_t scramble_round =",
        "/*+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++\n function prototypes (private method)",
        "#define MAX_SCRAMBLE_ROUND MULTI2_SIMD_SCRAMBLE_ROUND\n\nstatic enum INSTRUCTION_TYPE max_simd_instruction;\n\n",
    );
    replace_upstream_block(
        source,
        "bool is_simd_enabled()",
        "bool is_sse2_available()",
        "",
    );
    replace_upstream_block(
        source,
        "void set_round_for_simd(",
        "void set_system_key_with_bswap(",
        "",
    );

    // Preserve the upstream mask values, but publish them once along with
    // the maximum instruction level this build can use on this CPU.
    replace_upstream_block(
        source,
        "bool initialize_multi2_simd(",
        "#ifdef ENABLE_MULTI2_AVX2\n\t\tif (supported_instruction",
        r#"static void initialize_multi2_masks(void)
{
	enum INSTRUCTION_TYPE supported_instruction = get_supported_simd_instruction();
#ifndef ENABLE_MULTI2_AVX2
	if (supported_instruction == INSTRUCTION_AVX2) supported_instruction = INSTRUCTION_SSSE3;
#endif
"#,
    );
    let masks_begin = source
        .find("#ifdef ENABLE_MULTI2_AVX2\n\t\tif (supported_instruction")
        .expect("libaribb25 SIMD mask initialization changed");
    let masks_end = masks_begin
        + source[masks_begin..]
            .find("\t\tis_mask_initialized = true;")
            .expect("libaribb25 SIMD mask initialization changed");
    let masks = source[masks_begin..masks_end]
        .lines()
        .map(|line| line.strip_prefix('\t').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    source.replace_range(masks_begin..masks_end, &format!("{masks}\n"));
    replace_upstream_block(
        source,
        "\t\tis_mask_initialized = true;",
        "enum INSTRUCTION_TYPE get_supported_simd_instruction()",
        r#"	max_simd_instruction = supported_instruction;
}

#ifdef _WIN32
static BOOL CALLBACK initialize_multi2_masks_windows(PINIT_ONCE once, PVOID parameter, PVOID *context)
{
	(void)once;
	(void)parameter;
	(void)context;
	initialize_multi2_masks();
	return TRUE;
}
#endif

enum INSTRUCTION_TYPE select_multi2_simd_instruction(enum INSTRUCTION_TYPE instruction)
{
	if (instruction == INSTRUCTION_NORMAL) return INSTRUCTION_NORMAL;
#ifdef _WIN32
	static INIT_ONCE masks_once = INIT_ONCE_STATIC_INIT;
	if (!InitOnceExecuteOnce(&masks_once, initialize_multi2_masks_windows, NULL, NULL)) {
		return INSTRUCTION_NORMAL;
	}
#else
	static pthread_once_t masks_once = PTHREAD_ONCE_INIT;
	if (pthread_once(&masks_once, initialize_multi2_masks) != 0) {
		return INSTRUCTION_NORMAL;
	}
#endif
	return instruction < max_simd_instruction ? instruction : max_simd_instruction;
}

"#,
    );
}

fn patch_multi2_simd_dispatch(source: &mut String) {
    replace_upstream_block(
        source,
        "static int set_simd_multi2(void *m2, enum INSTRUCTION_TYPE instruction)\n{",
        "static int set_system_key_multi2(void *m2, uint8_t *val)\n{",
        r#"#ifdef ENABLE_MULTI2_SIMD
static void pack_simd_work_keys(MULTI2_PRIVATE_DATA *prv)
{
	MULTI2_SIMD_DATA *simd = prv->simd;
	if (simd == NULL) return;

	for (int key = 0; key < 2; key++) {
		const MULTI2_SIMD_SYS_KEY *work_key = (const MULTI2_SIMD_SYS_KEY *)(prv->wrk + key);
#ifdef ENABLE_MULTI2_AVX2
		if (simd->instruction == INSTRUCTION_AVX2) {
			set_work_key_for_avx2(simd->wrk + key, work_key);
			continue;
		}
#endif
		set_work_key_for_simd(simd->wrk + key, work_key);
	}
}
#endif

static int set_simd_multi2(void *m2, enum INSTRUCTION_TYPE instruction)
{
#ifdef ENABLE_MULTI2_SIMD
	MULTI2_PRIVATE_DATA *prv = private_data(m2);
	if (prv == NULL || (unsigned)instruction > INSTRUCTION_AVX2) {
		return MULTI2_ERROR_INVALID_PARAMETER;
	}
	MULTI2 *r = (MULTI2 *)(prv+1);
	if (prv->round != 4) {
		r->decrypt = decrypt_multi2;
		release_data_for_simd(prv);
		return 0;
	}

	enum INSTRUCTION_TYPE selected = select_multi2_simd_instruction(instruction);
	MULTI2_SIMD_DATA *simd = prv->simd;
	if (selected == INSTRUCTION_NORMAL) {
		if (instruction == INSTRUCTION_NORMAL && simd == NULL) return 0;
		r->decrypt = decrypt_multi2;
		release_data_for_simd(prv);
		return MULTI2_ERROR_INVALID_PARAMETER;
	}
	if (simd != NULL && simd->instruction == selected) return 0;
	if (simd == NULL) {
		alloc_data_for_simd(prv);
		simd = prv->simd;
		if (simd == NULL) return MULTI2_ERROR_INVALID_PARAMETER;
	}

	simd->instruction = selected;
#ifdef ENABLE_MULTI2_AVX2
	if (selected == INSTRUCTION_AVX2) {
		simd->decrypt = decrypt_multi2_with_avx2;
	} else
#endif
	if (selected == INSTRUCTION_SSSE3) {
		simd->decrypt = decrypt_multi2_with_ssse3;
	} else {
		simd->decrypt = decrypt_multi2_with_sse2;
	}
	if (prv->state & MULTI2_STATE_SCRAMBLE_KEY_SET) pack_simd_work_keys(prv);
	r->decrypt = decrypt_with_simd_multi2;
#endif
	return 0;
}

"#,
    );
    let local = "#ifdef ENABLE_MULTI2_SIMD\n\tMULTI2_SIMD_DATA *simd;\n#endif\n";
    assert_eq!(source.matches(local).count(), 1);
    *source = source.replace(local, "");
    replace_upstream_block(
        source,
        "#ifdef ENABLE_MULTI2_SIMD\n\tsimd = prv->simd;",
        "\n\tprv->state |= MULTI2_STATE_SCRAMBLE_KEY_SET;",
        "#ifdef ENABLE_MULTI2_SIMD\n\tpack_simd_work_keys(prv);\n#endif\n",
    );
}

/// Route libaribb25's Windows PC/SC calls through the Rust shim so it can add
/// the virtual reader while forwarding ordinary readers to winscard.dll.
fn patch_windows_pcsc_calls(path: &Path) {
    let original = std::fs::read_to_string(path).expect("failed to read patched b_cas_card.c");
    let mut patched = original.clone();
    for (symbol, minimum) in [
        ("SCardEstablishContext", 1),
        ("SCardReleaseContext", 1),
        ("SCardListReaders", 2),
        ("SCardConnect", 1),
        ("SCardDisconnect", 2),
        ("SCardTransmit", 8),
    ] {
        let count = patched.matches(symbol).count();
        assert!(
            count >= minimum,
            "libaribb25 Windows {symbol} calls changed (found {count}); update the PC/SC shim patch"
        );
        patched = patched.replace(symbol, &format!("b25shim_{symbol}"));
    }
    assert_ne!(
        patched, original,
        "Windows PC/SC shim patch made no changes"
    );
    let include = "#include <winscard.h>";
    assert!(
        patched.contains(include),
        "libaribb25 no longer includes winscard.h; update the PC/SC shim declarations"
    );
    let prototypes = "#include <winscard.h>\n\
LONG WINAPI b25shim_SCardEstablishContext(DWORD, LPCVOID, LPCVOID, LPSCARDCONTEXT);\n\
LONG WINAPI b25shim_SCardReleaseContext(SCARDCONTEXT);\n\
LONG WINAPI b25shim_SCardListReaders(SCARDCONTEXT, LPCWSTR, LPWSTR, LPDWORD);\n\
LONG WINAPI b25shim_SCardConnect(SCARDCONTEXT, LPCWSTR, DWORD, DWORD, LPSCARDHANDLE, LPDWORD);\n\
LONG WINAPI b25shim_SCardDisconnect(SCARDHANDLE, DWORD);\n\
LONG WINAPI b25shim_SCardTransmit(SCARDHANDLE, LPCSCARD_IO_REQUEST, LPCBYTE, DWORD, LPSCARD_IO_REQUEST, LPBYTE, LPDWORD);";
    patched = patched.replacen(include, prototypes, 1);
    std::fs::write(path, patched).expect("failed to write Windows PC/SC shim patch");
}

/// Windows ARM64 専用パッチ。x86 SIMD 型 (`__m128i`/`__m256i`) と SSE2 intrinsic
/// を ARM64 ビルドから排除する。置換対象が見つからない場合は panic する
/// (b_cas_card.c のパッチと同じ方針: upstream の構造が変わったのに黙って
/// 未修正のままビルドが通ると危険なため)。
fn patch_multi2_simd_for_windows_arm64(dst: &Path) {
    // 3a. multi2_simd.h: MULTI2_SIMD_WORK_KEY が __m128i/__m256i 配列を無条件
    //     (SIMD 無効時の #else 分岐含め) に使っている。サイズ (16 バイト × 8 /
    //     32 バイト × 8) を変えずに ARM64 では素の byte 配列に差し替える。
    let header_path = dst.join("aribb25").join("multi2_simd.h");
    // 以下のパターンは複数行にまたがるので、CRLF のままだと照合できない。
    // Windows ランナーは core.autocrlf が既定で有効でチェックアウト時に CRLF に
    // なるため、読み込んだ時点で LF に正規化しておく (MSVC は LF のソースを
    // 問題なく扱う)。b_cas_card.c 側のパターンは単一行なのでこの影響を受けない。
    let header_original = std::fs::read_to_string(&header_path)
        .expect("failed to read multi2_simd.h")
        .replace("\r\n", "\n");
    let mut header_patched = header_original.clone();

    let union_variant =
        "typedef union {\n\t__m256i key256[8];\n\t__m128i key[8];\n} MULTI2_SIMD_WORK_KEY;";
    let union_replacement = "typedef union {\n#if defined(_M_ARM64) || defined(__aarch64__)\n\tuint8_t key256[8][32];\n\tuint8_t key[8][16];\n#else\n\t__m256i key256[8];\n\t__m128i key[8];\n#endif\n} MULTI2_SIMD_WORK_KEY;";
    assert!(
        header_patched.contains(union_variant),
        "libaribb25 の MULTI2_SIMD_WORK_KEY (union 版) 宣言が想定と違う。\
         build.rs の Windows ARM64 パッチを更新すること。"
    );
    header_patched = header_patched.replacen(union_variant, union_replacement, 1);

    let struct_variant = "typedef struct {\n\t__m128i key[8];\n} MULTI2_SIMD_WORK_KEY;";
    let struct_replacement = "typedef struct {\n#if defined(_M_ARM64) || defined(__aarch64__)\n\tuint8_t key[8][16];\n#else\n\t__m128i key[8];\n#endif\n} MULTI2_SIMD_WORK_KEY;";
    assert!(
        header_patched.contains(struct_variant),
        "libaribb25 の MULTI2_SIMD_WORK_KEY (struct 版) 宣言が想定と違う。\
         build.rs の Windows ARM64 パッチを更新すること。"
    );
    header_patched = header_patched.replacen(struct_variant, struct_replacement, 1);

    assert_ne!(
        header_patched, header_original,
        "multi2_simd.h への Windows ARM64 パッチが反映されなかった"
    );
    std::fs::write(&header_path, header_patched).expect("failed to write patched multi2_simd.h");

    // 3b. multi2_simd.c は <emmintrin.h> (SSE2) を無条件 include し、SSE2/SSSE3/AVX2
    //     intrinsic を使う関数と `static __m128i` を大量に持つため ARM64 では
    //     そのままコンパイルできない。
    //
    //     ただしファイル全体を落とすと、SIMD とは無関係な鍵のバイトスワップ
    //     ヘルパまで消えてリンクが通らない。これらは `USE_MULTI2_INTRINSIC`
    //     (multi2_simd.h が無条件に #define する) 配下の multi2.c から、
    //     `ENABLE_MULTI2_SIMD` とは無関係に呼ばれる:
    //       set_system_key_with_bswap / set_data_key_with_bswap
    //     中身も `_byteswap_ulong` などの MSVC 汎用 intrinsic だけで、ARM64 でも
    //     そのままコンパイルできる。
    //
    //     そこで x86 SIMD 部分は捨て、この一群だけを upstream の実装のまま
    //     切り出して残す。B25 の鍵の並び替えに関わる箇所なので、自前で書き直さず
    //     必ず原文をそのまま使うこと。
    let source_path = dst.join("aribb25").join("multi2_simd.c");
    let source_original = std::fs::read_to_string(&source_path)
        .expect("failed to read multi2_simd.c")
        .replace("\r\n", "\n");

    // 残す範囲: 鍵ヘルパから、SIMD 実装が始まる直前まで。
    // decrypt_multi2_without_simd 以降は ENABLE_MULTI2_SIMD 配下からしか
    // 呼ばれず、__restrict 付きの SIMD 型を引数に取るので落とす。
    let keep_begin_marker = "void set_system_key_with_bswap(";
    let keep_end_marker = "void decrypt_multi2_without_simd(";

    let keep_begin = source_original.find(keep_begin_marker).expect(
        "libaribb25 の set_system_key_with_bswap 定義が見つからない。\
         build.rs の Windows ARM64 パッチを更新すること。",
    );
    let keep_end = source_original.find(keep_end_marker).expect(
        "libaribb25 の decrypt_multi2_without_simd 定義が見つからない。\
         build.rs の Windows ARM64 パッチを更新すること。",
    );
    assert!(
        keep_begin < keep_end,
        "libaribb25 の multi2_simd.c の並びが想定と違う。\
         build.rs の Windows ARM64 パッチを更新すること。"
    );

    let bswap_helpers = &source_original[keep_begin..keep_end];
    assert!(
        bswap_helpers.contains("set_system_key_with_bswap")
            && bswap_helpers.contains("set_data_key_with_bswap"),
        "libaribb25 のバイトスワップヘルパが想定の位置に無い。\
         build.rs の Windows ARM64 パッチを更新すること。"
    );

    let source_patched = format!(
        "/* Windows ARM64 向けに recisdb-proxy の b25-sys/build.rs が生成。\n\
         \x20* x86 SIMD (SSE2/SSSE3/AVX2) 実装は ARM64 でコンパイルできないため除外し、\n\
         \x20* SIMD と無関係な鍵のバイトスワップヘルパだけを upstream の実装のまま残す。\n\
         \x20*/\n\
         #include <stdlib.h>\n\
         #include <string.h>\n\
         #include \"multi2_simd.h\"\n\
         #include \"multi2_error_code.h\"\n\
         \n\
         {bswap_helpers}"
    );
    std::fs::write(&source_path, source_patched).expect("failed to write patched multi2_simd.c");

    let multi2_path = dst.join("aribb25").join("multi2.c");
    let original = std::fs::read_to_string(&multi2_path)
        .expect("failed to read multi2.c")
        .replace("\r\n", "\n");
    let round_call = "\tset_round_for_simd(val);\n";
    assert_eq!(original.matches(round_call).count(), 1);
    std::fs::write(multi2_path, original.replace(round_call, ""))
        .expect("failed to remove unused SIMD round state on ARM64");
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).expect("failed to create the patched source directory");
    for entry in std::fs::read_dir(src).expect("failed to read the libaribb25 source directory") {
        let entry = entry.expect("failed to walk the libaribb25 source directory");
        let name = entry.file_name();
        // .git は submodule のメタデータ (ファイル)。ビルドには不要。
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type().expect("file_type").is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap_or_else(|e| panic!("failed to copy {from:?}: {e}"));
        }
    }
}

#[derive(Clone)]
struct TargetVar {
    arch: Option<String>,
    env: Option<String>,
    feat: Option<String>,
    m_system: Option<String>,
    os: Option<String>,
    win: bool,
}

impl Default for TargetVar {
    fn default() -> Self {
        Self {
            arch: var("CARGO_CFG_TARGET_ARCH").ok(),
            env: var("CARGO_CFG_TARGET_ENV").ok(),
            feat: var("CARGO_CFG_TARGET_FEATURE").ok(),
            m_system: var("MSYSTEM").ok(),
            os: var("CARGO_CFG_TARGET_OS").ok(),
            win: var("CARGO_CFG_WINDOWS").is_ok(),
        }
    }
}

fn prep_cmake(cx: TargetVar) -> cmake::Config {
    let mut cm = cmake::Config::new(patched_libaribb25_dir());
    cm.very_verbose(true);
    cm.define("CMAKE_POLICY_VERSION_MINIMUM", "3.5");

    // Keep the non-MSVC build on the SSSE3 path; AVX2 dispatch is MSVC-only.
    if matches!(cx.arch, Some(ref arch) if arch == "x86_64") {
        cm.define("USE_AVX2", "OFF");
    }

    if cx.win {
        if cx.env.clone().unwrap_or_default().contains("gnullvm") {
            unimplemented!("tier3 gnullvm")
        }
        match (
            cx.env.clone().unwrap_or_default().contains("gnu"),
            cx.m_system,
        ) {
            (false, _) => {
                // Let CMake auto-detect the newest installed Visual Studio.
                // Users can still override via the CMAKE_GENERATOR env var.
                if let Ok(generator) = var("CMAKE_GENERATOR") {
                    cm.generator(generator);
                }

                // CI ではランナーに入っている MSVC ツールセットを選びたい。
                // VS 2026 (MSVC 19.51) だと libaribb25 のビルドが通らないため、
                // CMAKE_GENERATOR_TOOLSET (例: "version=14.44") を cmake の -T に渡す。
                if let Ok(toolset) = var("CMAKE_GENERATOR_TOOLSET") {
                    if !toolset.is_empty() {
                        cm.generator_toolset(toolset);
                    }
                }

                if cx.feat.clone().unwrap_or_default().contains("crt-static") {
                    cm.define("CMAKE_MSVC_RUNTIME_LIBRARY", "MultiThreaded");
                }
                if cx.arch.clone().unwrap_or_default().contains("aarch64") {
                    cm.define("USE_NEON", "ON");
                }
            }
            (true, Some(sys_name)) if sys_name.to_lowercase().contains("mingw") => {
                cm.generator("Ninja");
            }
            (true, Some(sys_name)) if sys_name.to_lowercase().contains("ucrt") => {
                cm.generator("Ninja");
            }
            (true, Some(sys_name)) => {
                panic!("target_env:={sys_name} not supported.")
            }
            (true, _) => {
                cm.generator("Ninja");
            }
        }
    }

    // Staticaly link against libaribb25.so or aribb25.lib.
    if cx.env.clone().take().unwrap_or_default().contains("gnu") {
        if cx.os.as_deref() == Some("windows") {
            println!("cargo:rustc-link-lib=static=stdc++");
        } else {
            println!("cargo:rustc-link-lib=dylib=stdc++");
        }
    }
    println!("cargo:rustc-link-lib=static=aribb25");

    #[cfg(not(debug_assertions))]
    cm.profile("Release");
    cm
}

fn main() {
    let cx = TargetVar::default();

    // Check feat
    #[cfg(all(
        feature = "prioritized_card_reader",
        any(feature = "block00cbc", feature = "block40cbc")
    ))]
    compile_error!(
        "features `crate/prioritized_card_reader` and `crate/block**cbc` are mutually exclusive"
    );

    let mut pc = pkg_config::Config::new();
    pc.statik(false);
    if cx.win {
        // The upstream install target also links standalone Windows CLI/DLL
        // targets that cannot resolve our Rust PC/SC shim. b25-sys only needs
        // the static archive, so build that target directly.
        let mut cmake = prep_cmake(cx);
        cmake.build_target("aribb25-static");
        let res = cmake.build();
        println!("cargo:rustc-link-search=native={}/build", res.display());
        println!(
            "cargo:rustc-link-search=native={}/build/Debug",
            res.display()
        );
        println!(
            "cargo:rustc-link-search=native={}/build/Release",
            res.display()
        );
        println!("cargo:rustc-link-search=native={}/lib", res.display());
        println!("cargo:rustc-link-search=native={}/lib64", res.display());
        println!("cargo:rustc-link-lib=dylib=winscard");
    } else if cx.os.clone().unwrap_or_default().contains("macos") {
        // macOS: PC/SC headers are used by cmake, but the backend is selected
        // at runtime by pcsc_shim (no PCSC.framework link here).
        // cmake's find_package(PCSC REQUIRED) in libaribb25 automatically finds
        // /System/Library/Frameworks/PCSC.framework, so no extra cmake flags are needed.
        // libaribb25 is compiled as C++; link libc++ so exception-handling and
        // operator new/delete symbols resolve on macOS.
        println!("cargo:rustc-link-lib=dylib=c++");
        let res = prep_cmake(cx).build();
        println!("cargo:rustc-link-search=native={}/lib", res.display());
        println!("cargo:rustc-link-search=native={}/lib64", res.display());
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
    } else {
        // Linux and other Unix platforms: PC/SC is NOT linked at build time.
        // src/pcsc_shim.rs defines the SCard* symbols that the statically
        // linked libaribb25 references, and dlopen()s the actual backend at
        // runtime (libpcsckai.so if present, otherwise libpcsclite.so.1).
        // libpcsclite headers (winscard.h) are still required to compile
        // libaribb25, so check for them without emitting link directives.
        let mut pc_headers = pkg_config::Config::new();
        pc_headers.cargo_metadata(false);
        if pc_headers.probe("libpcsclite").is_err() {
            panic!("libpcsclite headers not found (install libpcsclite-dev / pcsclite-devel).")
        }
        if pc.probe("libaribb25").is_err() || cfg!(feature = "prioritized_card_reader") {
            let res = prep_cmake(cx.clone()).build();
            println!("cargo:rustc-link-search=native={}/lib", res.display());
            println!("cargo:rustc-link-search=native={}/lib64", res.display());
        }
        // dlopen/dlsym for the shim live in libdl on glibc < 2.34.
        // musl and the BSDs provide them in libc, so link -ldl only on
        // glibc-flavored Linux.
        if cx.os.clone().unwrap_or_default() == "linux"
            && !cx.env.clone().unwrap_or_default().contains("musl")
        {
            println!("cargo:rustc-link-lib=dylib=dl");
        }
        // No RPATH needed: rustc-link-arg does not propagate from a library
        // crate to dependent binaries anyway, and the shim itself probes
        // executable-adjacent .so paths before the system search.
    }
}
