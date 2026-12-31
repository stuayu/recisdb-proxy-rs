# BS4K / BS8K (高度BSデジタル) 対応

4K/8K 放送は MMT/TLV 多重で、MPEG-2 TS ではない。recisdb-proxy は外部の
変換プログラムを使わず、サーバー自身が MMT/TLV を扱う。

## 配信の流れ

BonDriver が MMT/TLV を受けたら、リーダーはまず同梱の `mmt_si`
(`recisdb-proxy/src/mmt_si/`) へ渡す。`mmt_si` は解析に同梱の MIT ライセンス
ライブラリ libaribtlv (`recisdb-proxy/vendor/aribtlv`) を使い、cargo でビルドする。
インストールするものはない。

- **番組情報 (サービス一覧・番組表)** は `mmt_si` が MMT-SI を読み、TS の
  PSI/SI として組み立てて、TS 用の既存の収集・スキャン経路へ渡す。
- 映像・音声の TS 詰め込みは、SI コレクター以外に TS 購読者がいる間だけ行う。
  購読者がいない間も MMT-SI の収集は続き、TS 購読が始まると PAT/PMT を出し直す。
- **TLV クライアントには、復号済みの MMT/TLV をそのまま配る。**
  Mirakurun 互換 API の `?format=tlv` と、BonDriver プロトコルの `RawTlv=1`。
- **TS クライアントとブラウザプレビューには、サーバーが HEVC と AAC を
  MPEG-2 TS の PES へ詰め直して配る** (`recisdb-proxy/src/mmt_si/mux.rs`)。
  再符号化はしない。22.2ch 音声は、他の音声トラックがあるときは出さない
  (再生側が先頭の音声しか選ばないと無音になるため)。字幕は含めない。
  プレビューでは詰め直した TS を既存のエンコーダープールへ渡すため、速度は
  エンコーダーが 4K/8K の HEVC をリアルタイムにデコードできるかで決まる
  (実機での未確認)。
- **例外:** 3 搬送波から合成した BS8K の TLV を復号する
  `[mmttlv] bond_descrambler_command` が無い場合、その受信には映像を配れる
  TS が無い。番組情報だけは組み立てられる。TS 要求は 406
  (`Requested Stream Format Unavailable`)、BonDriver の選局は拒否され、
  `format=tlv` も 406 になる。

## ドライバの登録

ダッシュボードの BonDriver ページで、ストリーム形式を **MMT/TLV (4K・8K)**
(`bon_drivers.stream_format = 'mmttlv'`) を選んで登録する。セットアップ GUI の
「BS4Kチューナーを使う」も、元の BonDriver をそのまま `mmttlv` /
`disable_b25 = true` で登録する。MMT/TLV のドライバと 4K のチャンネルは、
`disable_b25` を指定しなくても B25 (libaribb25) が自動で無効になる。
`px4daemon:` の空間 4 / 5 のように、選局ごとに TLV かどうかが変わる場合は、
選局で決めます (`bondriver::tune_delivers_tlv`)。

`[mmttlv]` には次の 2 キーしかない。以前の版の変換器用キー
(`command_path`、`boncaslink_server`、`upstream_descrambled` など) は
残っていても無視される。

```toml
[mmttlv]
bond_descrambler_command = "C:\\DTV\\BonDriver\\b61pipe.exe"
bond_descrambler_args = [] # 任意。省略時は空
```

どちらもスクランブルした合成 TLV を標準入力で受け、復号した TLV を
標準出力に出すプログラムを指定する。サーバーが TOML の値でそのまま実行する
ため、Web API からは変更できない。`tools/b61pipe` (B61Decoder.dll を使う例) を
参照。非合成の 4K 受信では使わない。

## B61 経路 (BonDriverProxyEx で復号済み TLV を受ける)

BonDriverProxyEx の B61 (復号済み TLV) を上流に置き、recisdb-proxy は
カードを一切使わない構成。未実機確認。

- クライアント側 `BonDriver_Proxy.ini`: `B61=1`、`B25=0`。
- recisdb-proxy 側: `bon_drivers.stream_format='mmttlv'` で登録する。
- `B61_STRIP_HDR` は使わない。除去すると MMTP を読めなくなる
  (`B61_STRIP=1` の Null 除去は使える)。
