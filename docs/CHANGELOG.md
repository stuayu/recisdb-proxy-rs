# 変更履歴

リリースごとの利用者向けの変更点。設計の詳細は各ドキュメントを参照。

## 未リリース

### 修正

- Mirakurun 互換 API の番組表で番組 ID が重複し、EPGStation の番組表の全件更新が失敗し続けることがあった。CATV の NID 0xFFFE を別の事業者が再利用していると、同じ局 (NID・SID) に 2 つの TSID の番組が混ざっていた。`/programs`・`/events/stream`・`/programs/{id}/stream` は、`/services` に載る TSID の番組だけを扱う。もう一方の TSID の番組は Mirakurun 互換 API から見えなくなる (ダッシュボードとノード間同期には残る)。

## v0.0.1-alpha.25 (2026-12-30)

### 修正

- SDR (BT.2020) の 4K/8K 放送のプレビューが映らないことがあった。放送の情報が届く前に HLG とみなして色変換を付けていた。届くまで待ってからエンコーダーを起動する。
- 4K のプレビューが約 10 秒で打ち切られた。まれにしか届かない番組情報のストリームを ffmpeg が待ち、書き出しが止まっていた (`-max_interleave_delta` を付けた)。

## v0.0.1-alpha.24 (2026-12-30)

### 変更

- ブラウザープレビューの復号・インターレース解除・縮小・色変換・エンコードを GPU (Intel QSV / NVIDIA) で行うようにした。起動時に自動生成の引数を組み直し、手で書き換えた引数は変えない。GPU の試験変換が通らない ffmpeg では引数を変えず、ログに警告を出す。
- 4K/8K の HLG (BT.2020) は `tonemap_opencl` で SDR (BT.709) に変換する (30fps)。変換しないと色が薄くなる。
- 確認した環境は Intel UHD 630 と ffmpeg 7.1。同じ機器の ffmpeg 9.1 は GPU フィルターが動かない。NVIDIA は GTX 1660 Ti と ffmpeg 9.0 で確認した (8K も実時間)。Linux は実機未確認。
- ダッシュボードの配置崩れを直した (BonDriver の長いパスは短い名前で表示し、登録フォームは必要なときだけ開く)。
- **4K/8K の外部変換器をやめ、サーバー自身で MMT/TLV を扱う。** 外部の変換プログラムは使わず、同梱の MIT ライブラリ libaribtlv (`recisdb-proxy/vendor/aribtlv`、cargo でビルド) を使う `mmt_si` (`recisdb-proxy/src/mmt_si/`) が、番組情報 (サービス一覧・番組表) を MMT-SI から読み、TS クライアントとブラウザプレビュー向けに HEVC と AAC を MPEG-2 TS の PES へ詰め直す (再符号化はしない)。22.2ch 音声は他の音声があるときに省略し、字幕は含めない。プレビュー速度は GPU が 4K/8K の HEVC を実時間で復号できるかで決まる。TLV クライアント (Mirakurun `?format=tlv`、BonDriver クライアント INI の `RawTlv=1`) には従来どおり復号済みの MMT/TLV をそのまま配る。3 搬送波から合成した BS8K の復号器 (`[mmttlv] bond_descrambler_command`) が無い受信は映像が無く、TS 要求は 406、BonDriver の選局は拒否される。詳細: `docs/FOURK_SETUP.md`。
- **`[mmttlv]` は 2 キーのみ。** `bond_descrambler_command` / `bond_descrambler_args` (合成した BS8K の復号器) だけで、以前の変換器用キーは残っていても無視される。ドライバはダッシュボードの BonDriver ページでストリーム形式 MMT/TLV として登録する。

## v0.0.1-alpha.23 (2026-12-30)

### 追加

