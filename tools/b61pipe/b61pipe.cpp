// b61pipe: 標準入力の TLV/MMTS を B61Decoder.dll で復号し、標準出力へ書く (recisdb-proxy の
// [mmttlv] bond_descrambler_command 用)。B61Decoder.dll は exe と同じフォルダから読む。
// 統計は終了時に標準エラーへ件数だけを出す (鍵・カードの情報は出さない)。
#include <windows.h>
#include <stdio.h>
#include <io.h>
#include <fcntl.h>
#include <vector>
#include "IB61Decoder.h"

static bool write_all(const BYTE *p, DWORD n) {
    while (n) {
        size_t w = fwrite(p, 1, n, stdout);
        if (!w) return false;
        p += w; n -= (DWORD)w;
    }
    return fflush(stdout) == 0;
}

int wmain(int argc, wchar_t **argv) {
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
    wchar_t dir[MAX_PATH]; DWORD len = GetModuleFileNameW(nullptr, dir, MAX_PATH);
    if (!len || len >= MAX_PATH) return 3;
    for (wchar_t *p = dir + len; p > dir; --p) if (*p == L'\\') { *p = 0; break; }
    SetDllDirectoryW(dir);
    wchar_t dll[MAX_PATH]; swprintf_s(dll, L"%ls\\B61Decoder.dll", dir);
    HMODULE m = LoadLibraryW(dll);
    if (!m) { fprintf(stderr, "b61pipe: cannot load B61Decoder.dll (%lu)\n", GetLastError()); return 3; }
    auto create = (IB61Decoder *(*)())GetProcAddress(m, "CreateB61Decoder");
    IB61Decoder2 *d = create ? dynamic_cast<IB61Decoder2 *>(create()) : nullptr;
    if (!d) { fprintf(stderr, "b61pipe: CreateB61Decoder failed\n"); return 4; }
    if (!d->Initialize()) { fprintf(stderr, "b61pipe: Initialize failed\n"); d->Release(); return 5; }
    d->SetStripNullPacket(argc > 1 && !wcscmp(argv[1], L"--strip-null"));
    std::vector<BYTE> buf(1 << 16);
    int rc = 0;
    for (;;) {
        size_t n = fread(buf.data(), 1, buf.size(), stdin);
        if (!n) break;
        BYTE *p = nullptr; DWORD sz = 0;
        d->Decode(buf.data(), (DWORD)n, &p, &sz);
        if (p && sz && !write_all(p, sz)) { rc = 6; break; }
    }
    if (!rc) { BYTE *p = nullptr; DWORD sz = 0; d->Flush(&p, &sz); if (p && sz) write_all(p, sz); }
    fprintf(stderr, "b61pipe: in_pkts=%lu out_pkts=%lu format_err=%lu scrambled=%lu ecm=%lu\n",
        d->GetInputPacketNum(), d->GetOutputPacketNum(), d->GetFormatErrNum(), d->GetScramblePacketNum(), d->GetEcmProcessNum());
    d->Release(); FreeLibrary(m);
    return rc;
}