- 上流で復号されていない TLV をこの経路に流すと、警告なしで再生できない TS
  になる。B25=0 を必ず守る。

### ensei (PX-MLT5PE + BonDriverProxyEx) での 4K の上流設定

- **BonDriverProxyEx (1192) は変更しない。** `B61=1`・`B61_STRIP=1`・`B25=1`
  のまま。B61/B25 はクライアントの要求ビットとサーバーの設定の両方が立った
  ときだけ掛かる (`BonDriverProxyEx.cpp` の `eDesireToUseB61`)。
  - 今の `BonDriver\BonDriver_NetworkProxy_1192` (`B25=1`、`B61=0`):
    地デジ・BS・CS・CATV の TS 用。そのまま。
  - 追加 `BonDriver\BonDriver_NetworkProxy_1192_4K` (同じ DLL の複製、
    INI は `B25=0`、`B61=1`、`ADDRESS=127.0.0.1`、`PORT=1192`、
    `BONDRIVER=PX-MLT`): 4K 用。`bon_drivers.stream_format='mmttlv'` で登録する。
  - 1 本で B25 と B61 を両方立てると、TS の選局にも B61 が掛かるか、
    TLV に B25 が掛かる。ProxyEx の B25/B61 は同じチューナー・チャンネルで
    最初に TsReader を作ったクライアントの要求で決まるので、用途ごとに
    DLL を分ける。
  - 配置済みの `BonDriver_NetworkProxy_1192.dll` は B61 の要求ビットに対応した版
    (DLL 内に `B61` の設定名がある)。
- **4K の選局先。** PX-MLT の ISDB-C 空間 (本番 ChSet
  `BonDriver_PX4-C.ChSet.txt`) の UHF 32〜35ch の `TS0` (`32Ch/TS0` など)。
  この BonDriver は TSMF の TLV ストリームを TLV に組み直して出す。

## BonDriver プロトコルで生 TLV を受ける (EDCB、`RawTlv=1`)

EDCB など BonDriver_NetworkProxy (このリポジトリのクライアント DLL) を使う
クライアントも、4K を TS にせず生 MMT/TLV で受け取れる。EDCB は受けた
バイト列を `CTlvAlign` で TLV と判定し、`.mmts` として録画する
(stuayu 版 EDCB の `BonCtrl/BonCtrl.cpp` `RecvCallback`)。

- クライアント DLL の INI の `[Server]` に `RawTlv = 1` を書く
  (環境変数 `BONDRIVER_PROXY_RAW_TLV`)。既定は 0。TS しか扱えない TVTest
  などでは書かない。
- DLL は `Hello` の末尾の capability に `CAP_RAW_TLV` (bit0) を立てる。
  サーバーは、そのクライアントが **TLV を出す選局**
  (`SharedTuner::delivers_tlv`) をしたときだけ、新しい電文 `TlvData` (0x0308)
  で生 TLV を送る。それ以外は従来どおり `TsData` の TS。
- サーバーは TLV を 188 バイトにそろえない。`TlvPacketizer` で、セッションの
  開始・取りこぼし (Lagged)・選局の切り替えのたびに TLV の境界 (ヘッダが
  長さどおり 3 個続く位置) から始め、1 電文を完全な TLV パケットだけで作る。
  電文が丸ごと落ちても、受け側でパケットが途中で切れない。
  - サービスフィルタ (`ServiceFilter=single`)、TS の品質集計、tsreplace は
    TLV には掛けない。RECORD の扱い (Lagged や送出キュー詰まりで切断) は
    TS と同じ。
  - ダッシュボードの「形式」は `MMT/TLV` になる。
- DLL はリングバッファを TLV モードにする。入りきらない電文は部分的に書かずに
  丸ごと捨て、その後と `PurgeStream` の後は TLV の境界が見つかるまで書き込みを
  保留する。TLV モードでは、消費側で古いデータを飛ばす処理 (near-live への
  復帰) をしない。`GetTsStream` は 188 の倍数に丸めない。
