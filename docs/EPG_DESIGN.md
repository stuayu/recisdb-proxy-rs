# EPG(番組表)収集・配信設計

recisdb-proxy の番組表データがどこから来て、どう保存され、どう読まれるかの台帳。
実装は 2026-09 時点のコードに対応する。

## 全体像

```
チューナーリーダースレッド (tuner/shared.rs)
  └─ 生TS (B25デコード前) を毎チャンク EpgCollector に渡す
       EpgCollector (tuner/epg_collector.rs)
         ├─ PID 0x0012/0x0026/0x0027 の EIT パケットを SectionCollector で再組み立て
         ├─ section単位のversion記録で同じEITの再送をparse前に除外
         ├─ EitTable::parse (ts_analyzer/eit.rs) でイベント抽出
         └─ ProgramUpsert をプロセス全域 mpsc チャネルへ送信
             EpgWriter (epg_writer.rs, tokioタスク)
               ├─ (nid, sid, tsid, event_id) でメモリ上デデュープ
               ├─ 10秒 or 500件ごとに programs テーブルへ一括UPSERT
               ├─ Mirakurunイベントは内容が変わった番組だけ配信
               ├─ programs由来coverageは成功upsertがある場合に最大60秒ごと更新
               └─ 約5分ごとに終了後24時間経過した行を削除
                   programs テーブル (database/program.rs, Migration 015/025/026/042)
                     ├─ GET /api/programs        (web/api/programs.rs, ダッシュボード)
                     ├─ GET /api/programs/services (同上, 番組表の列=番組のあるサービス)
                     └─ GET /api/programs (Mirakurun互換, web/mirakurun.rs)

収集状況は `EpgProgress` (`tuner/epg_progress.rs`) を介して `spawn_si_collector` と
EPG schedulerで共有する。reader起動ごとに `reset()` し、collectorが受信したEIT sectionを
`EpgSectionTracker` (`ts_analyzer/eit_tracker.rs`)へ記録する。

同じ section の同じ version は `(PID, table_id, service_id, TSID, ONID, section_number)`
で記録し、イベント行のparseとwriter送信を省く。sub-table単位のversion記録は別に残し、
古いversionを拒否する。writer queueが満杯で行を1つでも送れなかったsectionは記録せず、
再送で再試行する。metadata-only collectorも同じcollector寿命内で重複を除く。metadata行は
同じdwell中にメモリへ蓄積してから一括送信するため、送信失敗時の個別巻き戻しは行わない。
空sectionは正常な受信として処理済みにする。`EpgProgress.observe` は重複sectionでも受信時刻を
更新し、coverage flusherが `last_eit_received_at` に反映する。flusherが見るのは重複も数える
`reception_counter` で、dwell判定の `progress_counter` は新しいsection・新versionでしか進めない
(重複で進めると「進捗が止まった」検出が効かず、スキャンが上限時間まで居座る)。

`refresh_epg_coverage` は補助指標の全program集計なので、writerでは成功upsertがあり、前回から
60秒経過したときだけ実行する(初回flushは即時可)。書き込み群は1 transaction。prune後は
間隔に関係なく更新する。section completion/coverageの正は引き続き `section_coverage_until`。
```

## 映像・音声コンポーネント

`EitTable::parse` はイベント記述子ループから `component_descriptor` (0x50) と
`audio_component_descriptor` (0xC4) を解析する。映像は `streamContent` / `componentType` から
Mirakurun形式の `type` / `resolution` を導出し、元の `streamContent` / `componentType` も保持する。
音声は `componentType` / `componentTag` / `isMain` / `samplingRate` / `langs` を保持する。
未知の音声サンプルレートは `-1`、未知・不正な言語コードはMirakurun互換の `etc` とする。

`ProgramUpsert` はEpgWriter経由で `programs.audios` / `programs.video` にJSONとして保存する
(Migration 042)。記述子の無い入力は既存値をNULLで上書きしない。ノード間EPG同期とMirakurun
イベント配信にも同じコンポーネント値を含める。旧DB行は新列NULLのまま保持し、次に記述子を
含むEITを受信した時点で情報を保存する。

Mirakurun互換 `/mirakurun/api/programs` は情報がある場合 `audios` 配列と `video` オブジェクトを
返す。音声情報が無い番組では `audios` を省き、KonomiTVの旧形式音声参照向けに
`audio: { componentType: 0, samplingRate: 0 }` を返す。KonomiTVは `Program.py:403-408` で
`audios[0]` と `langs[0]` を無条件参照し、`audios` が無い場合は `Program.py:433-439` で
`audio` を必須参照するため。空の `audios` 配列は安全な代替にならない。映像情報が無い場合は
`video` を省く。

## 収集(受動収集)