- **生 MMT/TLV の配信 (`format=tlv`)。** Mirakurun 互換 API の `services/{id}/stream`、`programs/{id}/stream`、`channels/{type}/{channel}/stream` に `?format=tlv` を付けると、4K チューナーが受けた生 MMT/TLV を変換前のまま `application/octet-stream` で返す。省略時・`format=ts`・未知の値は従来どおり TS。`/api/docs` に `format` (`enum: ["ts","tlv"]`) を宣言したので、EPGStation など makeding/Mirakurun と同じ取り決めのクライアントがそのまま使える。出せないときは 406 (`Requested Stream Format Unavailable`) を返し、クライアントは TS で取り直せる。詳細: `docs/FOURK_SETUP.md`「Mirakurun 互換 API で生 TLV を取る」。
  - 番組ストリーム (`programs/{id}/stream?format=tlv`) は、TS と同じ EIT[p/f] の判定で開始と終了を決め、本体だけ TLV で返す。
  - TLV はサービス単位に絞らず、多重化全体を返す。
- **ノード間の TLV 中継。** 分散ノードの他拠点のチューナーからも `format=tlv` で受けられる。リース要求と応答に `payload` (`ts` / `tlv`) を足し、TS のときは従来とまったく同じ電文を送る。旧版のノードと混在しても TS の動作は変わらず、旧版のノードに TLV を頼んだときだけ 406 になる。詳細: `docs/DISTRIBUTED_TUNER_FABRIC.md` §4.2「Raw MMT/TLV leases」。
- **BonDriver プロトコルでの生 TLV (EDCB の `.mmts` 録画)。** クライアント DLL の INI に `RawTlv=1` を書くと、4K の選局で TS に変換せず生 MMT/TLV を受け取る。`Hello` の末尾に capability (`CAP_RAW_TLV`) を足し、サーバーはそれを出したクライアントにだけ新しい `TlvData` 電文を送る。旧版のクライアント・サーバーとの組み合わせ、`RawTlv` を書かないクライアント、TS の選局は従来どおり TS。TLV は 188 バイトにそろえず、1 電文を完全な TLV パケットだけで作り、欠落の後は TLV の境界 (ヘッダが 3 個続く位置) から再開する。詳細: `docs/FOURK_SETUP.md`「BonDriver プロトコルで生 TLV を受ける」。
- **BS8K の合成を BonDriver でも (`tsmfbond:`)。** 搬送波ごとに別の BonDriver (BonDriverProxyEx 経由を含む) を開き、recisdb-proxy が 3 波を 1 本の TLV に合成する。チューナーパスは `tsmfbond:<空間>/<ch1>,<ch2>,<ch3>|<BonDriver 1>|<BonDriver 2>|<BonDriver 3>`。合成した TLV は `[mmttlv] bond_descrambler_command` (B61 の復号器) で復号してから配るか、なければ変換器の CAS で復号する (この場合は生 TLV を配らない)。搬送波が欠けて 10 秒合成できなければリーダーを止める。詳細: `docs/FOURK_SETUP.md`「BS8K を BonDriver で合成する」。
- **BS8K 合成の不具合修正 (px4daemon の空間 5 にも効く)。** ポインター 184 の先頭パケットを捨てていたため、MMTP パケットが数千個に 1 個抜けていた (音声は約 0.8%)。位相合わせで NULL 詰めの区間にだまされ、ずれた位相で同期することがあった。
- **`[mmttlv] upstream_descrambled`。** BonDriverProxyEx の B61 などで上流が復号済みの TLV を渡すとき、変換器 (dantto4k v1.0.3 以降) に CAS 関連の引数を渡さない。詳細: `docs/FOURK_SETUP.md`「B61 経路」。
- **ダッシュボードの表示。** 「接続中のクライアント」で、TLV を受けているセッションのチャンネル欄に「TLV」の札を付け、「形式」列 (`TS` / `MMT/TLV`) を足した。`GET /api/clients` に `stream_format` を足した。

### 未確認

- 実機 (PX-MLT5PE + BonDriverProxyEx) で確認したのは、BonDriver プロトコルの生 TLV (EDCB の `.mmts` 予約録画、4K と BS8K 合成) と `format=tlv` の受信。録画は 1 分まで。
- ノード間の TLV 中継は 2 拠点の実機では未確認。長時間の連続受信も未確認。