- EDCB 側は `RawTlv=1` の BonDriver_NetworkProxy で recisdb-proxy に
  つなぐ。
- 他ノード経由 (分散ノードのリース) の選局では、BonDriver プロトコルでは
  TS のまま (未対応)。

## Mirakurun 互換 API で生 TLV を取る (`format=tlv`)

`GET /services/{id}/stream`、`GET /programs/{id}/stream`、
`GET /channels/{type}/{channel}/stream` はクエリ `format=ts|tlv` を受ける。
未指定・`ts`・未知の値は TS (従来どおり)。`format=tlv` は生 MMT/TLV を
`application/octet-stream` で返す。

- `format=tlv` の応答は **TLV 全体** で、サービス単位の抽出はしない。
  多重化内の全サービスを含む。TS の `services/{id}/stream` が行うサービス
  絞り込み (`TsServiceFilter`) は TLV には効かない。
- `programs/{id}/stream?format=tlv` は、TS と同じ EIT[p/f] の門
  (`ProgramGate`) で開始と終了を決める。門は同じ受信の詰め直し TS
  (`mmt_si` の出力) から読む。門用に他ノードから TS のリースをもう 1 本開く
  場合もある (未実機確認)。
- 他ノード経由 (分散ノード) でも TLV を中継できる。仕組みと旧版ノードとの
  混在は `docs/DISTRIBUTED_TUNER_FABRIC.md` §4.2「Raw MMT/TLV leases」。
- 406 (`Requested Stream Format Unavailable`) の条件:
  選ばれたローカルのチューナーが TLV を出さない (復号器の無い合成受信を含む) /
  ローカルが取れず、他ノードが TLV を出せなかった (旧版ノード、相手の
  チューナーが TS など) / 他ノードからの番組ストリームで門用の TS リースが
  開けなかった。
- `/api/docs` では `format` を `enum: ["ts", "tlv"]` で宣言する
  (3 つのストリームすべて)。
- ダッシュボードの「接続中のクライアント」では、TLV のセッションの
  チャンネル欄に「TLV」の札が付き、「形式」列が `MMT/TLV` になる。
  `GET /api/clients` の各要素の `stream_format` は `"ts"` か `"tlv"`。

## BS8K を BonDriver で合成する (`tsmfbond:`、Windows / BonDriverProxyEx 経由)

px4daemon 以外の環境 (Windows の BonDriver、BonDriverProxyEx 経由) では、
搬送波ごとに別の BonDriver を開き、recisdb-proxy が合成する。

- **チューナーパス:** `tsmfbond:<空間>/<ch1>,<ch2>,<ch3>|<BonDriver 1>|<BonDriver 2>|<BonDriver 3>`
  を `bon_drivers.dll_path` に登録する。ダッシュボードでは「BonDriver」タブの
  「＋ BS8K合成」から、空間と搬送波ごとのチャンネル・DLL パスを入力すれば
  この形式の文字列を組み立てて保存する (形式が崩れたパスは登録時に 400 になる)。
  - `<空間>/<chN>` は N 本目の BonDriver で選局する空間・チャンネルの番号。
    各チャンネルは **TSMF ヘッダーを含む全スロットをそのまま出すもの** で
    なければならない (TSMF の TS 選択や TLV への組み直しをすると合成できない)。
    並べる順は問わない (TSMF ヘッダーの `carrier_sequence` で並べ直す)。
  - BonDriver は搬送波ごとに別のファイル (DLL の複製) にする。同じ DLL を
    2 回読み込むと同じモジュールになり、インスタンスを共有する BonDriver が
    あるため。
  - このドライバは空間 0・チャンネル 0 (`BS8K`) だけを持つ。
    `stream_format` は自動で TLV 扱いになる (`bondriver::tune_delivers_tlv`)。
    スキャンも同じ経路で SDT を取る。
- **合成:** `bondriver/bonded.rs` の `BondedSource` が各 BonDriver を読み、
  `tsmf_bond.rs` の合成器に受信時刻付きで渡す。選局時に各搬送波の TSMF
  ヘッダーを読み、群・搬送波数・順序がそろわなければ「Channel not available」
  で失敗する。