- **専用の EPG クローラーは存在しない。** クライアントが選局してチューナーが動いている間だけ、
  そのTSに流れている EIT を拾う(ロゴ収集 `logo_collector.rs` と同じ「ついで収集」方式)。
- 対象は PID 0x0012 (H-EIT) と、TR-B14 の M-EIT/L-EIT PID 0x0026/0x0027:
  - **p/f(present/following)**: table_id 0x4E(自TS)/ 0x4F(他TS)。現在番組・次番組。
    リアルタイムの「今なにやってる」情報はここから入る。送出周期が短いので選局直後にすぐ埋まる。
  - **schedule**: 0x50–0x5F(自TS)/ 0x60–0x6F(他TS)。数日先までの番組表。
    BS は他TS向け schedule を各TSが相互に流しているため、BS 1チャンネルの視聴で
    BS 全体の番組表が埋まりやすい。地上波は自TS分が基本。
- p/f と schedule は同じ公開行へ統合するが、EDCBに合わせて論理的に独立した更新時計を持つ。
  writerのバッチキーにもsourceを含め、片方の古い受信がもう片方を抑止しない。
  schedule extended などbasic記述子を持たない入力は、既存のname/description/genreを
  NULLで上書きしない。
- どちらの系統に入れるかは EDCB `CEpgDBUtil::AddEIT` と同じ条件で決める。
  `table_id <= 0x4F` かつ `section_number <= 1` が p/f、`PID != 0x0012` または
  `table_id > 0x4F` が schedule(H-EIT以外では [p/f after] を含む)。どちらにも当たらない
  ——H-EITでp/fのtable_idがsection 1より後——は TR-B14 §13.1 の運用にない組み合わせなので、
  誤った時計へ入れずに捨てる。
- 収集は B25 デコード**前**の生TSに対して行う。EIT は非スクランブルなのでデコード不要。
- `EpgCollector` はリーダータスク起動ごとに作り直されるため、選局切替・再接続で
  PSI 再組み立て状態は自然にリセットされる。

#### 受動収集のcoverage永続化と書き込み上限

視聴・録画・Preview中に `spawn_si_collector` が受信したEITも `EpgProgress` を更新し、
能動スキャンの終了時だけでなく、60秒ごとにDBへcoverageを書き戻す。プロセス全体の
`Weak<EpgProgress>` レジストリを使い、`DatabaseHandle`を持つ単一タスクが生存中の進捗を
走査する。`SharedTuner` に `Database` ハンドルを持たせない既存方針を維持するためである。
前回の永続化以降に進捗カウンタが動いていないハンドルは書き戻しをスキップする。集約した
section coverageに加え、EITを最後に受信した時刻も更新する。

EPG行の流入は容量8192のbounded channelで受ける。collectorは `try_send` だけを使い、
キューが満杯なら行を捨てて `dropped_program_rows` のカウンタへ加算する。送信側が
`send().await` で待つとSI collectorが詰まり、TSのbroadcastが `Lagged` してEIT収集自体が
劣化するためである。破棄件数は `GET /api/epg/status` の `dropped_program_rows` で観測でき、
満杯時の警告ログは60秒に1回までに抑える。

#### 地上波 EIT の運用規定 (ARIB TR-B14)

TR-B14 Version 6.7 Vol. 4 表13-7 (PDF printed p. 83) は PID を
`0x0012=H-EIT`、`0x0026=M-EIT`、`0x0027=L-EIT` と定義する。これは地上/衛星の
区別ではなく、固定受信機/移動受信機/部分受信機向け EPG 種別の区別である
(§13.1、PDF printed pp. 64-66)。従って `EIT_TERRESTRIAL`/`EIT_SATELLITE` という
名称は誤りで、コードでは `EIT_MOBILE`/`EIT_PARTIAL_RECEPTION` と呼ぶ。

地上波は other TS の EIT を送出せず、actual TS のみ (§13.1、PDF printed p. 64)。
H-EIT の table_id は p/f `0x4E`、schedule basic `0x50-0x57`、schedule extended
`0x58-0x5F`、M-EIT/L-EIT は `0x4E` (表13-8、PDF printed p. 83)。共通パーサは
衛星の other TS EIT も扱うため全範囲を構文上受け入れるが、地上波判定を持つ呼出し側は
`is_terrestrial_eit_table_id` で `0x4F`/`0x60-0x6F` を除外する。

H-EIT[schedule] は1 segment=3時間、1 segment 最大8 section。イベントがない segment
にも空 section を最低1つ送出し、過去 segment は送出停止する (TR-B14 §13.11.3、
PDF printed pp. 85-86)。送出周期は固定値でなく BIT の SI Parameter Descriptor の
repetition-rate group に従い、既定値は H-EIT[p/f]=1秒、schedule basic の基本=60秒、
拡張 group 1=3秒、拡張 group 2=10秒 (表12-6、PDF printed p. 58)。

