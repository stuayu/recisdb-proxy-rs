# b61pipe

標準入力の MMT/TLV を `B61Decoder.dll` で復号して標準出力へ書く補助プログラムです。
recisdb-proxy の `[mmttlv] bond_descrambler_command` に指定し、BS8K の搬送波を合成した後の
ストリームを復号します。合成前の各搬送波は単独で復号できないためです。

## ビルド

`IB61Decoder.h` と `B61Decoder.dll` は [stuayu/B61Decoder](https://github.com/stuayu/B61Decoder) のものを使います。
このリポジトリには含めていません。

```sh
x86_64-w64-mingw32-g++ -std=c++17 -O2 -static -municode -DUNICODE -D_UNICODE \
  -I <B61Decoder>/native b61pipe.cpp -o b61pipe.exe
```

`b61pipe.exe` と同じフォルダに `B61Decoder.dll` と、カードの接続方法に応じた
`winscard.dll` / `winscard.ini` を置きます。引数 `--strip-null` で null パケットを除きます。
終了時の標準エラー出力はパケット数などの件数だけです。