- **搬送波が欠けたとき:** 合成は全搬送波がそろわないと出力しない。全搬送波が
  無入力の場合を含め、10 秒間 TLV が出なければ合成器の位相を取り直し、さらに 10 秒間
  出力が戻らなければ読み出しをエラーにしてリーダーを止める。初回出力前は
  20 秒で取り直し、さらに 10 秒待つ。出力が戻れば取り直し回数はリセットする。
  無受信監視も合成時はこの猶予を確保し、初回は選局完了後から数える。
  合成 TLV が流れ続けても変換後の出力が止まる場合は無受信監視で停止する。
  ログには入力が少ない搬送波の番号と、各搬送波の有効
  ヘッダー数、完成・不完全フレーム数、上限超過で破棄したフレーム数、パケット
  境界の喪失回数、待機フレーム数を出す。入力があっても有効ヘッダーや完成
  フレームが増えない場合と、フレームが溜まって合成できない場合を切り分ける。
  エラー後はリーダーを終了し、次の選局要求で取り直す。黙って空のまま録画を続けない。
- **復号:** 合成した TLV は受信機側で復号されていない。B61 は TLV を入力に
  とるので、1 波ずつでは掛けられない (BonDriverProxyEx の B61 は使えない)。
  合成の後で `[mmttlv] bond_descrambler_command` の復号器 (stdin の TLV を
  復号して stdout に出すもの) に通してから配る。設定が無い場合は「配信の流れ」
  の例外のとおり、映像は出ない。B61Decoder.dll を使う例は `tools/b61pipe`。
- **チューナーの数:** 1 選局で物理チューナーを搬送波の数 (3) だけ使う。
  recisdb-proxy は合成ドライバを 1 本のドライバとして数えるので、同じ
  チューナーを使う他のドライバと合わせて物理チューナーの数を超えないよう、
  `max_instances` を決める (超えると選局が失敗する)。
- **ensei での前提 (未実機確認):** 本番の BonDriver_PX-MLT (旧版) の ChSet は
  常に TSMF の TS 番号を持つため、全スロットを出せない。新しい px4_drv
  (TSMF の項目を書かない ChSet 行で全スロットを出す版、
  `C:\DTV\test-maccore` の DLL と DriverHost) と、569/575/581 MHz の行
  (`b29	0	0	79	0	569000	0	256` など) が要る。DriverHost の
  `DiscardTsmfHeaderPackets` は使わない (ヘッダーを捨てると合成できない)。
  BonDriverProxyEx 経由にするなら、クライアント DLL は `B25=0`、`B61=0`
  にする。

## macOS の CATV (ISDB-C / TSMF / 生TLV)

`px4daemon:` バックエンドは DriverHost_PX4 の ISDB-C 対応を利用する。
物理チューニング空間 3 は `CATV`、channel 0〜50 は C13〜C63、51〜100 は
UHF 帯の U13〜U62 (中心 473 MHz から 6 MHz 間隔、補正なし) です。空間 4 は
`CATV-TLV` で、空間 3 と同じ周波数を TSMF Relative stream 0 の生 TLV として
選局します。既存の空間 0 (GR)、1 (BS)、2 (CS) の番号は変更しません。
C13〜C22 は物理 ch 3〜12、C23〜C63 は物理 ch 22〜62 に対応します。
中心周波数は `93000 + 物理ch × 6000` kHz (物理 ch 12 のみ +2000 kHz) に、
px4_drv の `winusb/pkg/BonDriver_PX4/BonDriver_PX4-C.ChSet.txt` の CATV 空間の
第7項目を既定の補正として加えます。回線に合わせて `+coffset` で上書きできます
(`+coffset` は C13〜C63 だけに掛かり、UHF 帯には掛かりません)。

パスは `px4daemon:<受信機index|any>[+接尾辞…][@制御ソケット]` です。
接尾辞は順不同で併用でき、未知の接尾辞・不正値・重複指定はエラーになります。