sub-table 更新時は同一 sub-table に新旧 version を混在させず、H-EIT[schedule]・
M-EIT・L-EITにも適用する (§12.8、PDF printed p. 62)。実装は PIDを含む
`(pid, table_id, service_id, transport_stream_id, original_network_id)` ごとに5-bit
modulo versionを管理し、`current_next_indicator=0` を破棄する。取得完了は section の
受信だけで判断せず、segment の空 sectionを含む運用と再送周期のため、未受信イベントを
削除する完了処理は実装しない。

#### BS4K/高度BS (MMT/TLV)

4Kの生入力は MPEG-2 TS ではない。`mmt_si` (`src/mmt_si/`) が同梱の libaribtlv
(`vendor/aribtlv`) で MMT-SI を読み、TS の PSI/SI として組み直してこの collector
へ渡す。MMTP Packet ID `0x8000` の MH-EIT は TS PID `0x0012` へ載せ替え、
table_id は p/f `0x8B`→TS `0x4E`、schedule `0x8C..0x9B`→TS `0x50..0x5F` とする。
したがって4Kについて `0x0026/0x0027` を読む必要はなく、既存の `0x0012` 経路で
拾える。

根拠は ARIB STD-B60 §4.3 表4-11/4-12 (PDF pp.22-23: MH-EITはMMTP
Packet ID `0x8000`)、§7.3.3.9 表7-18 (PDF pp.66-68: MH-EIT構造)、ARIB
TR-B39 Part 1 Vol.4 §5.1/5.2 表5.1-3/5.2-4 (PDF pp.37-40: message/table
IDと `0x8B`, `0x8C..0x9B`)、§14.1 (PDF pp.83-87: p/f、schedule、3時間segment、
最大8 section/segment) による。

MH-EITの `tlv_stream_id` はTSの `transport_stream_id` そのものではないが、
`mmt_si` は同値を TSID 欄へ写す。`original_network_id`、`service_id`、`event_id`も
対応欄へ保持するため、現在の `(nid, sid, tsid, event_id)` 主キーと整合する。
TR-B39 Part 1 Vol.3 §5.5 表5.5-1 (PDF pp.43-44) は、`tlv_stream_id`をネットワーク内で
一意、`service_id`をサービスチャンネル、`event_id`をサービス内で一意と定義する。

MH-EITの `start_time` は40-bit MJD+BCDのJST、`duration`は24-bit BCDであり、
STD-B60 §7.3.3.9 (PDF pp.67-68) の値を `mmt_si` が TS EIT へ写す。未定値はall-1。
本実装は開始時刻未定を捨てる。scheduleのduration未定もEDCBに合わせてイベントごと捨てる。
実行中のp/fはduration未定を0秒として保持できる。8K/22.2ch、MH固有の
音声・映像属性はTS EITに写像されても `programs` には保存しない。これは今回の
主キー・時刻・基本番組名収集の不具合ではなく、メタデータ拡張の未実装。

### なぜ mpsc チャネル経由か

リーダーループは `TunerPool` → `SharedTuner` → OSスレッドの深部で回っており、
`Database` ハンドルが配管されていない。`EpgCollector` はパースだけを行い、
`epg_collector::set_global_sender`(`OnceLock`)に登録されたプロセス全域チャネルへ
送るのみ。送信先未登録(単体テスト・recisdb CLI)の場合は黙って捨てる(best-effort)。
詳細は `tuner/epg_collector.rs` のモジュールコメント参照。

### セクション再組み立ての要点(2026-07 修正)

EIT PID はセクションが隙間なく詰まって流れるため、`SectionCollector`
(`ts_analyzer/psi.rs`)は「1パケット=最大1セクション」ではなく
**バイトストリームとして扱い、1回の `add_data` で0〜N個の完成セクションを返す**:

- PUSI パケットの pointer_field 手前のバイトは、組み立て中セクションの最終断片として
  先に消費・完成させる(捨てない)。
- back-to-back の複数セクション、パケット境界をまたぐ3バイトヘッダにも対応。
- table_id 0xFF(スタッフィング)で停止、`section_length > 4093` は破棄。
- **emit 前に CRC32 検証**を行い、壊れたセクションは番組表に入らない。
- 拡張形式イベント記述子(0x4E)の本文は、**項目の続きを全部つないでから1回だけ**ARIB文字列として
  デコードする。1項目の本文は複数のitem・複数の記述子に分割され(`item_description_length=0` の
  itemは直前の項目の続き)、分割位置は2バイト文字の途中や符号集合を切り替えた後にも来る。断片ごとに
  デコードしたり断片の間へ改行を挟むと、出演者欄などが文字化けする(実機で確認、2026-10)。
  組み立て方はEDCBの `CEpgDBUtil::AddExtEvent` に合わせている。
