# BS4K (高度BSデジタル) 対応

## 方式: 生MMT/TLV方式とBonDriverラッパー方式

4K放送は MMT/TLV 多重で、MPEG-2 TS ではない。recisdb-proxy のパイプライン
(TS解析・EPG・ロゴ・チャンネル列挙・録画・全セッション) はすべて TS 前提なので、
**TS に変換してから broadcast に流す**。

```mermaid
flowchart LR
    T4K["4Kチューナー"] -->|"生MMT/TLV"| BD4["BonDriver<br/>BDA 等"]
    TTS["地デジ / BS / CS<br/>チューナー"] -->|"MPEG-2 TS"| BDT["BonDriver"]

    BD4 --> RD
    BDT --> RD

    RD["SharedTuner リーダー<br/>tuner/shared.rs"]
    RD <-->|"stdin / stdout"| CONV["dantto4k 子プロセス<br/>tuner/mmt_pipe.rs<br/>MMT/TLV→TS + ACAS復号"]

    RD -->|"MPEG-2 TS"| BC["broadcast<br/>容量4096"]
    BC --> SI["SI収集<br/>EPG / ロゴ"]
    BC --> SES["各セッション<br/>プリフィル → 188境界整列<br/>→ バイト予算で送出"]
    SES --> CL["TVTest / EPGStation / 録画"]
```

4K以外の経路は一切変わらない。変換器が挟まるのは
`stream_format = 'mmttlv'` のドライバだけ。

実機の `BonDriver_dantto4k.dll` は `stream_format = 'ts'` で登録され、BonDriver内部で
MMT/TLVをTSへ変換するラッパー方式で動作している。実測ではBS日テレ4K、BS朝日4K、
BS-TBS 4K、BSテレ東4K、BSフジ4KでNID=0x000BとSID/TSID/SDTを取得できた。
この構成では `MmtPipe` は通らず、`[mmttlv]` の外部変換器設定も使わない。

ラッパー方式では `stream_format = 'ts'` は通常TSと同じ扱いになる。SI取得に失敗した
チャンネルは4Kと自動判定できないため、既に復号済みのラッパーなら `disable_b25 = true`
をドライバ単位で設定する。設定変更後はリーダーを再起動し、検証後に元へ戻す。