| 接尾辞 | 意味 |
|---|---|
| `+lnb` | ISDB-S 選局時だけ LNB 給電を有効化 |
| `+tsmf=0`〜`+tsmf=14` | CATV 選局で TSMF の Relative stream を選択 (slot offset は 0) |
| `+tlv` | 旧方式。空間 3 自体を生 TLV にする。空間 0〜2 はチャンネルを列挙せず、空間 4 も出さない。新規登録では使わず、空間 4 を使う |
| `+qam=64` / `+qam=256` | CATV の変調方式を固定。省略時は空間 3 は自動判定、空間 4 は 256QAM |
| `+coffset=-275` | CATV 全チャンネルで使う固定周波数補正 (符号付き kHz) |
| `+j83b` | 空間 3 を J.83 Annex B の配置 (93.25 MHz から 6.5 MHz 間隔、77 波) にする。実験的・未検証 |

`+tlv` は生 TLV を返すため、`bon_drivers.stream_format='mmttlv'` で登録します。
空間 4 は選局ごとに TLV かどうかが決まり、ドライバの `stream_format` は
`ts` のままでも受信できます (下記「1台の受信機で通常 TS と 4K を切り替える」)。

### CATV の搬送波の性質

CATV には性質の違う搬送波が混在し、1つの受信機パスでは全部を読めません。
PX-MLT5PE と J:COM の回線で C13〜C63 を掃引した結果は次のとおりです
(51ch 中 34ch がロック)。

| 搬送波 | `px4daemon:N` (`+tsmf` なし) | `px4daemon:N+tsmf=0` |
|---|---|---|
| 地デジ再送信・単一TSの BS トラモジ | 読める | 読める |
| 多チャンネル (NID `0xFFFE`、1搬送波に 2〜6 サービス) | 読める | **TS が出ない** |
| TSMF 多重の BS トラモジ (この回線では C19・C60) | **NID を確定できない** | 読める |
| 生TLV (この回線では C22) | TS として読めない (空間 4 または `+tlv` と `stream_format='mmttlv'` が要る) | 同左 |

全局を拾うには、`+tsmf` なしの系統と `+tsmf=0` の系統を別々に登録して
スキャンします。`+tsmf=1` 以降は、この回線ではどの搬送波も空でした
(回線によって異なります)。

`+tsmf` なしで TSMF 多重の搬送波を読むと、複数 TS の PSI が混ざって NIT が
組み上がらず、NID を確定できません。スキャナは **NID を確定できなかった
搬送波のサービスを登録しません** (物理チャンネルの行だけ残します)。以前は
`nid=0` の行として登録され、放送種別の分類も EPG の突き合わせもできず、
EPG スケジューラが存在しない mux を選局しに行っていました。既に入っている
`nid=0` の行は EPG の巡回対象から外れますが、行自体は残ります。その搬送波を
`+tsmf=N` の系統で再スキャンしても、別ドライバの行なので消えません。
不要なら該当ドライバの行を削除してください。

回線の中身は診断テストで確認できます。全チャンネルの選局結果・ロック・C/N・
2秒間の受信量・PID の内訳を出します。

```bash
PX4_TEST_SWEEP_RECEIVER=px4daemon:4 \
  cargo test -p recisdb-proxy --lib hardware_catv_sweep -- --ignored --nocapture --test-threads=1
```

`PX4_TEST_SWEEP_CHANNELS=6,47` のように対象を絞れます。実機テストは同じ
受信系統を掴むので、複数を同時に走らせると `Operation already in progress`
で失敗します。`--test-threads=1` を付けてください。

### 1台の受信機で通常 TS と 4K を切り替える

現在は **1つのドライバ (`+tlv` なし) で両方を扱えます**。

- 空間 3 (`CATV`): 通常の ISDB-C TS。C13〜C63 と UHF 帯 U13〜U62
- 空間 4 (`CATV-TLV`): 同じ周波数を TSMF Relative stream 0 の生 TLV として
  選局 (256QAM 固定)

TS か TLV かはドライバではなく選局ごとに決めます
(`bondriver::tune_delivers_tlv`)。空間 4 の選局では `mmt_si` が番組情報と
詰め直し TS を作り、B25 を止めます。スキャンも空間 4 だけ `mmt_si` を
通します。ドライバの `stream_format` は `ts` のままです。