- TS入力チャンクが188バイト境界で分割されても、`EpgCollector` が未完了バイトを次回へ保持する。
- **section再組み立て器はPIDごとに持つ。** H-EIT(0x0012)・M-EIT(0x0026)・L-EIT(0x0027)は
  continuity_counterもsectionのバイト列もPIDごとに独立している。1つの再組み立て器へ混ぜると、
  複数パケットにまたがるH-EIT sectionの途中にL-EITのパケットが挟まるたびに連続性エラー扱いになり、
  組み立て中のsectionを捨てる。番組の多い主サービスのsectionほど大きいので落ちやすく、
  「主サービスだけ特定segmentが届かずスキャンが完了しない」という形で現れた(2026-10。実機のTSを
  採取して、放送側は全segmentを欠けなく送っていることを確認した)。
- `current_next_indicator=0` は次回版なので破棄し、現行sub-tableのversion_numberを5-bit moduloで管理する。

かつてはこの3点に欠陥があり、視聴中でも EIT セクションの大半を取りこぼして
番組表が歯抜けになっていた(同じ collector を使うロゴ収集・PAT/PMT フィルタも同様)。
リグレッションテストは `psi.rs` の `test_tail_and_head_share_pusi_packet` ほか。

## 保存

- スキーマ: `programs` テーブル(Migration 015/025/026/040、`database/mod.rs` の台帳)。Migration 040 は
  `shared_sid`、`shared_event_id` と旧データ救済用の `(nid, tsid, start_at)` インデックスを追加する。
  UNIQUE `(nid, sid, tsid, event_id)`。service_id/event_id はTS内の識別なのでTSIDを含める。
  `free_ca_mode` はEITのfree_CA_modeを保持し、Mirakurunの`isFree`へ反映する。
- 書き込みは `EpgWriter`(`main.rs` で1度だけ spawn)経由のみ:
  - メモリ上で `(nid, sid, tsid, event_id)` デデュープ後、**10秒間隔 or 500件到達**でフラッシュ
    (1トランザクションで一括UPSERT)。
    デデュープは**置き換えではなく統合**で行う(`merge_batched`)。scheduleは基本情報(番組名・
    概要・ジャンル、table 0x50系)と拡張記述(table 0x58系)が別sectionで届き、同じキーになる。
    新しい方で丸ごと置き換えると、同じ窓に両方届いたとき片方が捨てられ、番組名の無い行が残る。
    同じversionのsectionは再送されてもcollectorが捨てるため、次にversionが変わるまで埋まらない
    (置き換えで落ちるのは同じ窓に両系統が届いた行だけ。実機で多数見つかった番組名NULLの行は
    これが原因ではなく、サブチャンネルのイベント共有だった。下記「イベント共有」を参照。)
  - UPSERT は `WHERE excluded.updated_at >= programs.updated_at` 付きで、
    古いバッチが新しい行を上書きしない。
  - **prune**: 30フラッシュごと(≒5分)に、終了時刻が現在より24時間以上前の行を削除。
    未来分の保持期限はない(schedule で入った分はそのまま残る)。
- 時刻はすべて epoch 秒(UTC)。EIT の MJD+BCD(JST壁時計)は `eit.rs` で変換済み。
  start_time all-1 はイベントを除外する。scheduleのduration all-1 は保存しない。
  p/fのduration all-1 は終了時刻不明として0秒で保存する。保存行にはp/f・scheduleの
  更新時計と、basic・extended記述子の更新時計を持たせ、EDCB同様に開始時刻系と記述子系を
  別々に更新する(Migration 032)。
  Migration 032は既存のNULL番組を削除しない。次回basic記述子を受信したとき、非NULL項目だけを
  補完するため、収集再開で壊れた行を回復できる。

### イベント共有

ARIB のイベントグループ記述子(`event_group_descriptor`, tag `0xD6`)で
`group_type=1`(イベント共有)を受信したイベントは、列挙された
`(service_id, event_id)`のうち自分自身を除き、`service_id`が最小の1件を
`shared_sid` / `shared_event_id`へ保存する。`group_type`が1以外、または列挙が
記述子長に収まらない場合は無視する。参照先は同じNID・TSID内とする。

番組名・概要・拡張記述・ジャンルはDBへ書き戻さず、読み出し時に参照先から
`COALESCE`で補う。参照先が無い場合はNULLのまま。`shared_sid`が無い旧データで
名前がNULLの行は、同じNID・TSID・開始時刻・durationの名前あり行からsid最小の
1件を移行措置として補う。参照先の更新は次回読み出しへ反映する。

`/api/programs/services` のサブチャンネル `distinct` 判定は、共有解決前の
自身の名前を使う。共有イベントしかないサブチャンネルを既定で隠す挙動を維持する。
ノード同期は解決前の生の番組値と共有参照フィールドを送る。

## 読み出し