変換器は [dantto4k](https://github.com/nekohkr/dantto4k) (Apache-2.0) の CLI。

### 変換器には修正が要る

素の dantto4k は連続した入力を受け取れない。ソース (`src/dantto4k.cpp`) を読んで
原因を特定し、上流に出せる形で修正した (`~/prog/dantto4k`)。

**修正前の問題**

- **シーク不可の入力を受け付けない。** 進捗表示用に `tellg` / `seekg` で入力サイズを
  取る。名前付きパイプや FIFO はシークできないので failbit が立ち、以後の `read` は
  何も読まず `gcount()` が 0 を返し続ける。`eof()` にもならないので終了判定にも
  掛からず、プロセスは生きたまま何も変換しない。**`--no-progress` を付けても
  このシークは実行される**
- **5MB 単位のブロッキング読み。** `istream::read` は EOF 以外では要求サイズが
  揃うまで返らない。13.6Mbps の生ストリームでは 5MB 溜まるまで約3秒、何も変換
  しない
- **終端判定が `gcount() == 0 && eof()`。** 短い読み込みは eofbit と同時に failbit を
  立て、failbit が立つと以後の `read()` は何もしない。最後の端数チャンクの後に
  無言で止まる

FIFO で実測した結果 (修正前 → 修正後): `tellg()` が `-1` → 正常、ストリーム状態が
`fail` → `good`、読めたバイト数が **0 → 300,000**。

**修正内容** (`~/prog/dantto4k` の `545acd4`、38行追加/7行削除)

- サイズ取得は `--no-progress` のときは行わず、失敗しても `clear()` で復帰する
- 読み込み単位を 64KB にする。ファイル入力は一瞬で埋まるので影響なし
- 終端判定を `eof()` だけで行い、状態を `clear()` する

**この修正を入れた変換器が必要。** 素のビルドでは標準入力から何も読まないため、
`MmtPipe` の停滞検出がエラーを出して止まる。

**2026-10-29 に追加した修正** (`target/work/dantto4k` の作業ツリー、未コミット)。
いずれも受信エラーや TLV 以外のデータが混ざった入力で再現した。

- **64KB 読みと最大 65,539 バイトの TLV の組み合わせで無限ループ。** 長い TLV (壊れた
  ヘッダーを含む) がバッファ先頭に来ると、消費 0 のまま追加読み込みもせず CPU 100% で
  回り続けた。消費できなかったときは次の読み込みを強制する (`dantto4k.cpp`)
- **8バイト以下の暗号化 MMTP ペイロードで範囲外アクセス** (SIGBUS)。復号長
  `size - 8` が負になっていた。8バイト以下は復号しない (`acasHandler.cpp`)
- **MPT から消えたストリームの削除で `end()` を参照** (`processMmtPackageTable`)
- **解析中の `std::out_of_range` が捕捉されずプロセスが終了。** TLV 1個の処理を
  try/catch で囲み、その TLV だけ捨てる。ECM 処理スレッドも同様 (統計に `Malformed`)
- Makefile にヘッダー依存 (`-MMD -MP`) を追加。ヘッダー変更後の部分再ビルドで
  クラス配置が食い違い、別の場所で落ちたため
- **MPU 番号が1つ飛ぶと、そのストリームの PTS が以後ずっと取れない。** 現在の MPU 番号は
  「直前 +1」のときだけ進んでいたため、受信開始直後や ECM 待ちで MPU を1つ取りこぼすと
  古い番号に固定され、タイムスタンプの照合が全滅していた。BS-TBS 4K では音声が丸ごと
  出なかった (音声 MFU 473個がすべて破棄)。前方への飛びにも追従する (`processMpu`)

ビルドは pcsc-lite が keg-only なので
`PKG_CONFIG_PATH=/opt/homebrew/opt/pcsc-lite/lib/pkgconfig:/opt/homebrew/share/pkgconfig make CXX=clang++`。
**`/opt/homebrew/bin/recisdb-dantto4k` へ入れるときは `cp` で上書きしない。** 実行中のプロセスが
ある状態で上書きすると、macOS のコード署名検査で以後の起動がすべて SIGKILL (exit 137) になる。
別名へコピーしてから `mv` で置き換える。

dantto4k は最初の ECM がカードから返るまで stdin を読まない (BonCasLink 経由で実測
0.2〜0.4 秒、自身のタイムアウトは10秒)。`MmtPipe` の待ち行列はこの間の入力を保持できるよう、
チャンク数ではなく **16 MiB** (38Mbps で約3.5秒) で上限を決める。以前の64チャンクは
8KB 読みだと約0.1秒分しかなく、毎回ストリームの先頭を捨てていた。

### ラッパー方式の制約

dantto4k は `BonDriver_dantto4k.dll` も同梱していて、これは内側の BonDriver を
ロードしてインラインで変換する。理屈の上ではこちらなら proxy 側の変更はゼロで済む。

過去の別環境では、MMT/TLVは流れているのにラッパー出力が無い事例があった。その場合は
生の読み出し + 外部変換方式へ切り替える。TSを返す環境を一律に `mmttlv` と登録すると
二重変換で壊れる。

補足: dantto4k は**復調しない**。復調はチューナーのハードと BonDriver が行う。

## セットアップ

### かんたんセットアップの自動構成 (Windows)

セットアップウィザードの「詳細設定」で「BS4Kチューナーを使う」を有効にすると、
`dantto4k` のWindows x64リリースを `<install_dir>/thirdparty/dantto4k/` へ取得・展開し、
検出またはファイル選択した基底BonDriverごとにラッパーを作る。ラッパーは基底DLLと同じ
フォルダに `BonDriver_dantto4k_<基底名>.dll` として配置し、同名INIへ基底DLLの絶対パスと
選択したACAS方法を書き込む。既存INIの未知のキーとコメントは保持する。

ラッパーはDBへグループ`BS4K`、`stream_format='ts'`、`disable_b25=true`で登録する。
基底DLLそのものは通常チューナー登録から除外する。`[mmttlv] command_path`は自動生成しない。
4Kチャンネルはスキャン後に番組表・チャンネル一覧の末尾(BS4K)へ追加されるため、TVTestの
`.ch2`は再生成する。

「tsreplaceを用意する」を有効にしたWindows x64環境では、GitHub Releases APIから
`tsreplace_<version>_x64.7z`だけを選び、`<install_dir>/thirdparty/tsreplace/`へ展開する。
ダウンロード・展開・DB登録・プレビュー準備・サービス登録はウィザードのワーカースレッドで
実行し、画面にはスピナーと直近ログを表示する。

## B61 経路 (BonDriverProxyEx で復号済み TLV を受ける)

BonDriverProxyEx の B61 (復号済み TLV) を上流に置き、recisdb-proxy はカードを一切使わずに TLV を変換する構成。未実機確認。

- クライアント側 `BonDriver_Proxy.ini`: `B61=1`、`B25=0`
- recisdb-proxy 側: `bon_drivers.stream_format='mmttlv'`、専用ポート
- `recisdb-proxy.toml`:

  ```toml
  [mmttlv]
  command_path = "dantto4k"
  upstream_descrambled = true   # CAS 引数と --frontend-descrambled を出さない
  ```

- dantto4k は v1.0.3 以降を使う。
- `B61_STRIP_HDR` は使わない。除去すると dantto4k や libaribtlv が MMTP を読めなくなる。
- `upstream_descrambled = true` のとき `boncaslink_server` / `cas_proxy_server` / `smart_card_reader_name` は無視され、起動時に警告が出る。
- 上流で復号されていない TLV をこの経路に流すと、警告なしで再生できない TS になる。B25=0 を必ず守る。

## BonDriver プロトコルで生 TLV を受ける (EDCB、`RawTlv=1`)

EDCB など BonDriver_NetworkProxy (このリポジトリのクライアント DLL) を使うクライアントも、4K を TS に変換せず生 MMT/TLV で受け取れる。EDCB は受けたバイト列を `CTlvAlign` で TLV と判定し、`.mmts` として録画する (stuayu 版 EDCB の `BonCtrl/BonCtrl.cpp` `RecvCallback`)。

- クライアント DLL の INI の `[Server]` に `RawTlv = 1` を書く (環境変数 `BONDRIVER_PROXY_RAW_TLV`)。既定は 0。TS しか扱えない TVTest などでは書かない。
- DLL は `Hello` の末尾の capability に `CAP_RAW_TLV` (bit0) を立てる。サーバーは、そのクライアントが **TLV を出す選局** (変換器付きのリーダー、`SharedTuner::delivers_tlv`) をしたときだけ、新しい電文 `TlvData` (0x0308) で生 TLV を送る。それ以外は従来どおり `TsData` の TS。
  - 旧版のサーバーは `Hello` の末尾を読まないので TS を送る。旧版の DLL は capability を出さないので TS を受ける。どの組み合わせでも従来の TS の動作は変わらない。
  - `Hello.version` は 2 のまま (旧版のサーバーは 3 以上を拒否するため)。
- サーバーは TLV を 188 バイトにそろえない。`TlvPacketizer` で、セッションの開始・取りこぼし (Lagged)・選局の切り替えのたびに TLV の境界 (ヘッダが長さどおり 3 個続く位置) から始め、1 電文を完全な TLV パケットだけで作る。電文が丸ごと落ちても、受け側でパケットが途中で切れない。
  - サービスフィルタ (`ServiceFilter=single`)、TS の品質集計、tsreplace は TLV には掛けない。RECORD の扱い (Lagged や送出キュー詰まりで切断) は TS と同じ。
  - ダッシュボードの「形式」は `MMT/TLV` になる。
- DLL はリングバッファを TLV モードにする。入りきらない電文は部分的に書かずに丸ごと捨て、その後と `PurgeStream` の後は TLV の境界が見つかるまで書き込みを保留する。TLV モードでは、消費側で古いデータを飛ばす処理 (near-live への復帰) をしない。`GetTsStream` は 188 の倍数に丸めない。
- TLV を出すには、リーダーに変換器 (`[mmttlv] command_path`) が要る。EPG・ロゴ・チャンネル列挙は変換後の TS で行うため。
- 他ノード経由 (分散ノードのリース) の選局では、BonDriver プロトコルでは TS のまま (未対応)。

### ensei (PX-MLT5PE + BonDriverProxyEx) での 4K の上流設定

2026-12-30 に ensei の現状を読み取って決めた構成。本番にはまだ入れていない (未実機確認)。

- **BonDriverProxyEx (1192) は変更しない。** `B61=1`・`B61_STRIP=1`・`B25=1` のまま。B61/B25 はクライアントの要求ビットとサーバーの設定の両方が立ったときだけ掛かる (`BonDriverProxyEx.cpp` の `eDesireToUseB61`)。
- **recisdb-proxy 用の ProxyEx クライアント DLL を 2 本にする。**
  - 今の `BonDriver\BonDriver_NetworkProxy_1192` (`B25=1`、`B61=0`): 地デジ・BS・CS・CATV の TS 用。そのまま。
  - 追加 `BonDriver\BonDriver_NetworkProxy_1192_4K` (同じ DLL の複製、INI は `B25=0`、`B61=1`、`ADDRESS=127.0.0.1`、`PORT=1192`、`BONDRIVER=PX-MLT`): 4K 用。`bon_drivers.stream_format='mmttlv'` で登録する。
  - 1 本で B25 と B61 を両方立てると、TS の選局にも B61 が掛かるか、TLV に B25 が掛かる。ProxyEx の B25/B61 は同じチューナー・チャンネルで最初に TsReader を作ったクライアントの要求で決まるので、用途ごとに DLL を分ける。
  - 配置済みの `BonDriver_NetworkProxy_1192.dll` は B61 の要求ビットに対応した版 (DLL 内に `B61` の設定名がある)。
- **recisdb-proxy.toml に `[mmttlv]` を足す。** `command_path` は dantto4k v1.0.3 以降、`upstream_descrambled = true`。現在の ensei の toml には `[mmttlv]` がない。
- **4K の選局先。** PX-MLT の ISDB-C 空間 (本番 ChSet `BonDriver_PX4-C.ChSet.txt`) の UHF 32〜35ch の `TS0` (`32Ch/TS0` など)。この BonDriver は TSMF の TLV ストリームを TLV に組み直して出す。
- **注意: 2 本の DLL は同じ 5 チューナーを使う。** recisdb-proxy は別のドライバとして数えるので、両方の `max_instances` の合計が 5 を超えると、ProxyEx 側でチューナーが取れずに選局が失敗することがある。
- EDCB 側は `RawTlv=1` の BonDriver_NetworkProxy で recisdb-proxy につなぐ。

## Mirakurun 互換 API で生 TLV を取る (`format=tlv`)

`GET /mirakurun/api/services/{id}/stream`、`GET /mirakurun/api/programs/{id}/stream`、`GET /mirakurun/api/channels/{type}/{channel}/stream` は、クエリ `format` で返す形式を選ぶ。

| 指定 | 応答 |
| --- | --- |
| 省略・`format=ts`・未知の値 (`xyz` など) | MPEG-2 TS (`video/mp2t`)。従来と同じ |
| `format=tlv` | 生の MMT/TLV (`application/octet-stream`) |

- `format=tlv` の応答は **TLV 全体** で、サービス単位の抽出はしない。多重化内の全サービスを含む。TS の `services/{id}/stream` が行うサービス絞り込み (`TsServiceFilter`) は TLV には効かない。
- 応答の先頭は TLV パケットの境界 (`0x7F`) にそろえる。境界は「`0x7F` + 有効なパケット型」が長さどおりの間隔で **3 個続く** 位置とする (2 個だとパケットの中身に偶然現れる並びで偽の境界を取りやすい)。この判定は TLV と分かっているストリームの頭出しにだけ使い、TS か TLV かの判別には使わない (それは選局時の変換器の有無で決まる)。
- `format` のクエリが解釈できない (同じキーの重複など) ときは 400 にせず TS として扱う。
- `programs/{id}/stream?format=tlv` は、TS のときと同じ EIT[p/f] の門 (`ProgramGate`) で開始と終了を決める。門は同じ受信の **変換後の TS** から読む (SI はすべて TS で扱うため)。変換器は TLV より少し遅れて TS を出すので、開始と終了は TLV に対して少し遅れる。録画は「present になった後から」始まり、末尾に次の番組が少し入ることがある。
- 他ノード経由 (分散ノード) でも TLV を中継できる。仕組みと旧版ノードとの混在は `docs/DISTRIBUTED_TUNER_FABRIC.md` §4.2「Raw MMT/TLV leases」。
  - `programs/{id}/stream?format=tlv` を他ノードから取るときは、同じノードに TS のリースをもう 1 本開いて門に使う。通常は同じチューナーに相乗りする (未実機確認)。
- 次の場合は **406** (`Requested Stream Format Unavailable`) を返す。EPGStation はこれを受けて TS で録画し直す。
  - 選ばれたローカルのチューナーが TLV を出さないとき (`tuner does not deliver MMT/TLV`)。確保したチューナーは通常の待機終了に回す。
  - ローカルのチューナーが取れず、他ノードも TLV を出せなかったとき (旧版ノード、相手のチューナーが TS など)。他ノードが空いていない理由だけで断られたときは、TS と同じエラー (503 など) を返す。
  - `programs/{id}/stream?format=tlv` で、他ノードの門用 TS リースが開けなかったとき。
  - 406 になるのは、チャンネルの解決や選局より後。解決に失敗したときは、TS と同じエラー (404 / 503 など) を返す。
- `/api/docs` では `format` を `enum: ["ts", "tlv"]` で宣言する (3 つのストリームすべて)。
- 録画の失敗の扱い (LossPolicy):
  - `services/{id}/stream` は `X-Mirakurun-Priority` が録画閾値以上のとき `Record` になり、**Fatal**。受信の取りこぼし (lag) があると、応答がエラーで終わる。録画ファイルを黙って壊さないため。
  - `programs/{id}/stream` は常に `Record`。門が開いた後の TLV の取りこぼし、TLV の供給元の終了、門用 TS の供給元の終了は、応答をエラーで終える。門が開く前の TLV の取りこぼしと、門用 TS の取りこぼしは続行する (まだ何も送っていない / EIT[p/f] は数秒ごとに繰り返し届く)。
  - `channels/{type}/{channel}/stream` は **Recover** 固定。lag 時は境界を取り直して続ける。
  - 視聴 (`View`) は、どの経路も Recover。
- 切断 (`POST /api/clients/{id}/disconnect`) は TS と同じく、ボディの終了として扱われる。
- ダッシュボードの「接続中のクライアント」では、TLV のセッションのチャンネル欄に「TLV」の札が付き、「形式」列が `MMT/TLV` になる。`GET /api/clients` の各要素の `stream_format` は `"ts"` か `"tlv"`。

### 運用上の制約

- ProxyEx の B61 / B25 は、同じチューナー・チャンネルで最初に TsReader を作ったクライアントの要求で決まります。4K 用には B61=1・B25=0 の専用ポート (または専用の ProxyEx) を用意し、TVTest など B25 を要求するクライアントを混ぜないでください。
- `B61_STRIP_HDR` は使わないでください。`B61_STRIP=1` (Null の除去) は使えます。
- 復号の失敗は、EPGStation の `TlvDropCheckerModel` が `scrambledPacketCount` として数え、ドロップログと録画一覧に出します。recisdb-proxy 側では数えません (B61 の統計はクライアントに届かないため)。

## 障害診断ログ

4Kリーダーは10秒ごとに `[MmtPipe] status` をINFO出力する。`input` はBonDriverから受け取ったMMT/TLV、`output` は変換器stdoutのTS、`queued` はstdin待ち行列のチャンク数とバイト数 (上限16 MiB に対する割合)、`dropped` は投入できず破棄したチャンク。`no_output_for` は読者の初回TS猶予に従い、猶予超過時に変換器のstdout停止としてERRORになる。stderrは未知行もWARNへ出し、復号失敗、プロセス終了、変換器停滞を区別できる。

`GET /api/tuners` に `mmt_converter` 診断を載せる。`active=false` はそのBonDriverの実行中リーダーに変換器状態が無い、`output_bytes=0` かつ `input_bytes>0` は変換器が入力を受けたがTSを返していない状態を示す。ダッシュボードのBonDriver画面にも表示する。

### 配信開始待ち

4Kの選局後、`ReaderState::Running` へ移った後も「変換済みTSの初回broadcast前」は
開始待ちとして扱う。`stream_format='mmttlv'`、チャンネル分類の`BandType::FourK`、または
DBに蓄積したdriver runtime healthのfirst-TS EWMAから遅延開始を判定する。猶予は新しい固定秒数
ではなく、既存の`tuner_config.no_data_timeout_secs`とEWMAから導出する。

この間はreader watchdogのsoft stall / hard no-data判定を保留する。導出猶予を超えた場合、
変換器エラー・BonDriverエラーと同じくreaderを停止し、従来の失敗経路へ進む。初回TSの計測点は
MMT/TLV入力ではなく、変換後TSをbroadcastした時点。

実機では次を実行し、スキャン対象の全BonDriver列挙とNHK BS4Kのログを保存する。

```sh
curl -sS https://<host>/api/tuners
curl -sS http://<host>/api/logs?limit=1000
```

スキャン完了後、`enumerate_spaces_and_channels` のspace/channel数、`NID=0x000B` の各 `TSID`、`PAT/NIT/SDT`、`input/output/dropped` を突き合わせる。ラッパー方式では `MmtPipe` の値は出ないため、`PAT/NITは有るがSDT無し` と `NID/TSID/SID=0` の仮登録を確認する。`output=0` は外部変換方式でのACASまたは古いdantto4k、`dropped>0` は変換器スループット不足を示す。

1. dantto4k を配置する
2. **ACAS 復号の手段を用意する** (下記「復号が最大のハマりどころ」)
3. `recisdb-proxy.toml` に `[mmttlv]` を書く:

```toml
[mmttlv]
command_path = "C:\\DTV\\BonDriver\\dantto4k.exe"
cas_proxy_server = "127.0.0.1:24000"   # または smart_card_reader_name / boncaslink_server
boncaslink_server = "192.168.1.10:6900" # BonCasLinkを使う場合
```

4. 4Kチューナーの BonDriver を登録し、**MMT/TLV を出すことを明示する**:

```sql
UPDATE bon_drivers SET stream_format = 'mmttlv' WHERE dll_path = '...';
```

これはスキャン結果から導出できない。スキャンは TS を解析するので、変換器が
経路に入るまで分類する材料が存在しない。ドライバの性質として登録時に決める。

5. スキャンを実行

`stream_format = 'mmttlv'` のドライバでは B25 (libaribb25) を無条件で切る。
復号は変換器の担当なので、TS 用の復号器を通す意味がない。

BonCasLink を使う場合は `[mmttlv] boncaslink_server = "host:port"` を初期値として指定できる。ダッシュボードの BonCasLink 設定からも変更でき、次の4Kチューナー起動時に反映される。
dantto4k に `--bonCasLinkServer` として渡す。優先順位は BonCasLink、CasProxyServer、
ローカル PC/SC。セットアップ GUI でも ACAS の接続先として選べる。

### スキャンも同じ変換器を通る

チャンネルスキャンは配信経路 (`SharedTuner`) を使わず、**BonDriver を直接開いて
自分で TS を読み**、`analyze_ts_stream` が PAT/NIT/SDT を解析する。そのままでは
0x47 を探して "resync failed" を出し続けるだけなので、`stream_format = 'mmttlv'` の
ドライバではスキャン側にも同じ変換器を挟む。

```mermaid
flowchart LR
    SS["スキャン<br/>scan_space_blocking"] -->|"BonDriverを直接open"| TU["4Kチューナー"]
    TU -->|"生MMT/TLV"| AN["analyze_ts_stream"]
    AN <-->|"stdin / stdout"| CV["dantto4k<br/>チャンネル毎に起動"]
    AN -->|"MPEG-2 TS"| PS["PAT / NIT / SDT 解析<br/>NID / TSID / SID を取得"]
```

一時ファイルは使わない。デマルチプレクサは不正な TLV を 1 バイトずつ読み飛ばして
再同期する (`mmtTlvDemuxer.cpp` の `demux`) ので、生ストリームの途中から流し込んでも
同期できる。

**復号できていない場合はスキャンを即座に打ち切る。** 変換器は正常終了しながら
暗号化された TS を出し続けるため、放置すると解析が永久に完成せず、1チャンネル
あたり `ts_read_timeout_ms` (既定5分) を丸ごと待つ。8チャンネルなら40分沈黙した
うえ理由も出ない。stderr の該当メッセージを掴んだ時点でエラーにする。

## 復号が最大のハマりどころ

**変換器は復号できなくても正常終了し、フルサイズの TS を書く。**
中身は暗号化されたままなので再生できない。「変換は通るのに映らない」の正体は
だいたいこれ。

実機の統計がその状態を示していた例:

```
No smart card readers are available     ← 8回出ている
...
PacketId: 0xFFF1, Count: 613, ECM       ← スクランブルされている
PacketId: 0xFFF2, Count: 239, EMM
PacketId: 0xF300, Count: 133361, HEVC(3840x2160)   ← 変換自体は成功
```

`--casProxyServer` を渡していても、**実際に CasProxyServer が起動していないと
ローカル PC/SC にフォールバックして**この状態になる。

対応として、本体は変換器の stderr を監視し、該当メッセージを掴んだら
エラーとしてログに出す (`tuner/mmt_pipe.rs`)。黙って暗号文を配信しない。

```mermaid
sequenceDiagram
    participant R as リーダー
    participant D as dantto4k
    participant W as stderr監視スレッド
    participant L as サーバーログ

    R->>D: 生MMT/TLV (stdin)
    Note over D: カードにもCasProxyにも届かない
    D-->>R: MPEG-2 TS (stdout) 中身は暗号化されたまま
    D->>W: No smart card readers are available
    W->>L: error! 復号できていない
    Note over W,L: 初回 + 100回ごと ECM毎に出るため間引く
```

変換器は**エラー終了しない**。この行が唯一の手がかりになる。

確認手順:

- `dantto4k.exe --listSmartCardReader` でリーダーが見えるか
- CasProxyServer を使うなら、指定アドレスで実際に待ち受けているか
- 復号が通れば `No smart card readers are available` が出なくなる

`--frontend-descrambled` は前段で復号済みの場合のオプション。
**生のチューナー出力を読む本構成では使わない** (何も復号されていないため)。
スクランブルされたままの入力に指定すると、警告すら出ずに再生できない TS が出る。

### 切り分け

```mermaid
flowchart TD
    S["4Kが映らない"] --> Q1{"ログに<br/>No smart card readers"}
    Q1 -->|"出る"| CAS["復号できていない<br/>CasProxyServerが起動しているか<br/>--listSmartCardReader で見えるか"]
    Q1 -->|"出ない"| Q2{"ダッシュボードの<br/>ビットレートが 0 か"}
    Q2 -->|"0 のまま"| Q3{"変換器の起動ログが<br/>出ているか"}
    Q3 -->|"出ていない"| FMT["stream_format が ts のまま<br/>変換器が挟まっていない"]
    Q3 -->|"出ている"| RAW["チューナーから読めていない<br/>BonDriver の space / channel 指定<br/>64bit 揃えを確認"]
    Q2 -->|"流れている"| Q4{"frontend_descrambled<br/>を true にしていないか"}
    Q4 -->|"true"| FD["復号を飛ばしている<br/>生チューナー読み出しでは false"]
    Q4 -->|"false"| DEC["TSは出ている<br/>プレイヤー側 H.265 デコードを疑う"]
```

### NullPacket が大半なのは正常

```
TLV:
 - HeaderCompressedIpPacket: 149091
 - NullPacket: 578067
```

TLV の約79%が Null。実データは HeaderCompressedIpPacket 側。帯域の穴埋めなので
異常ではない。「データが出ていない」と誤読しやすい。

## 実装済みの対応

### チャンネル分類 (`classify_nid`)

変換後の TS は**元の network_id 0x000B を保持している**。実機で確認した値:

```
TSID 0xB070 / NID 0x000B (高度BSデジタル放送)
サービス (BS朝日4K): SID 0x97 / service_type 0x01
  映像 PID 0x100 stream_type 0x24 (H.265)
  音声 PID 0x110 stream_type 0x0F (AAC)
  字幕 PID 0x130 / 0x138
  PCR  PID 0x1FF
  ECM  PID 0x901 / CA system ID 0x0005
```

変換後のサービスは `service_type` が 4K 用の 0xAD ではなく通常の 0x01 なので、
**NID 以外に 4K を判別する手がかりはない**。

`BandType::from_nid` は元から 0x000B / 0x000C を `FourK` にしていたが、
チャンネル列挙が使う `classify_nid` には 4K の分岐がなく、地デジの NID 範囲
(0x7800–0x7FF0) 外なので `Terrestrial(Unknown(11))` に落ちていた。分類器が
2つあって食い違っていた状態。現在は両方 4K を返す。

**空間の並びは 地デジ → BS → CS → BS4K → SKY。** BS4K の後ろに SKY を追加し、
既存クライアントの空間インデックス、特に BS4K の番号を保つ。
空間インデックスはクライアントの `.ch2` / `ChSet5` のアドレスそのものなので、
途中に挿すと以降が全部ずれる。新しい空間は常に末尾へ追加する。

> **注意**: 4K チャンネルを既にスキャン済みだった環境では、これまで 4K が
> "Unknown" 空間として地デジの並びの中にソートされており、BS/CS のインデックスが
> ずれていた。その環境では `.ch2` / `ChSet5` の再生成が必要。

### B25 (ARIB STD-B25) の無効化

変換器は ACAS を復号済みにするが、**PMT には CA 記述子が残る**。しかもその
CA system ID は 0x0005 で、これは我々の B-CAS シム
(`b25-sys/src/bindings/ffi.rs`) が名乗る ID と完全に一致する。libaribb25 は
`find_ca_descriptor_pid` で一致する ECM PID を掴むため、4K のストリームでも
B25 が起動してしまう。

実際には ECM パケットは流れていない (PID 別集計に 0x901 が現れない) ので、
復号済みの現状では素通りする。ただし `strip: true` で動かしているため、
「スクランブル済みと判定されて映像パケットが削除される」経路が一歩手前にある。

対応:

- **帯域が 4K のチャンネルでは B25 を自動で外す。** 判定は `tuner/acquire.rs`
  で行う。全選局経路が通る唯一の絞り込み点で、DB ハンドルを持っているのも
  ここだけ
- **`bon_drivers.disable_b25` で手動指定もできる** (migration 019)。4K 以外の
  「既に復号済みのソース」はストリームから判別できないため
- **未スキャンで帯域が分からないチャンネルは B25 有効のまま。** 不要な復号は
  無駄なだけだが、必要な復号を外すと映像が出ない
- **`stream_format = 'mmttlv'` のドライバは帯域を見るまでもなく B25 を切る。**
  復号は変換器の担当。こちらはスキャン前でも効くので、上の「未スキャンなら
  有効のまま」より優先される

### リーダー起動時のステージ選択

判定はすべて `tuner/acquire.rs` で行う。全選局経路が通る唯一の絞り込み点で、
DB ハンドルを持っているのもここだけ。

```mermaid
flowchart TD
    START["リーダー起動"] --> Q1{"stream_format"}
    Q1 -->|"mmttlv"| MMT["MMT/TLV変換器を挿入<br/>B25は無条件で無効<br/>復号は変換器の担当"]
    Q1 -->|"ts (既定)"| Q2{"disable_b25 = 1 ?"}
    Q2 -->|"はい"| OFF["B25 無効"]
    Q2 -->|"いいえ"| Q3{"スキャン済みの band_type"}
    Q3 -->|"4K"| OFF
    Q3 -->|"地デジ / BS / CS"| ON["B25 有効"]
    Q3 -->|"未スキャン (不明)"| ON
```

未スキャンで有効側に倒すのは、不要な復号は無駄なだけで済むのに対し、
必要な復号を外すと映像が出ないため。

### チャンク1個の流れ

```mermaid
flowchart TD
    R["driver から n バイト読む"] --> C{"変換器あり?"}
    C -->|"なし"| B{"B25 有効?"}
    C -->|"あり"| P["mmt_pipe.push<br/>stdin へ投入し stdout を回収"]
    P --> E{"変換出力あり?"}
    E -->|"空 (起動直後は普通)"| R
    E -->|"TSあり"| B
    B -->|"はい"| D["b25.push"]
    B -->|"いいえ"| BC["broadcast へ"]
    D --> BC
    BC --> R
```

変換器への書き込みは上限付きバックログ越し。変換器が詰まってもチューナーの
読み取りループは止めない (止めると BonDriver 側のバッファが溢れる)。
溢れた分は破棄して計上する。

手動指定は現状 SQL で行う (Web API / ダッシュボードには未露出):

```sql
UPDATE bon_drivers SET disable_b25 = 1 WHERE dll_path = '...BonDriver_dantto4k.dll';
```

## 動作するもの (実機の PID 別集計で確認)

変換後の TS には SI が一式揃っている。

| PID | 内容 | 影響する機能 |
|---|---|---|
| 0x0000 | PAT | 選局・サービス解決 |
| 0x0010 | NIT | スキャン (physical_ch / remote_control_key) |
| 0x0011 | SDT | スキャン (サービス名・service_type) |
| 0x0012 | EIT (MH-EIT変換後) | **番組表 (EPG) が動く** |
| 0x0014 | TOT | 時刻 |
| 0x0024 | BIT | — |
| 0x0029 | CDT | **ロゴ収集が動く** |

### MH-EIT と変換後TS

高度BSのMH-EITは、MMTP Packet ID `0x8000` のM2 section messageに載る。
table_idは p/f `0x8B`、schedule `0x8C..0x9B`。dantto4kの
`RemuxerHandler::onMhEit` はこれを MPEG-2 TS の PID `0x0012`へ再多重し、
table_idをそれぞれ `0x4E`、`0x50..0x5F`へ写す。よって `epg_collector.rs` は
変換後の通常EITとして処理できる。前回追加のPID `0x0026/0x0027`は4K用ではない。

規格根拠: ARIB STD-B60 §4.3 表4-11/4-12 (PDF pp.22-23)、§7.3.3.9 表7-18
(PDF pp.66-68)。運用は ARIB TR-B39 Part 1 Vol.4 §5.1/5.2 表5.1-3/5.2-4
(PDF pp.37-40)、§14.1 (PDF pp.83-87)。

`tlv_stream_id`は4Kでの多重ストリーム識別子。dantto4kはTSの
`transport_stream_id`欄へ同値を設定する。proxyは変換後EITの
`original_network_id`/`service_id`/TSID/`event_id`を保存するため、4Kも
`(nid, sid, tsid, event_id)`で衝突しない。

### プレビュー用エンコードプロファイル (2026-08-22 対応)

映像は H.265 (stream_type 0x24)、**2160/59.94p のプログレッシブ**。既定の
`preview-h264` プロファイルは `--interlace tff --vpp-deinterlace normal` を
渡すうえに解像度もそのままなので、4K に適用すると (1) プログレッシブ素材を
デインタレースし、(2) 2160p をリアルタイムで encode しようとして追いつかず、
再生がブツブツ途切れる。

対応: `purpose = 'preview4k'` の専用プロファイル `preview-4k` を seed し
(`database/encode_profile.rs::preview_4k_encode_args_ffmpeg`)、`?profile=preview` は
まず NID (`classify_nid`) で判定し、NIDが4Kでない場合は対象サービスのPMTも読み、
HEVC (`stream_type 0x24`) なら4Kプロファイルを使う
(`web/stream.rs::detect_preview_band`)。CATVの独自NIDを使う4Kサービスは、NIDが
未知の地上波分類になった場合だけPMTを検査して拾う。既知のBS/CS/地デジでは
NIDだけで決まり、プレビュー開始時にPMT待ちをしない。未知NIDで得た判定は
`(NID, TSID, SID)`ごと10分キャッシュし、PMTが読めなかった場合の通常帯域フォールバックは
3秒だけキャッシュする。PMTで4Kと判定したCATVサービスの現行EITが見つからない場合も
不在結果を3秒キャッシュし、その間の再プレビューでは同じEIT待ちを繰り返さない。
複数の映像/音声トラックを重複 encode しないよう先頭各1本を選び、
字幕などのdata streamは全てコピーする。サービス映像が無い、またはSIDが違う場合は
必須video mapでFFmpegを失敗させる。
`preview4k` 行を管理者が削除・無効化した場合は通常プロファイルへフォールバックする。

PMTのHEVC判定だけでは1080iのHEVC放送と4Kを区別できないため、プレビュー開始時に
対象サービスの現在番組のEIT解像度も参照する。`2160p` / `4320p` は4Kプロファイル、
`1080i` など既知のHD/SD解像度は通常プレビューへ振り分ける。既定のFFmpeg通常
プレビューは `yadif` でインターレースを処理し、フレームを間引かずHEVC入力をデコード
できる。未知の地上NIDでHEVCを検出した場合は、PMT probe中に受信したTSを
`EpgCollector::new_metadata()` にも渡し、EPG writerの10秒batch flushを待たずに
present/following EITから解像度を読む。対象のNID/TSID/SIDと現行時刻で照合し、解像度が
まだ無ければPMT probeと共通の期限まで受信TSを確認する。DB照会は短いfallback readに
限り、待機中にDBロックを保持しない。期限まで解像度が得られなければ従来のPMT判定へ
戻すため、QVCのようにEPG未取得の4Kサービスは引き続き4Kプロファイルを使う。
通常プレビューの既定FFmpeg引数も `+discardcorrupt` を使わず `+genpts` のみとする。
TEI付きPES内のHEVC映像パケットにデコード可能なフレームが含まれる場合、`+discardcorrupt`
ではそのPESをまとめて捨ててしまう。小さなMPEG-TS fixtureでは通常テンプレートの出力が
28フレーム、同じ入力を `+discardcorrupt` なしで処理した出力が30フレームになったため、
通常プロファイルでも同オプションを外した。起動時には既存の `preview` / `preview4k` 行のうち、
既知の自動生成テンプレートに一致する引数だけを現行テンプレートへ移行する。管理者が編集した
`extra_args` は書き換えず、その設定をそのまま使う。

4Kの既定プレビューはサービスの音声も対象に含め、AACへ変換する。AAC-LATMの復号に
対応しないホストでは、そのホストのプロファイルを編集して音声を外す。自動生成された
video-onlyテンプレートはセットアップの再実行後も音声なしで維持される。これを全環境の
既定値にはしない。10bit HEVC Main 10はブラウザー互換の8bit `yuv420p` へ変換する。
4Kテンプレートでは `+discardcorrupt` を使わず `+genpts` のみを指定する。実機の
ライブ入力では `+discardcorrupt` がデコード可能なフレームも含めて捨ててしまった。

#### QVC CATV 4Kプレビューのブロック状ノイズ (2026-10-27)

ブラウザーで再現した色ブロックはエンコーダより前から存在した。raw TSを6秒採取した
結果、155,040パケット中862件にTEIがあり、連続性カウンターの欠落は162件だった。
対象HEVC PID `0x1400` / `0x1420` のTEIはそれぞれ362件 / 339件。raw TSを直接
デコードしたFFmpegも203件の破損パケット、38件の参照画像/RPSエラー、9件の
scaling-listエラーを報告した。プレビュー出力側のパケット損失・エンコーダ停止指標は
0で、ブラウザーのデコーダは1201フレーム中97フレームを落としていた。

したがってこの測定では、主因は入力TS/HEVC復号時点の破損であり、ブラウザーの表示
倍率やH.264ビットレートだけでは直らない。受信品質、復調/FEC、ドライバーからTSを
渡す経路を別々に調べる必要がある。TEIは受信後の層でも付与され得るため、これだけで
アンテナやRF品質を断定しない。ソフトウェア変更では4K判定時に既知ネットワークで
PMTを待たないようにし、旧プロファイル移行時にサービス選択・音声・画素形式を維持
する。加えて、従来の `-skip_loop_filter:v all` は参照フレームのデブロッキングまで
省略し、ブロックノイズを強める設定だったため、現行テンプレートでは非参照フレーム
だけを対象にする FFmpeg の値 `noref` へ変更した。`nonref` はFFmpegが拒否する値で、
ライブ試験でエンコーダが起動直後に終了することを確認した。既存DBに残る当該自動生成
テンプレートも起動時に移行する。

同日、macOSのXIT-SQR100からQVC (NID `0xFFF7`, SID 431) をHTTPプレビューし、25秒の
要求でHTTP 200、映像24.19秒・725フレーム (H.264 1280x720, 29.97fps) を取得した。
出力TSはFFmpegで全フレームをエラーなくデコードでき、5/15/23秒時点の画像でも
ブロックノイズは見られなかった。さらにダッシュボードの「チャンネル」から同サービスを
選び、Chromiumのブラウザープレビューで12秒以上再生した。動画要素は1280x720、再生中
(`readyState=4`)で、プレビューセッションの `packets_error` / `packets_dropped` はどちらも
0だった。画面でもブロック状の乱れは確認されなかった。試験後にプレビューを停止し、
接続クライアントが0件に戻ることを確認した。入力HEVC側では試験開始時に欠落参照画像/RPSエラーが
出ており、壊れた入力が届いた場合の乱れは残る。今回の試験は既知の映像が出ることを確認
したもので、アンテナや復調経路の長時間安定性までは証明しない。
破損した入力映像そのものの復元はできず、受信経路の改善後に映像を再確認する。

2026-10-28 の修正後再確認では、macOS の PX4_Drv で同じ QVC (NID `0xFFF7`, TSID 515,
SID 431) をダッシュボードから再生した。Chromium の video は `readyState=4`、再生中、
1280x720 で21秒以上進み、要素の decode error は無かった。約23秒時点の `/api/clients`
では `packets_error` / `packets_dropped` / `packets_scrambled` がすべて0、
`packets_sent=24953` だった。画面キャプチャでもブロック状の乱れは見られなかった。
初回の開始は自動EPGスキャンが同じPX4物理受信機を使用中で `Operation already in progress`
となったため、スキャンを中断せず完了させてから再試行した。再確認中だけ次回の自動チューナースキャンを
無効にし、視聴終了後に有効へ戻した。スキャンが受信機を使用中の間は、4Kプレビューを開始できない場合がある。

以前の自動生成プロファイルは移行時に現行テンプレートへ更新し、管理者が編集した引数は
維持する。

`preview_setup` が選んだ映像エンコーダを通常プレビューと4Kプレビューの両方へ
反映する。**このコードベース自身が生成した既定値と完全一致する行だけ**を現行
テンプレートへ移行する (旧 rigaya 形式、および過去の ffmpeg テンプレート)。
管理者が編集した値は上書きしない。

#### 何が律速なのか (2026-08-30 実機検証)

旧 rigaya 引数は ffmpeg が `-avhw` を拒否し、HTTP 200 の直後に0バイトで終了して
いた。ffmpeg 形式に直すと出力自体は出るようになったが、今度はリアルタイムに
追いつかない。

**律速はエンコーダではなくデコーダ側**だった。この実機ではハードウェア HEVC
デコードが一切使えない:

| 試した経路 | 結果 |
|---|---|
| `-c:v hevc_qsv` (QSVデコード) | `Error decoding stream header: unsupported (-3)` |
| `-init_hw_device qsv=hw` (フルQSVパイプライン) | `Error creating a MFX session: -9` → `Device creation failed` |
| `-hwaccel d3d11va` | エラーなく**ソフトウェアデコーダへフォールバック** |
| `-c:v h264_qsv` (**エンコード**) | 動作する |

つまり QSV はエンコード側しか使えず、2160/59.94p の HEVC Main10 を CPU で
デコードする必要がある。実測 (BS朝日4K / SID 151):

| テンプレート | 実時間比 (40秒) | 実時間比 (120秒) | 初バイトまで |
|---|---|---|---|
| 1080p、素のソフトデコード | 0.27x | — | 17.3秒 |
| 1080p、`-skip_loop_filter:v all` のみ | 0.66x | — | 2.1秒 |
| 1080p、`+ -skip_frame:v noref` | 0.99x | 0.88x | 1.6秒 |
| 720p、`+ -skip_frame:v noref`、loop filter all (旧設定) | 0.99x | **0.99x** | 2.3秒 |
| 720p、loop filter `noref` (Mac live QVC、25秒要求) | **0.97x** | 未測定 | 未測定 |

Intel機の行は旧設定の測定値。旧設定はデブロッキング/SAOを全フレームで飛ばし、非参照
フレームも捨てていた。約30fps (39.7秒で1151フレーム) まで処理できた。Mac live QVCの
行では現行 `noref` 設定で25秒要求から24.19秒・725フレームを出力し、全フレームを
エラーなく再デコードできた。これは短時間の追従確認であり、長時間の安定性測定ではない。

**1080p は短時間だと 0.99x に見えるが、2分間流すと 0.88x まで落ちて遅れが
溜まり続ける。**「しばらく見ていると途切れ出す」の正体はこれ。この実機が実際に
維持できる解像度は 720p。より速いデコーダを積んだ機なら管理者が引き上げれば
よい (編集した行は seed が上書きしない)。

`-skip_loop_filter` と `-skip_frame` は**必ず `:v` でスコープする**。スコープ
しないと AAC デコーダにも渡り、`Unable to parse "skip_frame" option value` で
コマンド全体が起動に失敗する。

#### ハードウェアデコードが動く機では削らない

上の削り込みは**ハードウェア HEVC デコードが使えない機だけの話**。使える機で
720p/30fps に落とすのは劣化でしかないので、`preview_setup` が
**エンコーダとは別に HEVC デコーダをプローブする**
(`preview_setup.rs::select_working_hevc_hw_decoder`)。

| 結果 | seed されるテンプレート |
|---|---|
| ハードウェアHEVCデコーダあり | `preview_4k_encode_args_ffmpeg_hwdec` — `-c:v <デコーダ>` + 1920x1080 + 削り込みなし |
| なし | `preview_4k_encode_args_ffmpeg` — ソフトデコード + 削り込み + 1280x720 |

候補は OS ごとに `hevc_hw_decoder_candidates` で持つ (Windows:
`hevc_qsv` / `hevc_cuvid`、Linux: + `hevc_vaapi`、macOS: `hevc_videotoolbox`)。

プローブの作り方に2点、実機で踏んだ理由がある。

- **`-hwaccel` ではなく「名前付きデコーダ」で試す。** `-hwaccel d3d11va` は
  デコーダが無くても**無言でソフトウェアへフォールバックして成功扱いになる**
  ので、プローブとして使うと「動く」と誤判定する。
- **10bit のサンプルで試す。** BS4K は HEVC **Main10**。Main は通っても Main10
  は通らない GPU があるため、プローブ用クリップは `-pix_fmt yuv420p10le` で
  作る。作るための HEVC エンコーダがこの ffmpeg に無ければプローブを諦め、
  安全側 (削り込みテンプレート) に倒す。

エンコーダ側のプローブ (`test_encode_works`) と同じ思想で、`-decoders` に
載っていることは動く保証にならないため実際に1回デコードさせる。
ドライバのロールバック等でデコーダが消えた場合は、次回のセットアップで
削り込みテンプレートへ戻る。

## 未対応 / 要確認

### 2026-08-30 実機検証メモ

- **実測**: `/api/channels` は4K 5サービスを NID=11、`band_type=FourK` で返した。
  ch2「ＮＨＫ ＢＳ８Ｋ」とch7「ＷＯＷＯＷ ４Ｋ」は名前だけで、NID/TSID/SID=0。
- **実測**: ch2選局はsignal=100.0dBでも45秒間TS 0バイト。B25有効時は30秒で
  `no TS data` 停止。`disable_b25=true` の実験ではB25無効ログが出たが、TS 0バイトは
  変わらず、B25だけではch2の無出力を説明できない。
- **実測**: 実験後 `disable_b25=false` へ復元済み。実機の `stream_format=ts` は維持。
- **推測**: ch2はラッパー内部の8K入力または当該サービス出力に未対応の可能性がある。
- **判明 (2026-08-30 追記)**: **NHK BS4K が検出されなかった理由は ch2 とは別**。
  NHK BS4K はドライバの **CH=0** に「ＮＨＫ　ＢＳＰ４Ｋ」として存在していて、
  スキャンの信号ゲートで落とされていた。

  ```text
  ✗ Skipped Space=0 CH=0 Name="ＮＨＫ　ＢＳＰ４Ｋ" - locked but signal too weak (0.00 < 3.00 dB after 2000 ms)
  ✓ Found channel - Space=0 CH=1 Name="ＢＳ日テレ　４Ｋ" Signal=100.00dB
  ```

  CH=0 はスキャンで最初に選局するチャンネル。**冷えた BonDriver は最初の
  `SetChannel` のあと数秒間 `GetSignalLevel` に 0.00 を返し続ける**(実際には
  選局できている)。次の CH=1 は即座に 100.00 を返しているとおり、遅いのは
  暖機の一度きり。2秒の窓では足りなかった。

  対応: **そのスキャンでまだ一度も使える信号を見ていない間だけ、窓を 15 秒へ
  延ばす** (`scan_scheduler.rs::signal_sample_window_ms`)。一度でも信号を見たら
  以後は元の 2 秒へ戻す。窓を一律に延ばせない理由は、Windows の
  `last_channel_locked()` が常に `None` を返すこと
  (`bondriver/windows.rs`) — 全チャンネルが「受信できるかもしれない」扱いに
  なるので、UHF 全帯域スキャンでは空き約40チャンネル全部が延長分を払う。
  暖機モードの総時間には 45 秒の上限を置いて、最初のチャンネルが本当に空だった
  場合も数チャンネルで打ち切る。
- **実測**: `/mirakurun/api/services/1100141/stream` は競合時503、再試行時も実TS未取得。
  視聴成功、H.265映像、EIT/H-EIT、WOWOWのACAS復号は未確認。

- **生TS配信は検証済み。** 実機 (BonDriver_dantto4k ラッパー、`stream_format=ts`) で
  同一チャンネル (BS朝日4K / SID 151) を 150 秒流し、f4824d0 と 70dce4c を比較した。

  | 指標 | f4824d0 (修正前) | 70dce4c (修正後) |
  |---|---|---|
  | ネイティブ `GetTsStream` 呼び出し | 399MB に対し **15 回** | 484MB に対し **1287 回** |
  | `max_chunk` | 8.7MB → 68,391,204 と**単調増加** | **1,084,384 で一定** |
  | `pending_peak` | 68,129,060 まで増加 | **822,240 で一定** |
  | 滞留時間 (18Mbps 換算) | 約 30 秒 | 約 0.4 秒 |
  | 到着間隔 90ms 以上 | 229 / 4627 回 | 139 / 4551 回 |
  | 到着間隔 p99 | 173ms | 144ms |

  修正前は pending を 256KB ずつ drain する各 iteration で `WaitTsStream(100ms)` を
  呼び、その間にドライバ側が次の chunk を溜める正のフィードバックで遅延とメモリが
  発散していた。reader は `remaining > 0` の間 wait を省略し、read buffer を実測
  chunk へ追従させる (実機では 262144 → 2097152 へ一度だけ拡張し、以後不変)。
  256MiB 超過時は任意位置で捨てて継続せず、reader 全体を `ReaderFailed` として
  再 open する。

  TS の内容も検証済み: 223,101 packets すべて `transport_scrambling_control = 0`
  (復号済み)、continuity counter の不連続 0 件。

  残っている挙動: 300〜450ms の到着間隔が数十秒おきに十数回まとまって出ることがある
  (180 秒の測定で t=155〜168s に集中)。発散は止まったが原因は未特定。
  録画とプレイヤーの H.265/2160p 表示は未検証。
- **修正版 dantto4k のビルド確認**。手元では tsduck が無くビルドできていない
- **ダッシュボード (Vue) のフォーム露出**。Web API 側は対応済みで、
  `GET/POST/PATCH /api/bondrivers` が `stream_format` と `disable_b25` を
  読み書きする。画面から設定できるようにするには `web-ui/` 側の作業が要る
- **Drop カウント**: 実機の PID 別集計では全 PID に少量の Drop が出ていた
  (映像 794484 パケット中 57)。変換器が PSI を再生成する際に連続性カウンタが
  飛んでいる可能性がある。ダッシュボードの品質表示に常時 Drop が出るなら、
  4K では計上の仕方を見直す必要がある
- **Mirakurun 互換 API**: 出力は `FourK → "BS4K"` / `"CS4K"` (NID `0x000C` は
  `CS4K`、それ以外の 4K は `BS4K`)。入力は `BS` も `BS4K`/`CS4K` も受け付ける
  (`web/mirakurun.rs`)。互換ターゲットは Mirakurun `4.3.0-stuayu` で、その
  `ChannelType` に 4K の型があることを EPGStation の実コードで確認済み —
  根拠と判断、および EPGStation 側でチャンネルが再登録される影響は
  `docs/EPGSTATION_COMPAT.md` §4 に記載。
  EPGStation が 4K サービス (H.265 / 2160p) を録画・再生でどう扱うかは未検証。
  dantto4k の README には PT4K + Mirakurun 運用時のタイムアウト問題への言及が
  あり、本プロジェクトの Mirakurun 互換 API でも該当する可能性がある
- **Linux**: 変換は CLI パイプなので方式としては動くはずだが、Linux 側で 4K
  チューナーの生 MMT/TLV をどう読み出すか (DVB 経由の可否) は未検証

## なぜソースを取り込まない (CLI に留める) のか

- dantto4k は**アプリケーション**であってライブラリではない
  (`dllmain.cpp` / `bonTuner.cpp`)。ライブラリ境界を切り出す作業が要る
- ビルドに tsduck・OpenSSL・PC/SC を引き込む
- ライセンスは Apache-2.0。本リポジトリ root は GPLv3 なので取り込み自体は
  可能だが、各クレートが宣言している `MIT OR Apache-2.0` の MIT 側を潰す
- プロセス分離なら、変換器の更新に追従するのがバイナリの差し替えだけで済む

Rust での再実装は MMT/TLV 逆多重化・MPU/MFU 再構成・MMT-SI→PSI/SI 変換・
ACAS (AES)・ARIB B24 変換を全部書くことになり、得るものに対して割に合わない。

## macOS の CATV トラモジ (ISDB-C / TSMF / 生TLV)

`px4daemon:` バックエンドは DriverHost_PX4 の ISDB-C 対応を利用できます。
物理チューニング空間 3 は `CATV`、channel 0〜50 は C13〜C63、51〜100 は UHF 帯の
U13〜U62 (中心 473 MHz から 6 MHz 間隔、補正なし) です。空間 4 は `CATV-TLV` で、
空間 3 と同じ周波数を TSMF Relative stream 0 の生TLVとして選局します (下記
「1台の受信機で通常TSと4Kを切り替える」)。
既存の空間 0 (GR)、1 (BS)、2 (CS) の番号は変更しません。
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
| `+tlv` | 旧方式。空間 3 自体を生TLVにする。空間 0〜2 はチャンネルを列挙せず、空間 4 も出さない。新規登録では使わず、空間 4 を使う |
| `+qam=64` / `+qam=256` | CATV の変調方式を固定。省略時は空間 3 は自動判定、空間 4 は 256QAM |
| `+coffset=-275` | CATV 全チャンネルで使う固定周波数補正 (符号付き kHz) |
| `+j83b` | 空間 3 を J.83 Annex B の配置 (93.25 MHz から 6.5 MHz 間隔、77 波) にする。実験的・未検証 |

例: `px4daemon:any+tlv+qam=256` を `stream_format='mmttlv'` で登録すると、
C22 は space=3/channel=9、C23 は space=3/channel=10 で選局できます。
**`+tlv` は生TLVを返すため、必ず `bon_drivers.stream_format='mmttlv'` で登録します。**
188バイト TS 境界を前提にした B25・同期整列・SI解析へ直接渡せません。
既存の `tuner/mmt_pipe.rs` が dantto4k へ渡し、TS 変換・復号後に broadcast します。

変調方式の自動判定は、使い捨ての受信機セッションで capture を開始してから
SET_PARAMS (MODULATION=0) → TUNE → GET_PARAMS を実行し、確定した64/256QAMを読みます。
そのセッションを停止・CLOSE して、本番用に OPEN し直して固定QAMで選局します。
判定結果は (制御ソケット, 周波数) ごとにプロセス全体で保持します (以前は受信機ごとで、
リーダーはチャンネル切り替えのたびに作り直されるため、毎回判定し直していました)。
空間 4 は 256QAM 固定なので判定しません。USB 入力パケット数を確認するために capture が
必要ですが、capture 中の選局では PURGE 後も旧データが漏れるため、この二段階に分けます。
判定用セッションは px4rec と異なりデータソケットを接続しません。
ReceiverBase::StreamBuffer::Write の入力計数はリング書込みより前で、
PxMltReceiver::SetCapture(true) が受信を開始するため、データ購読は不要です。
旧データ接続の終了処理が本番ストリームを停止する競合も避けられます。
この購読なしの判定手順はコード上の確認に留まり、recisdb-proxy での実機検証は未実施です。

初回の本番選局はデータ接続・SET_DATA_ID → SET_PARAMS → TUNE → PURGE → capture開始です。
既知のQAMへの再選局は従来どおり capture を止めず SET_PARAMS → TUNE → PURGE とします。
ISDB-T/S/C の系統を跨ぐ選局では OPEN し直します。

### 搬送波の種類と登録する系統 (2026-10 実機確認)

CATV には性質の違う搬送波が混在し、1つの受信機パスでは全部を読めません。
PX-MLT5PE と J:COM の回線で C13〜C63 を掃引した結果は次のとおりです(51ch 中 34ch がロック)。

| 搬送波 | `px4daemon:N` (`+tsmf` なし) | `px4daemon:N+tsmf=0` |
|---|---|---|
| 地デジ再送信・単一TSの BS トラモジ | 読める | 読める |
| 多チャンネル (NID `0xFFFE`、1搬送波に 2〜6 サービス) | 読める | **TS が出ない** |
| TSMF 多重の BS トラモジ (この回線では C19・C60) | **NID を確定できない** | 読める |
| 生TLV (この回線では C22) | TS として読めない (`+tlv` と `stream_format='mmttlv'` が要る) | 同左 |

全局を拾うには、`+tsmf` なしの系統と `+tsmf=0` の系統を別々に登録してスキャンします。
`+tsmf=1` 以降は、この回線ではどの搬送波も空でした(回線によって異なります)。

`+tsmf` なしで TSMF 多重の搬送波を読むと、複数 TS の PSI が混ざって NIT が組み上がらず、
NID を確定できません。スキャナは **NID を確定できなかった搬送波のサービスを登録しません**
(物理チャンネルの行だけ残します)。以前は `nid=0` の行として登録され、放送種別の分類も EPG の
突き合わせもできず、EPG スケジューラが存在しない mux を選局しに行っていました。既に入っている
`nid=0` の行は EPG の巡回対象から外れますが、行自体は残ります。その搬送波を `+tsmf=N` の系統で
再スキャンしても、別ドライバの行なので消えません。不要なら該当ドライバの行を削除してください。

回線の中身は診断テストで確認できます。全チャンネルの選局結果・ロック・C/N・2秒間の受信量・
PID の内訳を出します。

```bash
PX4_TEST_SWEEP_RECEIVER=px4daemon:4 \
  cargo test -p recisdb-proxy --lib hardware_catv_sweep -- --ignored --nocapture --test-threads=1
```

`PX4_TEST_SWEEP_CHANNELS=6,47` のように対象を絞れます。実機テストは同じ受信系統を掴むので、
複数を同時に走らせると `Operation already in progress` で失敗します。`--test-threads=1` を付けてください。

### XIT-SQR100 での 4K 実機確認 (2026-10-29)

`px4daemon:any+tlv+qam=256` 系統で、生TLVを10秒取り込み dantto4k に通した結果です。

| 周波数 | 受信レベル | 結果 |
|---|---|---|
| 167 MHz (ch 9) | — | 64/256QAM・自動判定いずれもロックしない |
| 225 MHz (ch 10) | 約 29 dB | 4K HEVC と音声を復号できるが、TLV が約 0.3〜0.8% 欠ける。映像はブロック状に崩れる |
| 569 MHz | 約 39 dB | NHK BS8K。8K は複数の搬送波に分けて送られ、この1波だけでは映像も NIT も揃わない (TLV が約30%欠けて見えるのもこのため)。視聴・登録はできない |
| 587〜605 MHz | 約 39 dB | TLV の欠けは 0.01% 未満 |
| 611 MHz | 約 39 dB | TSMF ヘッダーの stream_type が 1 (TS)。生TLVは出ない |

225 MHz の欠けは受信エラー (TEI) によるものです。DriverHost の `TSMF stats` で
TEI が入力の約 0.19% あり、TEI 付きのパケットを TLV 再構成で捨てるため、その位置の TLV
(約 1.3KB) が丸ごと失われます。同じ構成の 587〜605 MHz では TEI が 0 なので、ソフトの
問題ではなく受信レベル (CN 比) の不足です。ブースター・分配器・ケーブルを見直してください。

周波数補正は 225 MHz で `+coffset=0` が最も悪く (欠け 0.7〜0.8%)、-250〜-375 kHz で
0.3〜0.5% に下がりました。既定の補正 (C22 相当で -350 kHz) を使うため、この系統では
`+coffset` を付けずに登録します。

同じ DriverHost の受信機を複数のドライバ (`+tlv` の有無や `+coffset` 違い) で登録すると、
recisdb-proxy からは別のチューナーに見えますが、物理受信機は共有です。片方の視聴が終わった
直後の keep-alive (既定60秒) 中に、もう片方を開くと DriverHost が EALREADY で断ります。
この場合は、同じ制御ソケットを使う他ドライバの keep-alive 読み取りも回収して再試行します
(`TunerPool::reclaim_keepalive_leftovers_on_path`)。以前は同じパスしか回収せず、HTTP 503 に
なっていました。

プレビューは 2026-10-30 に BS-TBS 4K で確認しました。HTTP プレビューは H.264 1280x720・
AAC 2ch で 30 秒分をデコードエラーなしで取得でき、ダッシュボードの「チャンネル」から
Chrome で再生すると 1280x720 で再生が進み、音声もデコードされました。このホストの
`preview-4k` は音声なしの設定になっていましたが、音声が出なかった原因は上記の dantto4k の
MPU 番号の不具合だったため、音声付き (`-map 0:p:{SID}:a:0?` と AAC 再エンコード) に戻しました。

`stream_format='mmttlv'` の系統のスキャンは次のように扱います (TS の系統は従来どおり)。

- 1チャンネルの解析は最大60秒 (`ts_read_timeout_ms` が長くてもこれで打ち切る)。変換後の
  PAT/NIT/SDT は数秒ごとに出るので、60秒で揃わない搬送波は待っても揃わない
- 生TLVが1バイトも来ない (TLV ではない多重) か、60秒流れても NIT が無い (8K の一部の
  搬送波など) ときは再試行しない。以前は 300秒×3回で1波15分かかっていた
- サービスを1件も含まない PAT では解析を完了にしない。TLV が欠けると dantto4k が空の PLT
  から空の PAT を作ることがあり、それで「NID は取れたがサービス0件」になっていた

### 1台の受信機で通常TSと4Kを切り替える (2026-10-30)

以前は同じ受信機を「TS 用」と「4K (`+tlv`, `stream_format='mmttlv'`) 用」の別ドライバとして
登録していました。recisdb-proxy からは別チューナーに見えるため、片方の keep-alive 中にもう片方を
開くと DriverHost が EALREADY で断り、切り替えのたびに回収と再試行が挟まっていました。

現在は **1つのドライバ (`+tlv` なし) で両方を扱えます**。

- 空間 3 (`CATV`): 通常の ISDB-C TS。C13〜C63 と UHF 帯 U13〜U62
- 空間 4 (`CATV-TLV`): 同じ周波数を TSMF Relative stream 0 の生TLVとして選局 (256QAM 固定)

TS か TLV かはドライバではなく選局ごとに決めます (`bondriver::tune_delivers_tlv`)。
`tuner/acquire.rs` は空間 4 の選局にだけ dantto4k を挟み、B25 を止めます。スキャンも空間 4 だけ
変換器を通します。ドライバの `stream_format` は `ts` のままです。

登録例 (この回線は全搬送波が 256QAM なので固定し、QAM 自動判定の時間を省いています):

```text
px4daemon:any+qam=256@<制御ソケット>   stream_format=ts  disable_b25=false
```

CAS は放送ごとに分かれます。

| 選局 | 復号 |
|---|---|
| 空間 0〜3 の TS (地デジ・BS・CS・CATV) | libaribb25。カードは NID ごとの読み取り装置表 (`boncaslink_network_readers`) で選び、未登録の NID は既定のカード (B-CAS。XIT-SQR100 内蔵スロット) |
| 空間 3 の TS 形式 4K (NID `0xFFF7`、ショップチャンネル4K など) | libaribb25。上の表で `0xFFF7` を ACAS の BonCasLink に向ける |
| 空間 4 の TLV (BS4K) | dantto4k。`[mmttlv]` / `boncaslink_settings.mmttlv` の BonCasLink (ACAS) |

既定のカード (カードリーダー未選択時) は、設定した BonCasLink (`[b25] boncaslink_server`) →
ローカルの PC/SC → PX4 内蔵カード → NID 専用の BonCasLink の順に試します。以前は NID 専用に
登録した BonCasLink (この環境では `0xFFF7` 用の ACAS) が先頭に並び、地デジ・BS・CS の ECM まで
ACAS へ送られて約95%がスクランブルのままでした (`b25-sys` の `prepend_reader` /
`merge_px4_readers`)。

ドライバの `disable_b25` は TS 側にも効くため、統合したドライバでは `false` にします。
4K (NID `0x000B`/`0x000C`) と空間 4 は `b25_enabled_for` と変換器の有無で B25 を通らないので、
`disable_b25` で止める必要はありません。

空間 4 のスキャンはロックした搬送波を全部回ります。TS だけの搬送波で待たないよう、次のように
打ち切ります。

- TLV の選局で4秒間1バイトも来ない (TSMF でない搬送波) — 以前は10秒
- 来たデータが 188 バイト周期の `0x47` (TS 形式の TSMF) — 即座に打ち切り、再試行しない

スキャンの時間上限は `scan_timeout_secs` (既定900秒) と「チャンネル数 × 12秒」の大きい方です。
GR + BS + CS + CATV 101 + CATV-TLV 101 の 276 チャンネルでは約55分になります。上限はチャンネルの
間で判定し、上限までに見つかった分は登録します。以前は外側の `tokio::time::timeout` で打ち切って
いたため、スキャンのスレッドが受信機を掴んだまま走り続け、結果は捨てられ、次のスキャンがそれと
並行して全チャンネル EALREADY で失敗していました。

#### 選局の速さ

チャンネル切り替え1回あたりの内訳と対策です (XIT-SQR100、ISDB-C 256QAM)。

| 段階 | 以前 | 現在 | 対策 |
|---|---|---|---|
| 旧リーダー停止後の CLOSE → OPEN | 約0.4秒 + EALREADY 再試行 0.3秒 | 0 | 受信機を3秒間保持して次の選局で引き継ぐ (下記) |
| QAM 自動判定 | 周波数ごと・毎回 (数秒) | 初回だけ | 判定結果をプロセス全体で保持。空間 4 は判定しない |
| TUNE (ロック待ち) | 約1.5秒 | 約0.9秒 | DriverHost がロック時に FEC 計数を 250ms 間隔で3回読んでいた待ちを削除 (px4_drv `driver/cxd2856er.c`) |
| SetChannel 後の待機 | 0.5秒 | 0 | px4daemon は SetChannel がロックと PURGE まで済ませるので不要 (PURGE 後に 50ms 置いてから捨てる。下記) |

実測 (HTTP `/api/stream/service/:id` で TS↔4K を交互に切り替え、要求から最初のバイトまで):
以前は約2.8秒 (TS と 4K が別ドライバで、keep-alive の回収と再試行が挟まっていた)、
現在は 1.2〜1.7秒です。SetChannel 自体は約1.8秒から約1.1秒になりました。

選局直後の TS 欠け: DriverHost の XIT-SQR100 の受信バッファ (`ReceiverMaxPackets`) が
2048 パケット (約0.1秒分) しかなく、リーダーが選局直後に B25 の初期化などで読み出しを止めると
溢れて、全 PID に continuity error が出ていました (1チャンネルあたり 25〜50 件、TEI は 0)。
px4_drv の `macos/DriverHost_PX4.ini` で XIT-SQR100 だけ 16384 パケット (約1秒分) にし、
0〜2 件 (起動直後の最初の選局だけ 10 件前後) になりました。PURGE は応答のないコマンドで、
DriverHost の書き込みスレッドが PURGE 前に取り出した分が後から届くため、PURGE を送ってから
50ms 待って読み捨てます (`purge_ts_stream`)。

視聴 (HTTP/Mirakurun) の要求が、EPG 取得などの起動途中のリーダーに受信機を取られていた場合
(`Warming`)、以前はその場で 503 にしていました。起動途中のリーダーは退かせませんが、起動後は
優先度の高い視聴が奪えるので、最大8秒まで待って選局し直します (`channel_resolve::try_acquire`)。

受信機の引き継ぎ (`px4_daemon.rs` の parking): リーダーが終わると `Px4DaemonTuner` は受信機を
CLOSE せず、制御・データ接続ごと3秒間保持します。同じ制御ソケットで新しい受信機を開くと、それを
引き継いで SET_PARAMS → TUNE → PURGE だけで選局します (BonDriver の SetChannel と同じ経路)。
OPEN が EALREADY で断られたときは、終了処理中の受信機が保持されるのを最大1.5秒待ちます。
データ接続が切れた・制御通信が失敗した受信機は引き継ぎません。

### BS8K (複数搬送波の合成、2026-10-30)

BS8K は1波 (256QAM 約 38 Mbps) に収まらないため、ケーブルでは3波に分けて送られる (この環境では 569 / 575 / 581 MHz)。各波は拡張 TSMF で、ヘッダーの拡張領域で次を見分ける。

- **群:** `group_id` (8)、`number_of_carriers` (3)、`carrier_sequence` (1〜3)
- **フレーム位置:** 4フレームで1周する `frame_position`

合成の規則は情報通信審議会 放送システム委員会の報告 (「ケーブルテレビにおける超高精細度テレビジョン放送の導入に関する伝送方式の高度化提案」4.7 節) による。

- 各波のスーパーフレーム (4フレーム) の先頭をそろえる。
- 同じスロット番号を第1→第2→第3の順に1つずつ取る。

1波だけを見ると、7スロットにまたがる TLV が 2,566 件中 6 件しかつながらない。スロット単位で波をまたいでいるためで、1台のチューナーでは受信できない。

**実装:**

- **px4_drv:** `TSMF_MODE=2` で、受信機が TSMF ヘッダーと NULL を含む全スロットをそのまま出す (`ReceiverBase::StreamBuffer::SetRawPassthrough`)。
- **recisdb-proxy:** 空間 5 `CATV-8K` を新設した。チャンネルは群の第1搬送波の周波数 (BS8K は U29)。
- **選局の流れ:**
  1. 第1搬送波を受信してヘッダーを読む。
  2. ±60 MHz の範囲で同じ群の残りの波を別の受信機で探し、見つけた周波数を覚えておく。
  3. `bondriver/tsmf_bond.rs` で合成し、生 TLV として dantto4k へ渡す。
- **位相合わせ:** 受信機ごとにデータの届く時刻がずれる。`frame_position` は 0〜3 しかなく4フレーム単位のずれを区別できないため、候補の組み合わせごとに合成して、TLV の長さと次の TLV の開始位置が合う割合で選ぶ。
- **自動の合わせ直し:** どれかの波でデータが欠けたとき、または TLV が半分以上壊れたとき。
- **スキャンでの扱い:** 第2・第3搬送波 (U30・U31) と、TSMF でない波は「チャンネルではない」として扱う。

**必要なもの:** 同じ DriverHost_PX4 に ISDB-C を受信できる受信機が3つ。

- XIT-SQR100 (1つ) だけでは、選局時に「3-carrier group needs 3 free ISDB-C receivers」で失敗する。
- PX-MLT5PE (5つ) を接続すると受信できる見込み。
- 合成した 8K の TLV を dantto4k が処理できるか (7680x4320 HEVC、約 100 Mbps) は未確認。

**確認済み:**

- 合成器の単体テスト: 3波で受信開始のずれが異なる場合に、元の TLV と1バイトも違わない。途中でデータが欠けた後も合わせ直す。
- 実機 (XIT-SQR100):
  - 569 MHz を「群8の第1搬送波 (3波)」と判定した。
  - 575 MHz を「第2搬送波なのでチャンネルではない」と判定した。

**ハードウェア試験:** `PX4_TEST_BOND_RECEIVER=px4daemon:any+qam=256@<ctrl socket> cargo test --lib hardware_bs8k -- --ignored`

**2026-12-30 の修正 (実データで見つけた 2 件):**

- **ポインター 184 の先頭パケット。** 前の TLV がパケットの終わりでちょうど終わると、そのパケットは「ポインター 184」の先頭パケットになる (次の TLV は次のパケットの先頭から始まる)。以前の合成器はこれを壊れたパケットとして捨て、前の TLV を丸ごと落としていた。TLV の連鎖は壊れないので、合成の統計にも出なかった。PX-MLT5PE で 30 秒受けた 3 波では、MMTP の欠落が HEVC 37 件 (20 万 8 千件中)、音声 11 件 (1,394 件中) あり、修正後はすべての PID で 0 件になった。
  - 1 波から TLV を取り出す px4_drv の `tsmf.c` (`tsmf_extract_tlv`) と `ReceiverBase::StreamBuffer::TsmfExtractTlvPacket` も `start >= 188` で捨てている。4K でも同じ欠落が起きうる (未確認)。
- **位相合わせの誤判定。** BS8K の TLV は NULL TLV でパケットの終わりまで詰めることが多く、「ポインター 0 の位置への到着」は位相がずれていても起きる。ずれた組み合わせが「良 1109・悪 64」の点を取って同期し、TLV が半分以上壊れて合わせ直す、を繰り返していた (21 秒で 3 回、出力が約 1 割欠けた)。ポインター 0 への到着は数えないようにした。

### BS8K を BonDriver で合成する (`tsmfbond:`、Windows / BonDriverProxyEx 経由)

px4daemon 以外の環境 (Windows の BonDriver、BonDriverProxyEx 経由) では、搬送波ごとに別の BonDriver を開き、recisdb-proxy が合成する。

- **チューナーパス:** `tsmfbond:<空間>/<ch1>,<ch2>,<ch3>|<BonDriver 1>|<BonDriver 2>|<BonDriver 3>` を `bon_drivers.dll_path` に登録する。
  - `<空間>/<chN>` は N 本目の BonDriver で選局する空間・チャンネルの番号。各チャンネルは **TSMF ヘッダーを含む全スロットをそのまま出すもの** でなければならない (TSMF の TS 選択や TLV への組み直しをすると合成できない)。並べる順は問わない (TSMF ヘッダーの `carrier_sequence` で並べ直す)。
  - BonDriver は搬送波ごとに別のファイル (DLL の複製) にする。同じ DLL を 2 回読み込むと同じモジュールになり、インスタンスを共有する BonDriver があるため。
  - このドライバは空間 0・チャンネル 0 (`BS8K`) だけを持つ。`stream_format` は自動で TLV 扱いになる (`bondriver::tune_delivers_tlv`)。スキャンも同じ経路で SDT を取る。
- **合成:** `bondriver/bonded.rs` の `BondedSource` が各 BonDriver を読み、`tsmf_bond.rs` の合成器に受信時刻付きで渡す。選局時に各搬送波の TSMF ヘッダーを読み、群・搬送波数・順序がそろわなければ「Channel not available」で失敗する。
- **片系が欠けたとき:** 合成は全搬送波がそろわないと出力しない。受信は続いているのに 10 秒間 TLV が出なければ、読み出しをエラーにしてリーダーを止める (ログに来ていない搬送波の番号が出る)。黙って空のまま録画を続けない。
- **復号:** 合成した TLV は受信機側で復号されていない。B61 は TLV を入力にとるので、1 波ずつでは掛けられない (BonDriverProxyEx の B61 は使えない)。合成の後で次のどちらかで復号する。
  - `[mmttlv] bond_descrambler_command` を設定したとき: 合成した TLV をこの外部プログラム (標準入力の TLV を復号して標準出力へ書くもの) に通してから、生 TLV のクライアント (`format=tlv`、`RawTlv=1` の EDCB) と変換器 (復号済みとして扱う) に渡す。B61Decoder.dll を使う例: `b61pipe.exe` (ソースは `/Volumes/KIOXIA/prog/tmp/bs8k-bond/ensei/b61pipe.cpp`、B61Decoder.dll と BonCasClient の winscard.dll を同じフォルダに置く)。
  - 設定しないとき: 変換器に CAS 設定 (`boncaslink_server` など) を渡して復号させる (`upstream_descrambled` は無視する)。生 TLV は復号されていないので、生 TLV のクライアントには渡さない (`format=tlv` は 406、`RawTlv=1` の BonDriver は TS)。
- **チューナーの数:** 1 選局で物理チューナーを搬送波の数 (3) だけ使う。recisdb-proxy は合成ドライバを 1 本のドライバとして数えるので、同じチューナーを使う他のドライバと合わせて物理チューナーの数を超えないよう、`max_instances` を決める (超えると選局が失敗する)。
- **ensei での前提 (未実機確認):** 本番の BonDriver_PX-MLT (旧版) の ChSet は常に TSMF の TS 番号を持つため、全スロットを出せない。新しい px4_drv (TSMF の項目を書かない ChSet 行で全スロットを出す版、`C:\DTV\test-maccore` の DLL と DriverHost) と、569/575/581 MHz の行 (`b29	0	0	79	0	569000	0	256` など) が要る。DriverHost の `DiscardTsmfHeaderPackets` は使わない (ヘッダーを捨てると合成できない)。BonDriverProxyEx 経由にするなら、クライアント DLL は `B25=0`、`B61=0` にする。

**実データでの確認 (2026-12-30、ensei の PX-MLT5PE、3 受信機で同時に 30 秒):**

- 各波 145,731,584 バイト、ヘッダーの連続性の欠け・TEI・同期外れはいずれも 0。
- 実際の受信時刻 (GetTsStream ごとの時刻) で再生して合成: 最初の TLV まで 210 ms、合わせ直し 0 回、壊れた TLV 0 件、出力 420,978,355 バイト。
- MMTP の欠落: 全 PID で 0 (HEVC 7680x4320 は 208,872 件、音声 1,405 件)。
- 合成の後で B61Decoder.dll で復号し、dantto4k (`--frontend-descrambled`) で TS にして ffmpeg で HEVC 7680x4320 を 411 フレーム (約 7 秒分)、AAC を 317 フレーム復号できた。
- 以前の別の採取 (21 秒) でも、独立に書かれた Python の合成と出力が 1 バイトも違わなかった。

空間 5 を追加したことで、空間の列挙が変わった。.ch2 / ChSet を使うクライアントは再生成が必要。

### J.83 Annex B (px4_drv の実験機能、未検証)

px4_drv は `DriverHost_PX4.ini` の `ExperimentalJ83B=true` で、ISDB-C の選局を J.83 Annex B
(256QAM / 5.6 Msps) に置き換えます。**J.83B の信号がある環境では、px4_drv・recisdb-proxy とも
未検証です。** px4_drv の実装から分かる制約と、recisdb-proxy 側の扱いは次のとおりです。

- **px4_drv の版によっては C/N を取得できません。** `experiment/j83b` ブランチの初版は J.83B で
  統計取得を意図的に失敗させていました。recisdb-proxy はこれを「信号なし」と区別し、復調器が
  ロックを報告していれば信号強度なしでチャンネルスキャンを続けます(以前は 0.0 dB を「弱すぎる」と
  判定して全チャンネルを捨て、1局も登録できませんでした)。その版ではダッシュボードの信号強度は
  0.0 dB のままです。px4_drv の `ede6cc1` 以降は ISDB-C と同じ推定値を返します。
- **この区別ができるのは `px4daemon:` バックエンド(macOS)だけです。** Windows の BonDriver は
  「測れない」と「信号なし」をどちらも 0 で返すため、同じ判定ができません。Windows では px4_drv を
  C/N を返す版へ更新してください。
- **搬送波は C チャンネル(6 MHz 間隔)に乗りません。** スカパー!プレミアムサービス光は
  93.25 MHz から 6.5 MHz 間隔で、`px4daemon:` の CATV 空間(C13〜C63 固定)では選局できません。
  Windows の BonDriver は ChSet に中心周波数を直接書けます(px4_drv に定義ファイルを同梱)。
  `px4daemon:` では受信機パスに `+j83b` を付けると、空間 3 が CATV ではなく J.83B の配置
  (`H01`〜`H77`、channel 0〜76 = 93250 + 6500 × channel kHz)になります。
  例: `px4daemon:3+j83b`。`+lnb` 以外の接尾辞(`+tsmf` / `+tlv` / `+qam` / `+coffset`)とは
  併用できません。デーモン側で `ExperimentalJ83B=true` にしていないと、ISDB-C として選局され
  ロックしません。周波数がデーモンへ正しく渡ることは実機で確認していますが、J.83B の信号での
  ロックは未検証です。
- **`+tsmf=N` / `+tlv` は使えません。** J.83B は TSMF を使わないので、px4_drv は TSMF 指定つきの
  選局を拒否します(選局エラーになります)。`+tsmf` なしの系統で登録してください。

通常の CATV スキャンは C13〜C63 の全51チャンネルを対象とします。`+j83b` の空間3は
H01〜H77 の77波を対象とします。daemon の `ExperimentalJ83B=true` はその PX-MLT デバイス上の
ISDB-C 選局すべてを J.83B (256QAM / 5.6Msps) にするため、CATV トラモジ用と J.83B 用で
デバイスを分けてください。同じデバイスで `px4daemon:N` と `px4daemon:M+j83b` を併用すると、
CATV 側のスキャンは0件になります。
物理空間 0〜2 の番号は保持されますが、スキャンで DB に局が増えると、
クライアント向け仮想インデックスが変わる場合があります。
スキャン後は TVTest の `.ch2` / EDCB の ChSet を再生成してください。

実機テストは通常の `cargo test` では実行されません。CATV 信号とデーモンがある環境で、
対象だけを明示して実行してください。

```bash
cargo test -p recisdb-proxy hardware_catv_c13_streams_ts -- --ignored --nocapture
cargo test -p recisdb-proxy hardware_catv_c22_streams_contiguous_tlv -- --ignored --nocapture
```

`PX4_TEST_CATV_RECEIVER` (既定 `px4daemon:any`) と `PX4_TEST_TLV_RECEIVER`
(既定 `px4daemon:any+tlv`) で受信機パスを変更できます。
C13 テストは TS の同期と TEI、C22 テストは 0x7F 同期と長さフィールドを使い、
読み取りチャンクを跨いでも連続した TLV パケット境界が保たれることを確認します。

## BS8K (3 搬送波の合成)

CATV の BS8K は、1 本の TLV ストリームを 3 つの搬送波に分割して送られます。recisdb-proxy は
次の形式の `dll_path` を持つドライバを、合成した 1 本の `mmttlv` ドライバとして扱います。

```
tsmfbond:<space>/<ch1>,<ch2>,<ch3>|<DLL1>|<DLL2>|<DLL3>
```

- 各チャンネルは TSMF を分離しない指定のもの (stuayu/px4_drv の 5 列 ChSet で TS 番号 `15`)。
- 各 DLL は `B25=0`・`B61=0` のクライアント DLL の複製。
- 復号は合成後に行うため、`[mmttlv] bond_descrambler_command` に [`tools/b61pipe`](../tools/b61pipe/README.md) を指定。
- 物理チューナーを 3 本使うため、`max_instances` は 1。