登録例 (この回線は全搬送波が 256QAM なので固定し、QAM 自動判定の時間を
省いています):

```text
px4daemon:any+qam=256@<制御ソケット>   stream_format=ts  disable_b25=false
```

CAS は放送ごとに分かれます。

| 選局 | 復号 |
|---|---|
| 空間 0〜3 の TS (地デジ・BS・CS・CATV) | libaribb25。カードは NID ごとの読み取り装置表 (`boncaslink_network_readers`) で選び、未登録の NID は既定のカード (B-CAS。XIT-SQR100 内蔵スロット) |
| 空間 3 の TS 形式 4K (NID `0xFFF7`、ショップチャンネル4K など) | libaribb25。上の表で `0xFFF7` を ACAS の BonCasLink に向ける |
| 空間 4 の TLV (BS4K) | `mmt_si` が番組情報と詰め直し TS を作る。カードは使わない |

既定のカード (カードリーダー未選択時) は、設定した BonCasLink
(`[b25] boncaslink_server`) → ローカルの PC/SC → PX4 内蔵カード → NID 専用の
BonCasLink の順に試します。以前は NID 専用に登録した BonCasLink (この環境では
`0xFFF7` 用の ACAS) が先頭に並び、地デジ・BS・CS の ECM まで ACAS へ送られて
約95%がスクランブルのままでした (`b25-sys` の `prepend_reader` /
`merge_px4_readers`)。

ドライバの `disable_b25` は TS 側にも効くため、統合したドライバでは `false`
にします。4K (NID `0x000B`/`0x000C`) と空間 4 は `b25_enabled_for` で B25 を通らない
ので、`disable_b25` で止める必要はありません。

空間 4 のスキャンはロックした搬送波を全部回ります。TS だけの搬送波で待たない
よう、次のように打ち切ります。

- TLV の選局で 4 秒間 1 バイトも来ない (TSMF でない搬送波) — 以前は 10 秒
- 来たデータが 188 バイト周期の `0x47` (TS 形式の TSMF) — 即座に打ち切り、
  再試行しない

スキャンの時間上限は `scan_timeout_secs` (既定 900 秒) と「チャンネル数 ×
12秒」の大きい方です。GR + BS + CS + CATV 101 + CATV-TLV 101 の 276
チャンネルでは約 55 分になります。上限はチャンネルの間で判定し、上限までに
見つかった分は登録します。

### BS8K (複数搬送波の合成)

BS8K は 1 波 (256QAM 約 38 Mbps) に収まらないため、ケーブルでは 3 波に
分けて送られる (この環境では 569 / 575 / 581 MHz)。各波は拡張 TSMF で、
ヘッダーの拡張領域で次を見分ける。

- **群:** `group_id` (8)、`number_of_carriers` (3)、`carrier_sequence` (1〜3)
- **フレーム位置:** 4フレームで1周する `frame_position`

合成の規則は情報通信審議会 放送システム委員会の報告
(「ケーブルテレビにおける超高精細度テレビジョン放送の導入に関する伝送方式の
高度化提案」4.7 節) による: 各波のスーパーフレーム (4フレーム) の先頭をそろえ、
同じスロット番号を第1→第2→第3の順に1つずつ取る。1波だけを見ると、
7スロットにまたがる TLV が 2,566 件中 6 件しかつながらない。スロット単位で
波をまたいでいるため、1台のチューナーでは受信できない。

**実装:**

- **px4_drv:** `TSMF_MODE=2` で、受信機が TSMF ヘッダーと NULL を含む全スロットを
  そのまま出す (`ReceiverBase::StreamBuffer::SetRawPassthrough`)。
- **recisdb-proxy:** 空間 5 `CATV-8K` を新設した。チャンネルは群の第1搬送波の
  周波数 (BS8K は U29)。
- **選局の流れ:** 第1搬送波を受信してヘッダーを読み、±60 MHz の範囲で同じ群の
  残りの波を別の受信機で探し、見つけた周波数を覚えておく。`bondriver/tsmf_bond.rs`
  で合成し、復号器があれば通してから `mmt_si` へ渡す。