| API | 用途 |
|---|---|
| `GET /api/programs?since=&until=&nid=&sid=` | Webダッシュボードの番組表タブ。`[start_at, start_at+duration)` が `[since, until)` と重なる行を返す |
| `GET /api/programs/services?since=&until=` | 窓内に番組を持つ `nid:sid` の一覧。番組表タブはこれと `channels` の積集合だけを列にする (受信できない地域の空列で番組のある局が画面外へ追いやられないように) |
| `GET /api/programs/services?since=&until=` の `subchannels` | `{service, parent, distinct}` の配列。映像サービスの親子関係と、窓内に親と異なる実番組があるかを返す。空名・番組未定・放送休止・休止中・ご覧くださいを含む名前は実番組に数えない |
| `GET /api/guide-config` / `POST /api/guide-config` | 番組表の初期地域と、番組のある地上波地域一覧を取得・更新する。`default_region` は `null`（自動）、`*`（すべて）、または都道府県名 |
| Mirakurun互換 `GET /api/programs?networkId=&serviceId=` | EPGStation 等の録画クライアント向け。両条件は単独・併用可能で、無指定は全件を返す |

## EPG取得の完了判定

EPG取得の完了判定は、`programs` の行数やTSを受信した事実ではなく、EIT sectionの完成度で
行う。`EpgSectionTracker` は `(pid, table_id, service_id, transport_stream_id,
original_network_id)` ごとにsub-tableのversion、section bitmap、segmentの終端を保持する。
schedule basic / extended、p/fの完成状態と、当日00:00 JSTを起点にしたschedule coverageを
サービス単位で算出する。`current_next_indicator=0` は対象外とし、version変更時は該当
sub-tableだけをリセットする。version番号の5 bit wrapも考慮する。

scheduleのsectionに番組イベントがない場合も、sectionを受信していれば正常な取得である。
番組がない時間帯、放送休止、深夜帯の空sectionを欠損扱いしない。したがって「TSが1回流れた」
だけでは成功にならず、イベント件数を見て完了を推測してはならない。

`scan_one` の結果は `EpgScanOutcome` で記録する。状態は `Complete`、`Partial`、`Failed`、
`Preempted`、`NoData`、`CpuAborted` のいずれかで、経過秒、受信section数、対象サービス数、
完成サービス数、scan前後のcoverageを併せて保存する。dwellの判定は
`scheduler/epg_dwell.rs::evaluate_dwell` に集約し、CPU hard limit、max dwell、min dwell、
目標coverage、stream closed、idle timeout、normal dwellの順で評価する。
idle timeout（新規sectionが `idle_section_timeout_secs` 来ない）で止めるのは、sectionを1つも
受信していないmux（`NoData`）か、`normal_dwell_secs` を過ぎたmux（`Partial`）だけである。
サブチャンネルは数十秒で全sectionがそろい、そこで新規sectionが途切れる。主サービスの先の日付は
再送周期が長いので、idleだけで切ると主サービスが毎回未完になる。「normal dwell到達かつ
1サービス完成で打ち切る」規則は同じ理由で廃止した（完了判定が正しく動くようになった時点で、
サブチャンネルの完成が主サービスの取得を打ち切っていた）。

スキャンのたびにtrackerは作り直されるため、途中で打ち切ったスキャンは前回より狭い範囲しか
見ていない。`upsert_epg_service_coverage` は、まだ未来を指している前回の `coverage_until` を
狭い値やNULLで上書きしない。muxの `last_complete_at` は「全対象サービスが一度は完成した」ときの
最も古い完成時刻とし、直近スキャンのフラグでは判定しない。未完で終わったスキャンは、サービス
ごとの最初の穴（table_id・segment・受信ビット）を `EPG scan gap` としてINFOログへ残す。

local、remote metadata、remote TSの3経路はこの同じ完了判定を使う。remote metadataは
section/TSが自ノードへ来ないため、返却されたcoverageをmuxのscan stateへ保存するが、
`epg_service_coverage` にローカルsectionを偽造しない。旧ノードからstatus等が欠落した応答は、
番組行があれば `Partial`、0件なら `NoData` として受理する。

## coverageの定義

判定用coverageは、EIT sectionからサービスごとに作る `schedule_coverage_until` である。
scheduleは当日00:00 JSTを基準にsegmentを対応付け、受信済みsectionの連続範囲から終了時刻を
求める。過去segmentは放送で再送されないため、先頭schedule tableの現在segmentより前は受信済み
として扱う。現在segment自体は受信sectionを要求し、現在segment以降と2番目以降のtableは従来どおり
sectionの完成度を要求する。返す時刻は従来どおり当日00:00 JSTからの連続segment数で計算する。
この扱いはschedule basic/extendedの完成判定にも適用し、p/fの完成判定は変更しない。
schedule sub-tableの完成はsegment単位で判定する。section番号はsegmentごとに8つ割り当てられるが、
各segmentは `segment_last_section_number` までしか送出されず、その先は欠番である。
`0..=last_section_number` の全section受信を要求すると、番組の少ないsegmentを持つsub-tableは
永久に完成せず `last_complete_at` が立たない(実機で確認)。