- **位相合わせ:** 受信機ごとにデータの届く時刻がずれる。`frame_position` は
  0〜3 しかなく 4フレーム単位のずれを区別できないため、候補の組み合わせごとに
  合成して、TLV の長さと次の TLV の開始位置が合う割合で選ぶ。どれかの波で
  データが欠けたとき、または TLV が半分以上壊れたときは合わせ直す。
- **スキャンでの扱い:** 第2・第3搬送波 (U30・U31) と、TSMF でない波は
  「チャンネルではない」として扱う。

**必要なもの:** 同じ DriverHost_PX4 に ISDB-C を受信できる受信機が 3 つ。
XIT-SQR100 (1つ) だけでは、選局時に「3-carrier group needs 3 free ISDB-C
receivers」で失敗する。PX-MLT5PE (5つ) を接続すると受信できる見込み。
合成した 8K の TLV を録画したファイルでは、`mmt_si` の詰め直し TS を
ffmpeg で再生できることを確認した (7680x4320 HEVC)。稼働中のサーバーでの
配信とプレビューの速度は未確認。

**確認済み:**

- 合成器の単体テスト: 3波で受信開始のずれが異なる場合に、元の TLV と 1 バイトも
  違わない。途中でデータが欠けた後も合わせ直す。
- 実機 (XIT-SQR100): 569 MHz を「群8の第1搬送波 (3波)」と判定した。575 MHz を
  「第2搬送波なのでチャンネルではない」と判定した。

**2026-12-30 の修正 (実データで見つけた 2 件):**

- **ポインター 184 の先頭パケット。** 前の TLV がパケットの終わりでちょうど
  終わると、そのパケットは「ポインター 184」の先頭パケットになる (次の TLV は
  次のパケットの先頭から始まる)。以前の合成器はこれを壊れたパケットとして捨て、
  前の TLV を丸ごと落としていた。PX-MLT5PE で 30 秒受けた 3 波では、MMTP の
  欠落が HEVC 37 件 (20 万 8 千件中)、音声 11 件 (1,394 件中) あり、修正後は
  すべての PID で 0 件になった。1 波から TLV を取り出す px4_drv の `tsmf.c`
  (`tsmf_extract_tlv`) と `ReceiverBase::StreamBuffer::TsmfExtractTlvPacket` も
  `start >= 188` で捨てている。4K でも同じ欠落が起きうる (未確認)。
- **位相合わせの誤判定。** BS8K の TLV は NULL TLV でパケットの終わりまで
  詰めることが多く、「ポインター 0 の位置への到着」は位相がずれていても起きる。
  ずれた組み合わせが「良 1109・悪 64」の点を取って同期し、TLV が半分以上壊れて
  合わせ直す、を繰り返していた (21 秒で 3 回、出力が約 1 割欠けた)。
  ポインター 0 への到着は数えないようにした。

**ハードウェア試験:**
`PX4_TEST_BOND_RECEIVER=px4daemon:any+qam=256@<ctrl socket> cargo test --lib hardware_bs8k -- --ignored --nocapture`

空間 5 を追加したことで、空間の列挙が変わった。`.ch2` / ChSet を使う
クライアントは再生成が必要。

### J.83 Annex B (px4_drv の実験機能、未検証)

px4_drv は `DriverHost_PX4.ini` の `ExperimentalJ83B=true` で、ISDB-C の選局を
J.83 Annex B (256QAM / 5.6 Msps) に置き換えます。**J.83B の信号がある環境では、
px4_drv・recisdb-proxy とも未検証です。** px4_drv の版によっては C/N を取得
できません。recisdb-proxy はこれを「信号なし」と区別し、復調器がロックを
報告していれば信号強度なしでチャンネルスキャンを続けます (以前は 0.0 dB を
「弱すぎる」と判定して全チャンネルを捨て、1局も登録できませんでした)。
その版ではダッシュボードの信号強度は 0.0 dB のままです。px4_drv の
`ede6cc1` 以降は ISDB-C と同じ推定値を返します。

- **この区別ができるのは `px4daemon:` バックエンド (macOS) だけです。**
  Windows の BonDriver は「測れない」と「信号なし」をどちらも 0 で返すため、
  同じ判定ができません。Windows では px4_drv を C/N を返す版へ更新してください。
- **搬送波は C チャンネル (6 MHz 間隔) に乗りません。** スカパー!プレミアム
  サービス光は 93.25 MHz から 6.5 MHz 間隔で、`px4daemon:` の CATV 空間
  (C13〜C63 固定) では選局できません。Windows の BonDriver は ChSet に中心
  周波数を直接書けます (px4_drv に定義ファイルを同梱)。`px4daemon:` では
  受信機パスに `+j83b` を付けると、空間 3 が CATV ではなく J.83B の配置
  (`H01`〜`H77`、channel 0〜76 = 93250 + 6500 × channel kHz) になります。
  例: `px4daemon:3+j83b`。`+lnb` 以外の接尾辞 (`+tsmf` / `+tlv` / `+qam` /
  `+coffset`) とは併用できません。デーモン側で `ExperimentalJ83B=true` に
  していないと、ISDB-C として選局されロックしません。周波数がデーモンへ正しく
  渡ることは実機で確認していますが、J.83B の信号でのロックは未検証です。
- **`+tsmf=N` / `+tlv` は使えません。** J.83B は TSMF を使わないので、px4_drv は
  TSMF 指定つきの選局を拒否します (選局エラーになります)。`+tsmf` なしの
  系統で登録してください。

通常の CATV スキャンは C13〜C63 の全 51 チャンネルを対象とします。
`+j83b` の空間 3 は H01〜H77 の 77 波を対象とします。daemon の
`ExperimentalJ83B=true` はその PX-MLT デバイス上の ISDB-C 選局すべてに
効くため、CATV トラモジ用と J.83B 用でデバイスを分けてください。同じ
デバイスで `px4daemon:N` と `px4daemon:M+j83b` を併用すると、CATV 側の
スキャンは 0 件になります。物理空間 0〜2 の番号は保持されますが、スキャンで
DB に局が増えると、クライアント向け仮想インデックスが変わる場合があります。
スキャン後は TVTest の `.ch2` / EDCB の ChSet を再生成してください。

実機テストは通常の `cargo test` では実行されません。CATV 信号とデーモンがある
環境で、対象だけを明示して実行してください。

```bash
cargo test -p recisdb-proxy hardware_catv_c13_streams_ts -- --ignored --nocapture
cargo test -p recisdb-proxy hardware_catv_c22_streams_contiguous_tlv -- --ignored --nocapture
```

`PX4_TEST_CATV_RECEIVER` (既定 `px4daemon:any`) と `PX4_TEST_TLV_RECEIVER`
(既定 `px4daemon:any+tlv`) で受信機パスを変更できます。
C13 テストは TS の同期と TEI、C22 テストは 0x7F 同期と長さフィールドを使い、
読み取りチャンクを跨いでも連続した TLV パケット境界が保たれることを確認します。

## ブラウザープレビューの GPU 処理

プレビューは復号からエンコードまで GPU で行います。ffmpeg には `vpp_qsv` (Intel) か `scale_cuda` (NVIDIA) と、HLG の色変換に使う `tonemap_opencl` が必要です。`preview.command_path` の ffmpeg で試験変換が通らないと、引数は組み直されず、ログに警告が出ます。

Intel UHD 630 の実測は次のとおりです (ffmpeg 7.1、出力 720p)。

- 4K: 30fps で実時間。
- 8K: 復号が約 34fps のため実時間に届かない。8K をプレビューするサーバーには、より新しい GPU が必要。

NVIDIA と Intel の両方がある機器では、4K/8K は NVIDIA を使います。GTX 1660 Ti と ffmpeg 9.0 の実測 (出力 720p、30fps) は、色変換込みで 4K が実時間の約 1.8 倍、8K が約 1.7 倍でした。同じ機器の UHD 730 は、8K の色変換込みで約 0.87 倍です。