mux単位では番組表対象サービス（`sid != 0` かつ `tsid != 0`）のうち、
`channels.service_type` が1または2のサービスを常に対象とし、NULLのサービスは
`epg_service_coverage` に受信済み行がある場合だけ対象にする。対象サービスの
母数を使い、サービスごとのcoverageの **MIN** を採用する。対象サービスが1つでも未取得なら
muxのcoverageはNULLであり、追跡できたサービスだけのMINをmux全体の完了とはみなさない。
`sid=0` はPAT上でNITを指す予約値、`tsid=0` は物理チャンネルだけを登録した仮行なので、
放送サービスとして扱わない。

従来の `MAX(start_at + duration_secs)` による `programs` coverageは補助指標へ降格した。
例えば09:00の番組と7日後23:00の番組だけが保存されても、MAXだけなら7日後まで埋まったように
見えるためである。スケジューラの完了・stale判定には
`epg_scan_states.section_coverage_until` を使う。

## EPGスケジューラ

候補は実在しうるサービス（`sid != 0` かつ `tsid != 0`）を持つmuxだけから組み立てる。
`sid=0` はPAT上でNITを指す予約値、`tsid=0` は物理チャンネルだけを登録した仮行である。
候補の判定はsection coverageを基準に、全帯域で `needs_scan = !covered || stale || hard_stale`
を使う。`target_refresh_secs` はsoft stale（更新候補へ戻す時刻）、`max_stale_secs` はhard
stale（これ以上古いEITを許さない時刻）であり、意味を分離する。候補の優先順位は
`min_future_coverage_hours` 未達、目標coverage未達、stale、最後にスキャンを開始した時刻（古い順、
未実施優先）、failure_count、
`section_coverage_until`、TSIDの順である。`min_future_coverage_hours` はcoverageの下限、
`target_future_coverage_hours` は到達させたい目標であり、前者は「やるかやらないか」を
決める条件ではなく、「どの候補を先にやるか」を決める最優先階層である。BS/CSはother-TS EITで
複数muxを埋められるため、NIDごとに代表muxを1つだけ候補にする。衛星の待機(`next_eligible_at`)と
順位(最終スキャン開始時刻)はネットワーク単位で扱い、ネットワーク内のどれかを直近にスキャン
したならネットワーク全体がそれを引き継ぐ。TSごとに見ると、受信不良でどのTSも完成しない
ネットワークが代表を入れ替えながらTS数ぶん連続で順番を取り、地デジが数時間止まる。4Kは `mmt_si` が組み直した TS
EITにother-TS情報がないため、TS単位で独立して扱う。

`evaluate()` は `rank_targets()` が作った順位付き候補を受け、空きスロット分を
`tokio::spawn` して直ちに戻る。`max_concurrent_scans` が実行数を制限する。
`ActiveScanGuard` と `InFlightGuard` はDrop時にカウンタとin-flight集合を解放し、
`MuxLeaseGuard` は各スキャンタスクが所有する。プロセス内in-flight集合に加え、TTL付き
`MuxLeaseManager` でも重複を防ぐ二重防御とする。スキャン中はguardがTTLの3分の1ごとに
リースを更新し、guard dropまたはタスクキャンセルで更新を止めて即時解放する。プロセス停止時は
最後のTTLが期限切れになり、別ノードが回収できる。

Partialで終了したmuxは `min(target_refresh_secs, 1800)` 秒後まで再スキャン対象にしない。
NoData/失敗はfailure_countに応じて60秒から指数的に延長し、最大3600秒のbackoffを使う。
CPU上限による中断(`cpu_aborted`)と視聴・録画による割り込み(`preempted`)は失敗に数えず、
`failure_count` を据え置いて60秒後に再試行する。muxの落ち度ではないので、失敗に数えると負荷の
高いホストでは全muxが指数backoffで遠ざかり、空いた時間帯にも取りに行かなくなる。
`original_network_id = 0` の行(過去のスキャンがNIDを確定できないまま登録したもの)は候補にしない。
Completeも同じく `min(target_refresh_secs, 1800)` 秒は再スキャンしない。dwell側の完了判定は
trackerが見たサービスだけを母数にするため、`channels` 側の母数で未完了のままだとstale判定が
立ち続け、間隔なしでは同じmuxを連続で取り直すからである。それ以降は既存のstale判定に任せる。
候補muxの列挙とcoverageの母数は `service_type` が1、2、NULLのサービスを対象にする。
未取得のNULL行も母数に含め、1サービスでもcoverageがないmuxは未取得として扱う。
dwellの既定値はmin 30秒、normal 180秒、max 600秒、
section idle timeout 90秒である。

内部wakeは5秒、full evaluation周期は `scheduler_interval_secs` として分離する。
起動時は `startup_delay_secs` に `startup_jitter_secs`（最低1秒）を加える。
`stop()` はwatchで走行中スキャンへ通知し、スキャンは `Preempted` で終了する。終了時は
`Notify` で即時に再評価する。

## DBスキーマ

Migration 034 `epg_service_coverage` は `(network_id, tsid, service_id)` を主キーとし、
`pf_complete`、`schedule_basic_complete`、`schedule_extended_complete`、`coverage_until`、
`sections_seen`、`last_section_at`、`last_complete_at`、`updated_at`を保持する。
`upsert_epg_service_coverage` / `get_epg_service_coverage` がサービス単位を扱い、
`get_epg_mux_coverage` / `refresh_epg_section_coverage` がchannelsの対象サービスを母数に
mux集約する。muxの `last_complete_at` は対象サービスがすべてschedule basic completeに
なった場合だけ集約し、1サービスでも未完了ならNULLにする。

同じMigration 034で `epg_scan_states` に `section_coverage_until`、`services_total`、
`services_complete`、`last_complete_at`、`last_scan_status` を追加する。
`set_epg_scan_status` はスキャン結果を、`set_epg_remote_coverage` はremote metadataの
mux-level coverageを保存する。既存の `coverage_until` はprograms由来の補助指標として残る。

## 既知の制約

### 自動取得設定のDB管理

自動取得のRuntime設定は `epg_global_settings`、`epg_scan_presets`、
`physical_tuner_epg_settings` を正とする。設定ファイルには置かない。Migration 027が
singleton global、system preset、scan state/history/retentionの初期行を冪等に作る。Migration
028はglobalのpreset選択、029はcoverage集計用index、030はスキャン状態を
(network_id, tsid)単位へ移行する。旧singletonの状態行だけは破棄し、番組・設定データは保持する。
`database/epg_settings.rs` のresolverが global → preset → physical tuner override の順で
effective値を作り、API/UIはeffective値とsourceを表示する。現在の永続チューナーidentityは
既存 `bon_drivers.id`（`/api/tuners/:id`）であり、tuner instance用の新identityは追加しない。

EPG収集には、視聴・録画などで既に開いているチューナーのbroadcastを
`spawn_si_collector` が購読する受動収集と、schedulerが空きチューナーを新規起動する
能動収集の2経路がある。`auto_tuner_scan_enabled` は後者だけを制御する。global設定を
falseにすると能動収集を停止し、受動収集、DB書き込み、番組表配信、履歴掃除は継続する。
プリセットではNULLがglobal継承、物理チューナー設定ではNULLがプリセット/ global継承となり、
物理チューナーoverrideで個別に能動収集を停止できる。

設定更新はDBへ直ちに保存され、schedulerは次回評価で再読込する。Active scanは既存readerの
subscriptionからEITを収集し、EpgWriterへ渡す。最小/最大dwell、idle timeout、CPU limit、
同時数を適用し、開始/完了/失敗をstate/historyへ記録する。EpgWriterのflush後とscheduler
判定前にsection coverageを再集計する。remote node側metadata
実行は認証済み `POST /node/v3/epg/metadata` を使う。remote側は通常の `acquire()` と
broadcast購読側の `EpgCollector::new_metadata()` で解析し、番組情報だけ返す。schedulerと
`LocalMuxServer` のmetadata収集は別系統の `MuxLeaseManager` を共有し、同一(NID,TSID)の
重複を防ぐ。長いEPG dwell中はguardがTTLの3分の1ごとに更新し、dropやキャンセルで即時解放する。
通常stream leaseはEPG mux lockを取らず、ストリーム寿命を `RemoteLeaseManager` が管理する。

経路の選択は純関数 `choose_execution_path()` が行い、`allow_remote` / `prefer_local` /
`remote_prefer_metadata_execution` / `remote_allow_ts_transport` の4設定だけで決まる。
`allow_remote=false` なら remote を選ばない。remote を選んだ場合、
`remote_prefer_metadata_execution=true` なら TS を引かずに metadata RPC を使い、
`remote_allow_ts_transport=false` のときは TS 転送経路を選ばない。remote 実行が失敗した
ときは `RemoteMetadataFailed` を記録してローカル収集へフォールバックする。
`remote_prefer_metadata_execution=false` かつ `remote_allow_ts_transport=true` の場合は、
既存の `RemoteMuxStream` を broadcast 購読し、こちら側の `EpgCollector` で解析する。
remote TS 収集も metadata 収集も同じ dwell・lease・失敗時local fallbackを使う。

別経路として、ペアリング済みノードのDBから `POST /node/v3/epg/programs` で終了していない
番組行をkeysetページング同期する。これはチューナーを使わず、`enabled && allow_remote` だけを
ゲートにし、`auto_tuner_scan_enabled` は見ない。ハブで下流の局をノード間lease視聴しても、
ハブ側では受動収集は動かない。番組表はこの同期経路で入る。供給側のsection coverageは
`epg_scan_states`へ大きい値を採って反映し、`epg_service_coverage` のローカルsectionは偽造しない。
`refresh_epg_section_coverage` はペアノード由来の値をローカル集計で後退させない。まだ未来を
指している `section_coverage_until` は、より大きいローカル値が出たときだけ置き換え、
`last_complete_at` / `last_eit_received_at` は新しい方を採る(ローカルにsectionが無いmuxだけで
なく、以前ローカルで受信したことがあるmuxも古い値で潰さない)。

番組行同期は起動60秒後に初回、その後600秒周期、1周期100ページまで実行する。ページは2000行単位で、ペアノードは並列に同期する（1ノードの接続待ちが他ノードを遅らせない）。ノードごとに
`(updated_at,id)`カーソルを持ち、再起動時は先頭から取り直す。多段中継では上流の古い
`updated_at`行がカーソルより前に入り得るため、同期だけで全履歴の完全な収束は保証しない。

スキャン状態は各物理TSを表す `(network_id, tsid)` ごとに保持する。サービス単位のsection
coverageを更新した後、対象サービスの最小値を `section_coverage_until` へ反映する。
状態APIの全体coverageは系統ごとの最小値であり、1系統だけ埋まった状態を全体正常とは扱わない。
スケジューラは全BonDriverの有効チャンネルを重複排除し、section coverage不足・soft/hard
stale・failure/backoffを使って次のTSを選ぶ。対象選択は純粋関数で、固定の先頭チャンネルには
依存しない。

BS/CSではEIT parserが返す `original_network_id` と `transport_stream_id` をcollectorが
そのまま `ProgramUpsert.nid/tsid` に設定する。Other-TS EITで供給された系統も同じcoverage
集計へ入るため、目標coverageを満たす系統は直接選局しない。4KはNID分類を維持するが、
MMT/TLVから `mmt_si` が組み直したTSだけを既存collectorへ渡すため、EPG scheduler側で独自に
B25やMMT処理は行わない。

延期・失敗理由は `EpgReasonCode` enumから生成する `{code, details}`形式で保存・配信する。
CPU値、対象TS、次回時刻などの付加情報はdetailsに入れ、画面側はコード対応表だけを持つ。
スケジューラの延期判定は毎回 `epg_scan_states.last_failure_reason` を更新するが、
`epg_scan_history` への deferred 行は同じ理由が継続する間は追加しない(edge-triggered)。
`not_due` は正常な待機状態なのでstateだけに残し、履歴を増やさない。CPU soft/hard上限、
チューナー不足、backoff、無効化、互換チューナーなし、取得失敗はそれぞれ対応する
reason codeと対象TS・CPU値・次回時刻などを記録する。複数条件はdetailsの
`additional_codes`で同時に返す。

CPU soft/hard limitが見る使用率は `metrics::system::cpu_usage_percent()`(sysinfoの
`global_cpu_usage`)だけを情報源とする。**load average をCPU使用率として使わない。**
loadavgは実行可能キュー長でI/O待ちスレッドも数えるため、CPUが空いていても実使用率より
大きく出る。soft limitと比べると全ターゲットが恒久的にdeferredになり、能動収集が
一度も走らなくなる(macOSで実際に発生。実使用率39%に対しloadavg由来の値は89%)。
サンプラはプロセスで1つを共有する。sysinfoは前回refreshからの差分を返すため、
複数箇所が個別にrefreshすると各呼び出し元が「直前に誰かがrefreshしてからの差分」を
受け取ってしまう。最初のrefreshは差分の相手がなく、値は取れない(`None`)。この間
`cpu_percent()` は0を返して制限をかけず、`cpu_limit_source` が `unavailable:` を返す。

- **受動収集ゆえ、視聴していないネットワークの番組表は増えない。** 特に地上波は
  そのチャンネル(物理TS)を選局しないと埋まらない。BS/CS は1チャンネル視聴で広く埋まる。
- **schedule EIT の送出周期は遠い日付ほど長い**(地上波で数分オーダー)。選局直後は
  直近数時間ぶんから埋まり、先の日付が揃うには数分〜十数分の視聴継続が必要。
- 誰も視聴していない時間帯は更新が完全に止まる。長時間止まると p/f 由来の
  「現在・次」情報は古くなる(prune は終了済み番組しか消さないため、歯抜けではなく
  stale として現れる)。active scan schedulerは受動収集経路を選局して補完する。
