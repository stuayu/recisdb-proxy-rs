# EPGStation 互換 — クライアント側仕様の調査台帳

Mirakurun 互換 API (`/mirakurun/api/*`, `web/mirakurun.rs`) の接続先クライアントとして
**EPGStation (stuayu フォーク)** を想定したときに、クライアント側が何を要求するかを記録する台帳。

- 調査対象: `/Users/ayumu/prog/EPGStation` (stuayu フォーク, main)
- クライアントライブラリ: npm `mirakurun` (`git+https://github.com/stuayu/Mirakurun.git#4.2.0-stuayu`)
- **本家 Mirakurun とフォークで型が違う箇所がある**ため、本家のドキュメントだけを見て実装すると動かない (後述の `Service.channel`)
- **フォーク自身の同梱ドキュメント (`api.yml` = `/docs` の中身) と実装が食い違っていた** (後述 §1)。
  上流 (`/Users/ayumu/prog/Mirakurun`) では 2026-08-09 に `api.yml` を実装側 (配列) へ合わせて修正済み (未コミット) だが、
  EPGStation が同梱している版には未反映。**同梱の `api.yml` を鵜呑みにせず、実装と `api.d.ts` で裏を取ること**
- 初回調査日: 2026-08-08 (最終更新: 2026-08-09) / 静的解析のみ (実起動での疎通は未実施)。
  §1・§3・§4・§6 に記す EPGStation 側の改修は、EPGStation リポジトリの作業ツリーに**未コミットの差分として実装は完了している**
  (2026-08-09 時点。まだ正式リリースには入っていない)
- **2026-08-09: EPGStation を動かすのに必要な範囲の Mirakurun 互換 API を一通り実装した** —
  `GET /docs`・`/programs/{id}/stream`・`/events/stream`・`/tuners`・`/config/server`、および
  `Service.channel` の配列化。差分は §6、実装にあたって新たに判明したクライアント側の要求は §1 と §5.1。
  **ただし実起動での疎通確認はまだ行っていない** (§7)

**記録の義務**: EPGStation 側の仕様を新たに調べたとき、および Mirakurun 互換 API を追加・変更したときは、
同じ作業の中でこのファイルを更新すること (CLAUDE.md「ドキュメント」節を参照)。
「調べたが実装しなかった」ことも判断の根拠として残す。

---

## 1. クライアントの呼び出し機構 — `GET /docs` が全ての前提

npm `mirakurun` のクライアントは、すべての API 呼び出しを `call(operationId, param)` 経由で行う。
`call()` は初回に **`GET {basePath}/docs` を取得して OpenAPI 定義を読み、operationId から
HTTP メソッド・パス・パラメータの位置 (path / query / header / body) を解決する**。

- 解決処理: `node_modules/mirakurun/lib/client.js:116-182`
- docs 取得: 同 `481-485` (`this.docsPath = "/docs"`, `client.js:57`)
- 見つからない場合: `operationId "..." is not found.` を throw

つまり **`/docs` が OpenAPI JSON を返さない限り、番組表取得もストリームも 1 つも動かない**。
パスを個別に実装するだけでは不十分で、`operationId` を含む OpenAPI 定義の提供が必須。

`/docs` の取得自体はクライアントライブラリ内部で `call()` の初回実行時に遅延して行われ、EPGStation 側の
`ConnectionCheckModel.checkMirakurun()` (`src/model/ConnectionCheckModel.ts:32-56`) が使う疎通確認は `GET /status`
(`getStatus`) であって `/docs` ではない。そのため **`/docs` の取得に失敗しても起動時の疎通確認では検出されず、
実際に何らかの API を初めて呼んだ瞬間に `operationId "..." is not found.` の例外として現れる**。

> **EPGStation 側の対応状況 (2026-08-09 時点、実装完了・未コミット)**: `/docs` が取得できない場合に原因を切り分けるログが入った。
> `src/model/ConnectionCheckModel.ts` の疎通確認 (`checkMirakurun()`) が `getStatus()` の失敗を検出した際、
> それが `operationId "..." is not found.` というメッセージパターン、または docs エンドポイント自体が無いと
> 判断できる 404 / 501 であれば、`getDocs()` を明示的に呼び直して
> 「docs 自体が取得できないのか」「docs は取得できたが内容が Mirakurun と一致しないのか」を切り分け、warn ログに出す
> (`logDocsResolutionHintIfNeeded()`)。ただしこれは**疎通確認 (`GET /status`) の失敗時にだけ働く**ログの改善であり、
> `/docs` の取得タイミング自体 (`call()` の初回実行時に遅延して行われる、上記の説明) は変わっていない。

EPGStation が使う operationId は次のとおり (定義に含める必要がある):

| operationId | 実際のパス (本家 Mirakurun) |
| --- | --- |
| `getServices` | `GET /api/services` |
| `getPrograms` | `GET /api/programs` |
| `getServiceStream` | `GET /api/services/{id}/stream` |
| `getProgramStream` | `GET /api/programs/{id}/stream` |
| `getEventsStream` | `GET /api/events/stream` |
| `getTuners` | `GET /api/tuners` |
| `getStatus` | `GET /api/status` |
| `getServerConfig` | `GET /api/config/server` |
| `getLogoImage` | `GET /api/services/{id}/logo` |

`getChannels` / `getChannelStream` などクライアントが持つ他のメソッドは EPGStation からは呼ばれない。

`getPrograms` の引数型は `node_modules/mirakurun/lib/client.d.ts:33-37` の
`ProgramsQuery` で、`networkId` / `serviceId` / `eventId` はいずれも省略可能。
EPGStation の全件更新は引数なしで呼ぶ (`src/model/epgUpdater/EPGUpdateManageModel.ts:142-149`)。
一方、差分更新は変更対象の各チャンネルについて `{ networkId, serviceId }` を併用して呼ぶ
(`src/model/epgUpdater/EPGUpdateManageModel.ts:188-198`)。したがって互換 API は無指定時の
全件応答を維持しつつ、`networkId` と `serviceId` の単独・併用絞り込みをサーバー側で行う。
これにより、局単位の差分更新で全番組表を局数分転送・デコードする無駄を避ける。
`eventId` は現行 EPGStation のこの経路では使わず、今回の実装対象外。

### `/docs` の中身が満たすべき条件 (client.js の実装から確定。2026-08-09 追記)

`/docs` を実装するにあたって `client.js` を読み直した結果、**単に OpenAPI らしい JSON を返すだけでは動かない**
ことが分かった。以下はいずれも守らないと壊れる。

- **`Content-Type` は `application/json` でなければならない** (`client.js:84`)。それ以外だとレスポンスボディは
  `Buffer` のまま渡され、`this._docs.paths` が `undefined` になって全 API が落ちる
- **すべてのパスオブジェクトに `parameters` 配列を置く** (空でも `"parameters": []`)。`call()` は
  operationId が一致するかを判定する**前に** `[...p.parameters, ...(p.get.parameters || [])]` を評価するため
  (`client.js:127-140`)、無関係なパスに `parameters` が無いだけで、他の operationId の解決中に TypeError になる
- **すべての operation に `tags` 配列を置く**。`call()` は `operation.tags.indexOf("stream")` で
  ストリーム応答か否かを分岐する (`client.js:176`)。**`getServiceStream` / `getProgramStream` /
  `getEventsStream` / `getChannelStream` には `"stream"` を含める**。逆に、JSON を返すエンドポイントに
  誤って `"stream"` を付けると、応答が `JSON.parse` されずチャンクストリームとして扱われる
- **`paths` のキーは `basePath` を含まない相対パス** (`/services` など)。リクエストパスは
  `this.basePath + path` で組み立てられる (`client.js:407`) が、その `basePath` は
  EPGStation 側の設定 (§2) から来るもので、`/docs` 内の `basePath` 宣言は routing には使われない
- `required: true` のパラメータをクライアントが渡さないと、リクエスト送信前に例外になる (`client.js:145-149`)。
  クライアントが送るとは限らないものを `required` にしない

### operationId は同梱 `api.yml` からは取れない (2026-08-09 追記)

EPGStation 同梱の `node_modules/mirakurun/api.yml` は **`paths: {}` が空**で、operationId は 1 つも書かれていない
(`definitions` だけが入っている)。§1 冒頭で「`api.yml` を単独の根拠にするな」と書いた理由がここでも当てはまる。

実際の operationId は **`node_modules/mirakurun/lib/Mirakurun/api/**/*.js` の `apiDoc.operationId`** にあり、
本プロジェクトの `/docs` はここから採った。この過程で、想像で付けた名前と本家の名前が食い違う箇所が見つかっている:

- `GET /version` → **`checkVersion`** (`getVersion` ではない)
- `GET /channels/{type}/{channel}/stream` → **`getChannelStream`** (`getServiceStreamByChannel` は
  `GET /channels/{type}/{channel}/services/{sid}/stream` の方)

### `/docs` の内容を鵜呑みにしてはいけない例 (stuayu 版 Mirakurun 自身のバグ → 上流で修正済み)

`node_modules/mirakurun/lib/Mirakurun/ServiceItem.js:126` の `toItem()` は `switch (this._channel[0].type)`
のように **`channel` を配列として実装している** (= 実際に `GET /api/services` が返す `Service.channel` は配列)。
サーバー側の `export()` (`src/Mirakurun/ServiceItem.ts:138-153`) も `channel: this._channel` (= `ChannelItem[]`) を
そのまま入れている。

ところが同梱の `node_modules/mirakurun/api.yml:166-167` (`GET /api/docs` がそのまま返す OpenAPI 定義) は

```yaml
channel:
  $ref: '#/definitions/Channel'
```

と**単数の `Channel` のまま**で、実装と食い違っていた。EPGStation 側は `node_modules/mirakurun/api.d.ts:65`
(`channel?: Channel[];`) だけが配列に直っており、**同梱の `api.yml` (= `/docs` が返す定義) は直っていなかった**。

> **上流 (stuayu/Mirakurun) の対応状況 (2026-08-09 時点、実装完了・未コミット)**: `/Users/ayumu/prog/Mirakurun` の
> `api.yml` を修正し、`Service.channel` を
>
> ```yaml
> channel:
>   type: array
>   items:
>     $ref: '#/definitions/Channel'
> ```
>
> と配列に直した (作業ツリーの未コミット差分)。あわせて `api.yml` 全体を `api.d.ts` / 実装と突き合わせ、
> `ChannelType` の `GR` / `BS` / `CS` / `SKY` + `NW1`〜`NW40`、`Program` の
> `video` / `audios` / `extended` / `relatedItems` / `series` / `genres` は不整合なしと確認した
> (`ConfigChannelsItem` や `streamSetting.channel` は元から単数で正しい)。
> **したがって、これが EPGStation 側の `node_modules/mirakurun` に反映されたあとの `/docs` は配列を宣言する。**
> 反映前の版 (現在 EPGStation が同梱している版) は依然として単数を宣言している点に注意。

**互換実装を作る側にとっての意味**: §4 で述べるとおり EPGStation 側は `Service.channel` を配列・単一オブジェクトの
どちらでも受け付けるようになったため、`Service.channel` の解釈自体はどちらの形でも壊れない見込みである。
ただし **`/docs` の定義と実レスポンスの形は一致させる必要がある**点は変わらない
(定義が配列なのに実レスポンスが単一オブジェクト、あるいはその逆だと、EPGStation 以外のクライアントも含めて
クライアント側の型解釈と実データが食い違いになる)。
そのうえで、**上流の実装・`api.d.ts`・修正後の `api.yml` がすべて配列で揃った**ため、本プロジェクトも
**配列で返し、`/docs` でも配列と宣言する**のが本家互換として素直な選択になった (§6 の着手順を参照)。

## 2. ベース URL の決まり方

`src/model/MirakurunClientModel.ts` が `config.yml` の 2 項目からクライアントを組み立てる。

- `basePath = path.posix.join(new URL(mirakurunPath).pathname, mirakurunAPIPath ?? クライアント既定値)`
- named pipe (`\\.\pipe\...`) と Unix socket (`http+unix://` / 旧 `http://unix:`) にも対応する

したがって本プロジェクトの `/mirakurun/api` というマウント位置は、EPGStation 側の設定で吸収できる。

```yaml
mirakurunPath: 'http://<host>:<port>/mirakurun'
mirakurunAPIPath: '/api'
```

加えて `recisdb-proxy.toml` の `[mirakurun] enabled = true` が必要 (既定 `false`)。

## 3. EPGStation が呼ぶ API と、無い場合に壊れるもの

### 必須 (無いと起動・録画が成立しない)

- **`GET /docs`** — 上記のとおり全 API の前提
- **`GET /services`** (`getServices`) — 放送局一覧。`EPGUpdateManageModel.ts:190` が定期取得し `ChannelDB.insert()` へ渡す
- **`GET /programs`** (`getPrograms`) — 番組表。`EPGUpdateManageModel.ts:111`。
  同じ `(networkId, serviceId)` を `/services` が載せる行と異なる tsid の番組は返さない。番組IDは tsid を含まないため、NID 0xFFFE を別の CATV 事業者が再利用していると ID が重複し、別の事業者の番組が同じ局に混ざる。`/programs/{id}/stream` も `/services` と同じ tsid の番組だけを引く (該当が無ければ 404)。`/services` に無いサービスの番組はそのまま返す
- **`GET /programs/{id}/stream`** (`getProgramStream`) — **programId 予約の録画で使う**。`RecordingStreamCreator.ts:248` が `{ id, decode, signal }` で呼ぶ。EPG 予約の録画はすべてこの経路
- **`GET /services/{id}/stream`** (`getServiceStream`) — 時刻指定予約 (`RecordingStreamCreator.ts:279`)、ライブ視聴 (`LiveStreamBaseModel.ts:290`)、データ放送 (`DataBroadcastingManageModel.ts:147`)

### 推奨 (無いと機能が落ちる)

- **`GET /config/server`** (`getServerConfig`) — **実装済み (2026-08-09)**。下記のとおり EPGStation 側の
  `config.yml` に `tunerServerType: mirakurun` を書けば回避もできるが、実装したので `auto` のままでも
  Mirakurun と判定される。以下は当時「実装しない」と判断した経緯の記録として残す
  > **EPGStation 側の対応状況 (2026-08-09 時点、実装完了・未コミット)**: `checkTunerServerType()`
  > (`src/model/epgUpdater/EPGUpdateManageModel.ts`) は `config.yml` の `tunerServerType` (`mirakurun` / `mirakc` / `auto`、
  > 既定は未指定 = `auto`) を先に見るようになった。`mirakurun` / `mirakc` が明示されていれば `getServerConfig()` を
  > 一切呼ばずに種別を確定する。**したがって recisdb-proxy 側が `/config/server` を実装しなくても、
  > 接続先の EPGStation の `config.yml` に `tunerServerType: mirakurun` と書けば Mirakurun として扱わせられる**
  > (この設定は EPGStation 側のファイルであり本プロジェクトが用意するものではないが、検証・運用の回避策として使える)。
  > `auto` の場合の判定ロジックも改善されており、`getServerConfig()` の失敗が `operationId ... is not found` や
  > 404 / 501 (エンドポイントが無いと判断できる応答) なら mirakc と判定してキャッシュする一方、
  > 接続不能や 5xx などの一時的な失敗は判定を確定させずキャッシュしない (次回呼び出しで再判定する) ようになった。
  > 未実装のまま `auto` で待ち受ける場合、明確な 404 を返すほうが「一時的な失敗」と誤認されず速く mirakc 判定される
- **`GET /events/stream`** (`getEventsStream`) — EPG の差分更新。無いと定期全取得のみになり、EIT[p/f] の即時反映と予約の追従 (`updateOnAirProgram`) が効かず、番組の延長・繰り上げの反映が最大 `epgUpdateIntervalTime` 遅れる。
  応答は JSON 配列を逐次流す形式で、クライアントは受信バッファの末尾 3 文字を落として `[...]` として `JSON.parse` する (`EPGUpdateManageModel.ts:339`)
- **`GET /tuners`** (`getTuners`) — `GET /api/status` のチューナー情報表示
- **`GET /status`** (`getStatus`) — 疎通確認 (`ConnectionCheckModel.ts:37`)。タイムアウト付きで叩かれる

### 実害が小さいもの

- `GET /services/{id}/logo` (`getLogoImage`) — `ChannelApiModel.ts:101`。実装済み (2026-08-14)。ロゴ収集器 (`tuner/logo_collector.rs`) が CDT から取り出して `logos/<nid>_<sid>.png` へ保存したものを返す。EPGStation は `hasLogoData` が `true` のサービスにしかロゴを要求しないため、まだ一度も選局していない局は従来どおり要求されない

## 4. データ構造の要求

### `Service.channel` は配列・単一オブジェクトのどちらでも EPGStation 側が受け付けるようになった

`node_modules/mirakurun/api.d.ts:65` の型定義自体は `channel?: Channel[]` (配列) のままだが、
実際に DB へ変換する `ChannelDB.createInsertValue()` (`src/model/db/ChannelDB.ts`) は
**配列でも単一オブジェクトでも受け付ける**ように改修された (`Array.isArray()` で分岐し、
単一オブジェクトの場合は型アサーション経由でそのまま使う)。`Service.channel` を
単一オブジェクトのまま返す実装でも、放送局登録が壊れなくなった見込みである。
ただし本家 (および stuayu フォーク) の**実装が返す形は配列**であり、上流の `api.yml` も配列に修正された (§1) ため、
本家互換として素直なのは配列で返すほうである。EPGStation の両対応はあくまで保険と考えること。

**旧挙動 (2026-08-08 時点、修正前)**: `insert()` は Mirakurun から受け取った `Service[]` を
DB 挿入用データへ変換するループを 1 つ回すが、このループ**全体**が 1 つの try/catch に包まれていた
(`src/model/db/ChannelDB.ts` 旧実装 43-70 行相当)。単一オブジェクトを返す実装では**先頭のサービスの変換で** `[0]` が
`undefined` になって例外が起き、**その時点でループが止まるため、例外が起きたサービス以降が変換されずに未登録のまま処理が続く**。
出力されるのはエラーログ 1 行のみ。先頭サービスで必ず例外になる実装では結果的に 0 件になるが、
「常に 0 件になる」が正しいのではなく「**例外が起きた位置以降の放送局が抜け落ちる**」が正確な挙動だった。

> **EPGStation 側の対応状況 (2026-08-09 時点、実装完了・未コミット)**: `src/model/db/ChannelDB.ts` の修正は完了しており、
> 作業ツリーには未コミットの差分として反映済みである。変換ループの try/catch を **1 サービス単位** に移し、
> 1 件の失敗が以降のサービスを巻き込まないようにしたうえで、上記のとおり `createInsertValue()` が配列・単一オブジェクトの
> 両方を受け付けるようにした。テストは `test/ut/channel-db.test.js` (配列・単一オブジェクト双方の変換、1 件失敗時に
> 以降のサービスが処理されることを検証)。ただし本稿執筆時点ではまだ未コミットで、正式版には入っていない。
> **実起動での疎通確認 (実際に本家 Mirakurun や mirakc に接続して確認すること) はまだ行われていない**。

参照されるフィールド:

- `id` (= `networkId * 100000 + serviceId`)、`serviceId`、`networkId`、`name`
- `channel[0].type` / `channel[0].channel`
- `remoteControlKeyId` (未定義なら null。地上波の並び順に使う)
- `hasLogoData`
- `type` (ARIB のサービス種別。数値でなければ null 扱い)

`channel[0].type` は `channelTypeId` の解決に使われるため、EPGStation 側が知らない値だと放送局を分類できない。
**このフォークは `GR` / `BS` / `CS` / `SKY` に加えて `NW1`〜`NW40` (県外地上波) を持つ**。

### `Program`

`api.d.ts:68-` の `Program`。EPGStation が参照する主なもの:

- `id` / `eventId` / `serviceId` / `networkId` / `startAt` (ミリ秒) / `duration` (ミリ秒) / `isFree`
- `isFree` は EIT の `free_CA_mode` を反映する。proxy は `eit.rs` で抽出し、
  `database/program.rs` の `programs.free_ca_mode` へ保存してから
  `web/mirakurun.rs::build_mirakurun_program` で `!free_ca_mode` として返す
  (Migration 026, 2026-08-31)。
- `name` / `description` / `extended` / `genres`
- `genres` — EIT `content_descriptor` (0x54) の全エントリを放送順に返す。各要素は `lv1` / `lv2` / `un1` / `un2` を含む。既存 `programs.genre` は維持し、新列がNULLの旧行は従来の1件へ `un1: 0` / `un2: 0` を補う。KonomiTV は `Program.py:354-379` で拡張ジャンルの一部について `un1` / `un2` を無条件参照する。
- `video` / `audios` — Mirakurun形式の映像・音声コンポーネントを返す。EITの `component_descriptor` (0x50) / `audio_component_descriptor` (0xC4) から取得し、DBへ保存する。KonomiTV は `KonomiTV/server/app/models/Program.py:385-392` で `video` を任意参照し、同 `:403-420` で `audios[0]` と `langs[0]` を参照する。
- 音声記述子が無い番組 — `audios` を省略し、旧形式 `audio: { componentType: 0, samplingRate: 0 }` を返す。KonomiTV は `KonomiTV/server/app/models/Program.py:433-439` で `audios` が無い場合に `audio` を必須参照する。`audios: []` は `audios[0]` で失敗するため返さない。映像記述子が無い場合は `video` を省略する。
- `relatedItems` — **イベントリレー処理で参照する** (`EPGUpdateManageModel.ts:145-171`)

**放送時間未定の番組**: ARIB の `duration = 0xFFFFFF` を本家 Mirakurun は `duration: 1` として返す。
EPGStation はこれを特別扱いし、暫定の終了時刻 (3 時間) を与えたうえで番組表 API で次番組の開始時刻まで切り詰める (`src/util/ProgramDuration.ts`)。
実際の長さや 0 を返すとこの処理が働かず、番組表と予約が壊れる。

### 4K は `BS4K` / `CS4K` として出す (2026-08-31 改訂)

**2026-08-10 の判断「`ChannelType` に `BS4K` は無いので `BS` として出す」は失効した。**
当時 EPGStation が同梱していた `api.d.ts` の `ChannelType` は
`"GR" | "BS" | "CS" | "SKY" | "NW1"〜"NW40"` までで 4K 用の型がなく、
`BS4K` を出すと `getChannelTypeId` の `default` に落ちて「その他」枠に
丸められた。現在の 4.3.0-stuayu では 4K の型が正式に追加されている。

**根拠 (EPGStation 同梱物・実コード、2026-08-31 時点):**

- `node_modules/mirakurun/api.d.ts:53`
  ```ts
  export type ChannelType = "GR" | "BS" | "CS" | "SKY" |
      "NW1" | ... | "NW40" | // NWを追加
      "BS4K" | "CS4K"; // 新4K8K衛星放送 (MMT/TLV を MPEG-2 TS へ変換して受信する)
  ```
- `src/model/db/ChannelDB.ts:258-260` — `getChannelTypeId` に
  `case 'BS4K': return 44;` / `case 'CS4K': return 45;` があり、
  `default` は 46 へ後退した。**4K は専用のチャンネル種別枠を持つ。**
- 4K は型宣言と ChannelDB だけの対応ではない。検索・予約・配信の各層に
  行き渡っている:
  - `src/model/db/RuleDB.ts:282-283, 427-428` — ルール検索条件に `BS4K` / `CS4K`
  - `src/model/db/ProgramDB.ts:917-921` — 検索対象 `channelTypes` へ追加
  - `src/model/api/schedule/ScheduleApiModel.ts:197-201`,
    `src/model/service/api/schedules.ts:60-61` — 番組表 API のクエリパラメータ
  - `src/model/api/iptv/IPTVApiModel.ts:127-128` — IPTV プレイリストの種別順
  - `src/util/EncodePresets.ts:137` — 4K 向けエンコードプリセット
- `EPGStation/package.json:61` — `"mirakurun": "git+https://github.com/stuayu/Mirakurun.git#4.3.0-stuayu"`

**判断: 出力を `BS4K` / `CS4K` に変更する** (`web/mirakurun.rs`)。
`BS` に丸めたままだと、EPGStation の番組表タブ・ルール検索の 4K 絞り込み・
IPTV の種別分けがすべて BS と混ざったままになる。

**`BS4K` / `CS4K` の振り分けは NID で行う。**
`recisdb_protocol` の `BandType` は 4K を単一の `FourK` に分類する
(`broadcast_region.rs`: `0x000B | 0x000C => FourK`)。チューナー側は両者を
区別する理由がないため。Mirakurun の契約は区別するので、行が持つ `nid` から
復元する: `0x000C` (高度広帯域CS) → `CS4K`、それ以外の 4K
(`0x000B` = 高度BS) → `BS4K` (`four_k_type_for_nid`)。

規格根拠: ARIB TR-B39 Part 1 Vol.3 §5.5 表5.5-1 (PDF pp.43-44)。
`network_id=0x000B`、ネットワーク内で一意な `tlv_stream_id`、サービス固有の
`service_id`、サービス内で一意な `event_id` を定義する。MMT/TLV の表・PID と
TS への写像は `docs/FOURK_SETUP.md` の根拠を参照。

4K 番組の識別は、proxy 内部では `nid=0x000B`、`sid=service_id`、
`tsid=tlv_stream_id` (`mmt_si` が組み直した TS の transport_stream_id へ設定)、
`event_id` で行う。MH-EIT 自体は API へ直接出さず、`mmt_si` が TS EIT へ
組み直した後に通常の EPG 収集・programs UPSERT を通る。

`/services` では高度 BS/CS の `service_type` が DB 上で未取得の場合に限り、
テレビを表す `type: 1` を返す。既知の種別はそのまま返す。EPGStation は
取得したサービスの `type: 0` と SID 0 を除外し、過去に登録済みの同じ条件の
局も削除するため、未取得を 0 として返すと局一覧から欠ける
(`src/model/epgUpdater/EPGUpdateManageModel.ts:365-377`,
`src/model/db/ChannelDB.ts:307-317`)。この確認はコードの静的解析であり、
実機での一覧・番組表の受信確認は含まない。

**入力としては `BS` も `BS4K` / `CS4K` も受け付ける。**
`type=BS` の候補バンドに `FourK` を残してあるので、この変更より前に発行された
`.ch2` エクスポート・EPGStation の行・ブックマークが持つ `type=BS` の 4K
チャンネルも解決できる。行は `(type, channel)` の組で照合されるため、
実在の BS multiplex を横取りすることはない。

**⚠️ EPGStation 側での影響**: 4K チャンネルの `channelTypeId` が
`1` (BS) から `44`/`45` へ変わる。EPGStation は `(type, channel)` を
チャンネルの同一性に使うため、**4K チャンネルは別チャンネルとして
登録し直される**。既存の 4K の予約・ルールは貼り直しが要る。
地デジ・BS・CS には影響しない。

**`/mirakurun/api/version` と `/status` の `version` は `4.3.0-stuayu` を返す**
(`MIRAKURUN_COMPAT_VERSION`)。このエンドポイントは「どの Mirakurun と
話しているか」として読まれるので、互換ターゲットのバージョンを返す
(このクレート自身のバージョンはプロジェクト固有の `/api/*` 側が返す)。
EPGStation はこの値を機能判定には使っておらず、画面右上の表示に使うだけ
(`src/model/update/UpdateManageModel.ts:453` 周辺)。

**未確認**: EPGStation が 4K サービス (H.265 / 2160p) を録画・再生時に
どう扱うか。型の問題とは別に、エンコード設定側での対応が要る可能性がある。
`EncodePresets.ts:137` に 4K 向けプリセットの記述はある。

## 5. ストリームのセマンティクス

EPGStation は録画の開始・終了をストリームの挙動そのもので判定する。パスを生やすだけでは足りない。

- **`programs/{id}/stream` は、対象イベントが EIT[p/f] で present になるまでデータを流さない**。
  EPGStation はこれを「まだ番組が始まっていない」と解釈し、チューナー異常とは別枠で既定 3 時間まで待つ (`RecordingRetryPolicy`)
- **録画の終了はストリームの終了で判定する**。別イベントが present になって Mirakurun 側が閉じることを前提にしており、
  programId 予約では `reserve.endAt` を停止に使わない
- 時刻指定予約は `services/{id}/stream` を使うため予定時刻から即データが流れる。
  EPGStation 側は `RecordingStartGate` が EIT[p/f] present を読んで、予約した番組が始まるまで録画ファイルを作らない
- **優先度は `X-Mirakurun-Priority` ヘッダで送られる** (`recPriority` / `conflictPriority` / `streamingPriority`)。
  無視すると、チューナー競合時に録画がライブ視聴に負ける
- `decode` はクエリで送られる (常時デコード済みで返すなら無視でも実害はない)

### 5.1 `GET /events/stream` のフレーミング (2026-08-09 追記)

**これは NDJSON でも SSE でもない独自形式**で、区切り方を間違えるとクライアント側で無言のまま
バッファに溜まり続ける。EPGStation の受信側実装 (`EPGUpdateManageModel.ts:389-431` と
同ファイル 921-922 行の定数) と、本家の送信側実装 (`Mirakurun/src/Mirakurun/api/events/stream.ts`) の
両方で裏を取った結果、次のとおり:

- 接続直後に **`[\n` (`5b 0a`) を単独のチャンクとして 1 回だけ書く**。クライアントは
  「チャンクが `[\n` と完全一致したら無視する」処理を持っており、他のデータと結合して送ると
  その `[\n` がイベント JSON の一部として扱われてパースに失敗する
- 以降は **1 イベントにつき `JSON.stringify(event) + "\n,\n"`** を書く。クライアントは受信バッファ `tmp` の
  末尾 4 バイトが `}\n,\n` (`7d 0a 2c 0a`) になった瞬間に `JSON.parse("[" + tmp.slice(0, -3) + "]")` を実行し、
  `tmp` を空に戻す
- **JSON 本文に生の改行を含めてはいけない** (整形出力にしない)。`serde_json::to_string` は
  文字列中の制御文字をエスケープするので、手書きで JSON を組み立てない限り自動的に満たされる
- **正常系でストリームを閉じてはいけない。** クライアントは `end` / `close` をエラー扱いして
  例外を投げる (`EPGUpdateManageModel.ts:377-386`)。したがって broadcast の `Lagged` でも
  ストリームを終わらせず、ログを出して継続するのが正しい (取りこぼしは EPGStation 側の定期全取得で埋まる)
- イベントの形は `api.d.ts:257` の `Event` = `{ resource, type, data, time }` (`time` はミリ秒)。
  `resource === "program"` の `data` は `GET /programs` の要素と同じ `Program`
- `GET /programs` と同じく、`/services` の tsid と異なる番組の更新は送らない (番組IDが重複し、差分更新で別の事業者の内容に書き換わるため)。判定に使う局一覧は最長60秒キャッシュする
- クライアントは `data.name` が `undefined` のイベントを捨てる (`EPGUpdateManageModel.ts:554`) ので、
  名前の無い行は送らない
- 本家は `?resource=` / `?type=` のクエリフィルタを持つ (一致しないイベントを書かないだけ)。
  EPGStation は無引数で呼ぶので必須ではない

**イベント同士が 1 チャンクに結合しても壊れない**点は補足しておく価値がある。`{A}\n,\n{B}\n,\n` が
まとめて届いても、`slice(0, -3)` 後に `[{A}\n,\n{B}]` となり有効な JSON 配列としてパースされる。
壊れるのは**先頭の `[\n` が後続と結合した場合だけ**なので、`[\n` を単独チャンクで送ることが要点になる。

## 5.2 実起動での疎通確認 (2026-08-12)

稼働中の検証用サーバー (`https://example.com/mirakurun`) に対し、EPGStation が実際に使う
`mirakurun` npm クライアント (`node_modules/mirakurun`, 4.3.0-stuayu) 経由で全エンドポイントを実行し、
同じ検証環境で動いている別の Mirakurun (`https://mirror.example.com`, 4.2.0) と応答を突き合わせた。

**疎通したもの** — `getDocs` / `getStatus` / `getServerConfig` / `getServices` / `getChannels` / `getTuners` /
`getPrograms` / `getEventsStream` / `getServiceStream` がすべて成功。`/docs` 経由の operationId 解決 (§1) は
実クライアントで通ることを確認した。`/events/stream` のフレーミング (§5.1) も実際に `[\n` が単独で先行し、
以降 1 イベント 1 チャンクで届いていた。`/programs` は 52,620 件を返し、`(networkId, serviceId)` が
`/services` に無いために EPGStation 側で捨てられる番組は 0 件だった。

**静的解析では見えていなかった不具合** (いずれも本パスで修正済み):

1. **`/services` が同じサービスを何度も返していた** — `channels` テーブルは (BonDriver, サービス) ごとに
   1 行なので、複数のチューナーで受かるサービスは複数行ある。実データでは `id` が重複していた。EPGStation は `id` をキーに INSERT → 失敗したら UPDATE する
   (`src/model/db/ChannelDB.ts:88-118`) ので登録自体は通るが、**最後の行が勝つ**ため、SDT 取得前の
   仮名 (`"BS09/TS1"`) や別ドライバのチャンネル表に属する `channel` 文字列が採用されうる。実際に
   「同じ `id` なのに `channel` が食い違う」状態があった。→ `unique_services()` で `(nid, sid)` ごとに 1 行へ畳む
2. **`(type, channel)` が multiplex を一意に指していなかった** — 地上波の `channel` は `physical_ch`
   (無ければ `bon_channel`) をそのまま使っていた。本プロジェクトは複数地域のチューナーを束ねる用途なので
   物理 15ch には 7 つの networkId が乗っており、`GET /channels` は別局のサービスを 1 つの multiplex として
   束ね、`/channels/GR/15/stream` は最初の 1 局しか返せなかった。→ `assign_channel_strings()` が衝突した
   ものだけ `15_32416` 形式へ振り分ける
   `/channels/{type}/{channel}/stream` はこの `(type, channel)` が指す multiplex 全体を選局するため、
   2026-10-24 以降は同じ `(nid, tsid)` の全サービス行を候補にする。別サービスだけをスキャンした
   BonDriver も候補に含め、先頭 service のドライバが満杯なら `acquire()` が別候補へ進む。
3. **`remoteControlKeyId` を返していなかった** — DB (`channels.remote_control_key`) には入っているのに
   応答に載せておらず、EPGStation の番組表でリモコン番号が使えなかった。本物 Mirakurun は地上波
   (`GR`/`NW*`) の全サービスに付け、BS/CS には付けない。CS110 では同じ列に 3 桁チャンネル番号が入るため、
   地上波の行だけ返す
4. **`/status` の `tunerCount` が実態と違っていた** — `TunerPool` のキー数を数えていたので、14 台構成の
   サーバーが `tunerCount: 1` を返していた (`/tuners` の配列長 14 とも食い違う)。→ `bon_drivers` の行数
5. **`/services/{id}/stream` が multiplex 全体を流していた** — 同じサービスで本物が 21 PID なのに対し
   34 PID (ワンセグ・サブチャンネル・データ放送が同居) を返していた。EPGStation は録画にこの
   エンドポイントを使うので、録画サイズとドロップ判定に直接効く。→ BNDP セッションと同じ
   `TsServiceFilter` を通す。実 TS 5.7MB で検証し、出力は本物の PID 集合の部分集合になった
   (差は本物側にしか無い CAT と、対象サービスの PMT に載っていない PID 1 つ)
6. **サービスフィルタが BIT (PID 0x24) を落としていた** — 5 の実測比較で判明。BIT の `affiliation_id` は
   API からは取れず、EPGStation のフォークは受信したストリームから受動収集する
   (`src/model/channel/BitParser.ts`)。→ `ALWAYS_PASS_PIDS` に追加 (BNDP 経路にも効く)
7. **`/tuners` の `types` が常に `[]` だった** — スキャン済みチャンネルの band から埋められる。
   → `channel_types_by_driver()`

**残った差分** (いずれも既知・§6 の表のとおり): `Program` の `video`/`audio`、
ロゴ、`X-Mirakurun-Priority` の反映。`NW1`〜`NW40` もこの時点では未対応だったが、§5.3 で実装した。

## 5.3 `NW1`〜`NW40` (県外地上波) の割り当て (2026-08-12)

§5.2 の比較で、**別の Mirakurun は地上波サービスの一部だけを `GR` とし、
残りを `NW1`〜`NW27` に分けている**ことが分かった。本物では `tuners.yml` に人手で書く定義だが、
proxy 側は全地上波を `GR` に入れていたため、EPGStation の番組表に数百局が 1 タブに並ぶ状態だった。

`[mirakurun] home_region` (都道府県名) を追加した。設定するとその地域の地上波だけが `GR` になり、
他の地域は **地域ID (`channels.region_id`、無ければ networkId から導出) の昇順で `NW1`〜`NW40`** に
割り当てられる (`web/mirakurun.rs::terrestrial_type_map`)。未設定なら従来どおり全地上波が `GR` なので、
単一地域の構成の挙動は変わらない。

- 都道府県名は 1 つの地域IDとは限らない (北海道は 8 個、大阪・愛知などは広域と県域の 2 個) ため、
  `recisdb_protocol::broadcast_region::region_ids_from_prefecture_name()` が返す**全ての地域ID**を
  `GR` にする。`home_region = "大阪"` なら近畿広域と大阪県域の両方
- `NW40` を超える地域は `GR` へフォールバックする。EPGStation の `ChannelType` は `NW40` までで、
  範囲外の型は `ChannelDB.getChannelTypeId` が catch-all バケット (`src/model/db/ChannelDB.ts:169`) に
  落としてしまうため
- **`NWn` の番号はスキャン結果から決まる**ので、新しい地域を受信すると後ろの地域の番号がずれる。
  ずれても放送局 ID (`networkId * 100000 + serviceId`) は変わらないため、EPGStation の録画・予約・
  ルールは維持され、番組表のタブ位置が変わるだけ
- 地域が分かれると `(type, channel)` の衝突自体が減る (§5.2-2 のサフィックスは `NWn` ごとに
  名前空間が分かれる分だけ不要になる)。`GET /channels/{type}/{channel}/stream` は帯域だけでなく
  **割り当て済みの type も突き合わせて**引く (`GR` と `NW3` はどちらも地上波のため)

実データで `home_region` を指定した場合、指定地域が `GR`、その他の地域が
地域IDの昇順で `NW1`〜`NW40` になる。サービス数や地域別の割り当ては環境に依存する。

## 5.4 `remoteControlKeyId` の欠損と NIT からの補完 (2026-08-14)

**EPGStation 側の仕様**: 番組表・放映中の放送局の並び順は `remoteControlKeyId` 昇順で、
**値が無い局は末尾へ回される** (`src/model/db/ChannelDB.ts:381-385` / `411-415`。
`findChannleTypes()` と `findAll()` の両方が同じ ORDER BY を持つ)。この 2 つは
`ScheduleApiModel` の番組表・放映中の入口 (`src/model/api/schedule/ScheduleApiModel.ts:202` /
`364`) がそのまま使うため、**キーが無い局は番組表でも放映中でも、キー順に並んだ列の後ろに
まとめて置かれる**。クライアント側は地域・系列で絞り込むだけで並び替えないので
(`client/src/model/state/guide/GuideState.ts:245-256`)、サーバーが返した順がそのまま画面に出る。

**実データで起きていたこと**: 一部の地上波局が `remoteControlKeyId: null` で、
番組表の末尾に固まっていた。該当行はいずれも **CSV インポートまたは `POST /api/channels` で
手動登録した行** で、その 2 経路は `remote_control_key` / `physical_ch` / `network_name` /
`raw_name` を NULL 固定で INSERT する (`web/api/channels.rs`)。スキャン経由の行は NIT の
TS情報記述子からキーが入るため、共有チューナー (BonDriverProxyEx 経由) のようにスキャンを
回していない構成だけが欠損する。

**対応**: 視聴・EPG 収集中の TS から NIT (PID 0x0010) を読み、**NULL の列だけ**埋める。

- `tuner/nit_collector.rs` — `EpgCollector` と同じ形。NIT actual (0x40) / other (0x41) の両方を
  読む (地上波の NIT other は近隣局を各局の `original_network_id` 付きで載せるので、
  手動登録行に足りない情報がここから取れる)。ネットワーク名だけは、そのテーブル自身が
  記述するネットワークのエントリにしか付けない (他ネットワークのエントリに付けると別局の名前になる)
- `nit_writer.rs` — `Database::fill_missing_terrestrial_metadata()` を呼ぶ。`COALESCE` で
  **既存値は上書きしない** (スキャン結果が常に優先)。適用済みの networkId を憶えておき、
  NIT が繰り返し届いても DB ロックを取らない
- **照合は networkId だけ**で `(nid, tsid)` ではない。手動登録行の tsid はプレースホルダ
  (実データでは `tsid == nid`) のことが多く、それこそが直したい行のため。地上波は
  networkId と TS が 1:1 なので別の multiplex を巻き込まない。衛星は 1 つの networkId が
  多数の tsid にまたがるので、収集側で BS/CS のエントリを捨てている
  (BS/CS のキーは TSID/SID から導出する既存経路が持つ)
- 物理チャンネルの導出 (`uhf_channel_from_frequency` / `NitTransportStream::physical_ch()`) は
  `ts_analyzer/nit.rs` に集約し、スキャン経路 (`scheduler/scan_scheduler.rs`) と共有する

**残る制約**: 埋まるのは**一度でも選局した局だけ**。ロゴ (§6) と同じで、受信していない局は
NULL のまま = EPGStation 側では末尾に並ぶ。スキャンを回すか、手動で値を入れる必要がある。

## 5.5 EPGStation の視聴・録画をダッシュボードに出す (2026-08-14)

EPGStation は Mirakurun 互換 API の `GET /services/{id}/stream` (視聴) と
`GET /programs/{id}/stream` (録画) でチューナーを占有するが、**ダッシュボードのクライアント一覧には
一切出ていなかった**。`SessionRegistry` へ登録していたのが BNDP セッション
(`server/listener.rs`) だけだったため。結果として「チューナーは動いているのにクライアントは 0 件」に
見え、録画中かどうかを画面から判断できなかった。

- HTTP 経路 (Mirakurun 互換 API と `web/stream.rs` のダッシュボード用配信) も登録するようにした。
  登録・解除はレスポンスボディの寿命に紐づく RAII (`web/http_session.rs`)
- 行には `protocol` (`bndp` / `http` / `mirakurun`) が付き、UI は「接続方式」列で見分ける。
  `GET /programs/{id}/stream` は録画なので `stream_class` を `record` で登録する
- `POST /api/clients/{id}/disconnect` は EPGStation のストリームにも効く (ボディがそこで終わる)。
  **EPGStation 側は切断を録画失敗として扱う**ので、録画中の行を切るときは承知の上で
- 信号レベル・ドロップ数は 0 のまま。HTTP は共有 broadcast を読むだけで、BNDP のような
  クライアント単位の送信キューが無く、そこでの取りこぼしという概念が無い

## 5.6 `X-Mirakurun-Priority` のチューナー競合への反映 (2026-08-22)

### 調べたこと (EPGStation 側)

- EPGStation は 3 種類の優先度を送る: `recPriority` (録画)、`conflictPriority` (競合時)、
  `streamingPriority` (ライブ視聴)。既定値はそれぞれ 2 / 1 / 0
- 送出はどちらのストリームエンドポイントでも同じヘッダ (`X-Mirakurun-Priority`)
- **EPG 予約の録画は `GET /programs/{id}/stream` を通る** (`RecordingStreamCreator.ts:248`)。
  `GET /services/{id}/stream` はライブ視聴と時間指定録画の両方が通る

### 実装

1. **優先度の伝搬**: `channel_resolve::start_tuner_for_service_with_claim()` を追加し、
   ヘッダ値を `EffectiveClaim { priority, exclusive: false }` として `acquire` へ渡す。
   ヘッダが無い/不正な場合は 0 になり、従来どおり `channels.priority` の DB 既定値が使われる。
   **Mirakurun の優先度で DB 優先度を上書きしない**(明示指定が無いときだけ DB を見る)。
   ヘッダ値は `0..=MIRAKURUN_PRIORITY_CAP` (100) にクランプする。
   **`/mirakurun/api/*` は無認証で公開されており**(実 Mirakurun クライアントは
   `Authorization` を送らないため)、この claim は `tuner/policy.rs::decide()` の退避判定に
   実際に使われる。クランプが無いと、ポートに到達できる誰でも
   `X-Mirakurun-Priority: 2147483647` を送るだけで進行中の録画を退避させられる。
   上限 100 は BNDP 側の録画閾値 (`server::session_backpressure::RECORD_PRIORITY_THRESHOLD` = 200)
   より下に置いてあり、無認証の要求が認証済みの録画を追い越せないようにしている。
   **注意: 2つの優先度は同じ尺度ではない** — BNDP は BonDriver 由来の 0..255、Mirakurun は
   実質1桁。このクランプは被害を抑えるだけで、尺度の統一はしていない(別途の設計課題)
2. **ストリームクラスの判定**: `/programs/{id}/stream` は無条件で `Record`。
   `/services/{id}/stream` は **`priority >= 閾値` なら `Record`、それ以外は `View`** として
   登録する (`web/mirakurun.rs::stream_class_for_priority`)。閾値は
   `[mirakurun] record_priority_threshold` (既定 1) で設定でき、既定値のままなら EPGStation の
   既定値 (録画 2 / 競合 1 / 視聴 0) がそのまま録画/視聴に分かれる。
   このエンドポイントには録画か視聴かを区別する他の手がかりが無いためのヒューリスティックだが、
   **ヘッダはクライアントが自由に付けられる**。Mirakurun の仕様に「正の値なら録画」という保証は
   無く、TVTest 系フロントエンド・Kodi・自作スクリプトがライブ視聴で正の値を送る環境では、
   視聴が次項の打ち切り対象になってしまう。その場合は閾値を上げて分離する。
   0 以下の閾値は 1 に丸める (すべての要求が録画扱いになるため)。
   判定はダッシュボードの「チューナーが埋まっている理由」表示と、次項の欠損時の扱いの両方に効く
3. **RECORD の欠損を無音にしない**: `Record` と判定したストリームは、
   `broadcast::error::RecvError::Lagged` (取りこぼし) だけでなく `Closed` (配信元の停止:
   チューナーリーダーが落ちた、リモートノードが落ちた) でも応答を打ち切る
   (`web/stream.rs::LossPolicy::Fatal` / `web/mirakurun_program_stream.rs`)。
   **`Closed` を正常終了として body を閉じると、EPGStation からは「200 OK が正常に終わった
   = 録画成功」に見えてしまう**ため、`UnexpectedEof` のボディエラーで終わらせ
   `disconnect_reason = record_source_closed` を残す。
   `View` は従来どおり、`Lagged` は再同期して継続・`Closed` は正常な EOF として扱う
4. **HTTP ストリームも `session_history` に残す**: 従来 BNDP セッションしか履歴行を作っておらず、
   EPGStation の録画が落ちても理由が残らなかった。`HttpStreamSession` が開始時に
   `insert_session_start`、Drop 時に `update_session_end` を行い、上記の打ち切りでは
   `disconnect_reason = record_broadcast_lag` / `record_source_closed` を記録する

### 未確認

実起動での競合検証は未実施 (§7)。

## 5.7 ローカルにチューナーが無いときのリモートノードへのフォールバック (2026-08-22)

`GET /services/{id}/stream` と `GET /programs/{id}/stream` は、**ローカルの
チューナーがどうしても取れなかったときだけ**、同じ mux を広告している
ペアリング済みノードへフォールバックするようになった。

- ローカルで受信できるチャンネルを、ピアも持っているという理由でネットワーク
  越しに取りに行くことはしない (ローカル経路には通信の障害要因が無い)
- 録画クラスの場合、`record_allowed` が付いたエンドポイントしか使わず、
  Cloudflare の公開ホスト名経由は使わない
- ダッシュボードのチューナー列には `node:<相手ノード> (<URL>)` と出るので、
  「なぜ埋まっているか」は引き続き画面から追える
- サービスフィルタ・EIT ゲート・RECORD の欠損打ち切り (§5.6) はソースが
  ローカルでもリモートでも同じ経路を通る

EPGStation から見た差は無い (同じエンドポイント・同じレスポンス)。
詳細: `docs/DISTRIBUTED_TUNER_FABRIC.md` §4.4。

**未検証**: 実際に2ノード構成で録画を通したことはまだ無い。

### 5.8 配信開始待ちのHTTPセマンティクス (2026-09-29)

EPGStation側を再確認した。録画は `src/model/operator/recording/RecordingStreamCreator.ts:384-399`
で `getProgramStream()` または `getServiceStream()` の戻り値をそのまま録画入力へ渡す。
ライブ入力も `src/model/service/stream/manager/LiveStreamSourceManageModel.ts:83-96`
で同じ `IncomingMessage` を保持する。

同梱 `mirakurun` クライアントは `node_modules/mirakurun/lib/client.js:468-478` でHTTPレスポンスの
ステータスを確認して `IncomingMessage` を返すだけで、ストリーム本体に一律のfirst-byte timeoutを
設定しない。Mirakurun側のサービスstream実装も
`node_modules/mirakurun/lib/Mirakurun/api/services/{id}/stream.js:77-96` でチューナー取得完了後に
`200` と `Content-Type: video/MP2T` を設定し、接続を閉じずbodyを流し続ける契約になっている。

recisdb-proxy は、選局・reader起動の受理後、最初のTSを待つ間もHTTP response headersを返し、
`video/mp2t` bodyを接続したまま保持する。TS到着後だけbody chunkを流し、エラーまたは導出した
first-TS猶予超過時は接続を終了する。開始待ちを示す独自chunkは送らない
(EPGStation/録画入力へTS以外を混ぜないため)。

### 5.9 `format=tlv` (生 MMT/TLV の取得、R5/R6、2026-12-30 更新)

- `GET /services/{id}/stream`、`GET /programs/{id}/stream`、`GET /channels/{type}/{channel}/stream` は、クエリ `format=ts|tlv` を受ける。未指定・`ts`・未知の値は TS (従来どおり)。`format=tlv` は生 MMT/TLV を `application/octet-stream` で返す。サービス抽出はしない (多重化全体)。
- `programs/{id}/stream?format=tlv` は TS と同じ EIT[p/f] の門で開始・終了を決める。門は同じ受信の `mmt_si` が組み直した TS から読む (詳細: `docs/FOURK_SETUP.md`)。
- 供給元が他ノードでも TLV を返せる (ノード間の TLV リース。`docs/DISTRIBUTED_TUNER_FABRIC.md` §4.2)。
- `/api/docs` は `format` を `enum: ["ts", "tlv"]` で宣言する (3 パス)。未知の値は TS として扱う。宣言は makeding/Mirakurun huggy/4.0 と同じ取り決め。
- 406 (`Requested Stream Format Unavailable`) の条件: 選ばれたローカルのチューナーが TLV を出さない / ローカルが取れず、他ノードが TLV を出せない (旧版ノードなど) / 他ノードからの番組ストリームで門用の TS リースが開けない。
- クライアント側:
  - 本家 stuayu/EPGStation (main) の録画・視聴の呼び出しは `{ id, decode, signal }` だけを渡す (`src/model/operator/recording/RecordingStreamCreator.ts:248`)。`format` を送らないので TS を受け取る。
  - 作業中のブランチ `feature/mmts-recording` (未マージ) は、BS4K/CS4K を `recordedBS4KFormat: mmts` で録るとき `getServiceStream` に `format: 'tlv'` を付ける (`src/model/operator/recording/RecordingStreamCreator.ts:588`)。406 は `StreamFormatUnavailableError` に変換され (`src/model/backend/MirakurunBackendProvider.ts:88-92`)、TS の経路で録り直す (`RecordingStreamCreator.ts:598`)。番組ストリーム (`getProgramStream`) では `format` を送らない。
- 録画に対する LossPolicy: `services/{id}/stream` は録画判定 (`Record`) のとき Fatal、`programs/{id}/stream` は常に Fatal、`channels/{type}/{channel}/stream` は Recover 固定。
- 実機での疎通は未確認 (静的解析と単体テストのみ)。

## 6. 現状の実装との差分 (2026-08-09 時点、2026-08-12 / 2026-08-22 / 2026-10-18 更新)

`web/mirakurun.rs` / `web/mod.rs:126-136` を読んだ結果 + §5.2 の実起動確認。

| 項目 | 状態 | 影響 |
| --- | --- | --- |
| `GET /docs` | 実装済み (2026-08-09) | `web/mirakurun_docs.rs`。EPGStation が呼ぶ operationId をすべて宣言。詳細と、client.js のパースが課す制約は §1 参照 |
| `Service.channel` の配列化 | 実装済み (2026-08-09) | 1 要素の配列で返し、`/docs` でも配列と宣言している。§1/§4 |
| `GET /programs/{id}/stream` | 実装済み (2026-08-09) | `web/mirakurun.rs::stream_program_by_mirakurun_id` + `web/mirakurun_program_stream.rs::ProgramGate`。§5 のセマンティクス(EIT[p/f] present まで無音、別イベント present で終了)を満たす。対象イベントが実機で一度も present にならない場合に備え、`programs.start_at + duration_secs` から 1 時間後を打ち切り期限として持つ(EPGStation 側の 3 時間待ちより短いので、こちらが先にストリームを閉じる)。実機 EIT では未検証(§7 参照) |
| `GET /events/stream` | 実装済み (2026-08-09) | `web/mirakurun_events.rs`。イベント源は `epg_writer.rs::EpgWriter::flush()` のUPSERT成功後。UPSERT前後でMirakurun programの内容(start/duration/name/description/extended/genre/free_CA)を比較し、変化した行だけ配信する。新規行も配信し、更新時刻列だけの変化はイベントにしない。`tokio::sync::broadcast` (容量 1024)、フレーミング・`resource` / `type` クエリフィルタは本家同様。`resource` は `program`、`type` は `update` 固定 (EPGStation も `create`/`update` を同一に扱う。`remove` は EIT からの消滅を検出する仕組みが無いので出さない) |
| `GET /config/server` | 実装済み (2026-08-09) | `api.d.ts` の `ConfigServer` のうち必須の `allowOrigins` / `allowPNA` のみ実値。EPGStation の `tunerServerType: auto` 判定を通すことが目的 |
| `GET /tuners` | 実装済み (2026-08-09、`types` は 2026-08-12) | `bon_drivers` 1 行 = 1 tuner。`isUsing`/`isFree` は `TunerPool` の実行状態から算出。`types` はスキャン済みチャンネルの band から算出 (`channel_types_by_driver`)。`pid`/`users`/`isRemote`/`isFault` は既定値 (理由はハンドラの doc コメントに記載) |
| `GET /status` | 実装済み (`tunerCount` は 2026-08-12 修正) | `tunerCount` は `bon_drivers` の行数 (旧実装は `TunerPool` のキー数を数えており、14 台のサーバーが 1 を返していた)。§5.2-4 |
| `Server` レスポンスヘッダー | 実装済み (2026-10-18) | Mirakurun 互換ルーターの全応答に `Server: Mirakurun/4.3.0-stuayu` を付与。`/version` の `current` / `latest` と共通定数を使う。KonomiTV の起動時 URL 判定にも必要 (`docs/KONOMITV_COMPAT.md` §2)。 |
| `GET /services` / `/programs` | 実装済み (`/services` は 2026-08-12修正、`/programs` filter は 2026-09-04追加、イベント共有解決は 2026-10-12追加) | `/services` は `(networkId, serviceId)` ごとに 1 件へ重複排除し、`(type, channel)` が multiplex を一意に指すよう衝突を解消する。`/programs` は `networkId` / `serviceId` の単独・併用filterと無指定全件をDB queryで処理する。`remoteControlKeyId` は地上波のみ。共有イベントのサブチャンネル行は、読み出し時に主サービスの名前・概要・拡張記述・ジャンルを補う。§1・§5.2-1/2/3 |
| `GET /services/{id}/stream` | 実装済み (2026-08-12 にサービスフィルタ追加、2026-08 に複数候補対応) | `TsServiceFilter` で対象サービスのみへ絞る (旧実装は multiplex 全体)。§5.2-5/6。**実起動で確認した事実**: `channels` テーブルは (BonDriver, サービス) ごとに1行なので同じサービスが複数ドライバに載ることがある。修正前は先頭行 1件だけを `tuner::acquire::acquire` に渡していたため、先頭行のドライバが満杯だと**他ドライバで既に配信中でも** 503 になっていた。`resolve_service_by_sid`/`resolve_service_by_nid_sid` が全 enabled 行を候補として渡すよう修正し、この経路で `/services/{id}/stream` 経由の EPGStation 録画・視聴が同じ恩恵を受ける (満杯ドライバでも別ドライバに相乗りして 200 が返るようになった)。詳細: `docs/STREAMING_DESIGN.md` P6「複数候補への対応」節、`docs/TUNER_PIPELINE_REDESIGN.md` |
| `GET /channels/{type}/{channel}/stream` | 実装済み (2026-10-24 複数mux候補対応) | endpointの契約どおり `(type, channel)` から `(nid, tsid)` を特定し、mux内の全 enabled service row から物理候補を集める。別サービス行にしか載っていないBonDriverも含め、同じTSを受信できる候補へ fallback する。サービス単位のフィルタは行わずmultiplex全体を流す。§5.2-2 |
| `GET /services/{id}/logo` | 実装済み (2026-08-14) | ロゴ収集器が CDT から保存した `logos/<nid>_<sid>.png` を `image/png` で返す。`hasLogoData` はそのファイルの有無 (`collected_logo_keys()` がディレクトリを 1 回読んで判定するので、数百サービス分を stat しない)。**ロゴは放送波からしか手に入らないため、一度も選局していない局には出ない**。ファイルが無ければ 404、サービス id として解釈できない値なら 400 |
| SID/TSID 0 の仮チャンネル行 | 実装済み (2026-09-11) | `usable_channels()` で `sid != 0 && tsid != 0` を満たさない行を除外し、`/services` と `/channels` に物理チャンネルだけの仮行を出さない。**本番 (fuku) で確認した事実**: 修正前は `/services` に `serviceId: 0` の偽サービスが 31 件 (「40Ch」「29Ch」など物理ch名) 出ていた。しかも仮行 `(nid, tsid=0)` も 1 multiplex として `assign_channel_strings()` の衝突判定に数えられ、**仮行が自然なチャンネル文字列を先取りし、実在の multiplex が長い形へ押し出されていた** (例: 仮行が `GR/24_32128`、NHK総合・岐阜 (32128, 32128) が `GR/24_32128_32128`)。修正後は偽サービスが消え、実在 multiplex のチャンネル文字列が短くなる (`24_32128_32128` → `24_32128`、衝突相手が無くなれば `24`)。**サービス ID (`networkId * 100000 + serviceId`) は変わらないので予約・録画は維持されるが、EPGStation 側でチャンネル情報の再取得 (再起動) が要る** |
| `remoteControlKeyId` の欠損 | 実装済み (2026-08-14) | 手動登録 (CSV インポート / `POST /api/channels`) した行は `remote_control_key` が NULL で、EPGStation の番組表・放映中で末尾に回されていた。視聴・EPG 収集中の NIT から NULL の列だけ補完する (`tuner/nit_collector.rs` → `nit_writer.rs`)。**一度も選局していない局は埋まらない**。§5.4 |
| ダッシュボードのクライアント表示 | 実装済み (2026-08-14) | EPGStation の視聴・録画ストリームがクライアント一覧に出るようになった (`protocol` = `mirakurun`)。切断・グラフ・プレビューも同じ行から使える。§5.5 |
| `format=ts\|tlv` (3 ストリーム) | 実装済み (2026-12-30、ノード間中継と番組ストリームを含む) | §5.9。`/api/docs` に `enum: ["ts","tlv"]` で宣言。`format=tlv` は生 MMT/TLV (`application/octet-stream`)、出せなければ 406。番組ストリームは `mmt_si` が組み直した TS の EIT[p/f] で門を開閉し、本体だけ TLV。実機未確認 |
| `X-Mirakurun-Priority` | 実装済み (2026-08-22、閾値設定を 2026-08-23 追加、claim購読を 2026-09-28 追加) | `/services/{id}/stream` と `/programs/{id}/stream` の両方で、ヘッダ値を `EffectiveClaim.priority` として `tuner::acquire::acquire` へ渡し、同じ priority/usage の claim 付き購読を作る (`channel_resolve::start_source_for_service_with_claim`)。**DB のチャンネル優先度を置き換えるのではなく、明示指定が無いときだけ DB 既定値へフォールバックする**。既存 reader の live exclusive claim はロックで、録画要求でも退避できない。録画判定の閾値は `[mirakurun] record_priority_threshold` (既定 1)。§5.6 |
| `NW1`〜`NW40` | 実装済み (2026-08-12) | `[mirakurun] home_region` に地元の都道府県名を設定すると、その地域の地上波だけ `GR`、他は地域ID昇順で `NW1`〜`NW40` (`web/mirakurun.rs::terrestrial_type_map`)。未設定なら従来どおり全地上波が `GR`。§5.3 |
| `Program.extended` | 実装済み (2026-09-04) | DB保存済みextended文字列を、型定義どおり `{ [description: string]: string }` として返す (`node_modules/mirakurun/api.d.ts:86-88`)。保存時点でARIB item境界を連結済みのため、復元を装わず単一の「番組詳細」項目に格納する。EPGStationは全key/valueを結合して詳細へ保存する (`src/model/db/ProgramDB.ts:274-288,325-340`) |
| `Program.video` / `audios` | 実装済み (2026-10-21) | EIT 0x50 / 0xC4 から取り込み、Migration 042で保存。情報がある場合のみMirakurun形式の `video` / `audios` を返す。記述子無しはKonomiTVの `Program.py:433-439` が必須参照する旧形式 `audio` に中立値を返す。§1 / `docs/EPG_DESIGN.md` |
| `Program.genres[*].lv1/lv2/un1/un2` | 実装済み (2026-10-21) | EIT 0x54 の全エントリを Migration 043 で保存し、番組API / イベント配信 / ノード同期へ流す。KonomiTV の `Program.py:355-375` が拡張ジャンルで参照する `un1` / `un2` を含め、各要素に4キーを出す。既存 `genre` 列は維持。§1 |
| `Program.relatedItems` | 無し | EPGStation のイベントリレーに未対応。`relatedItems` が無いこと自体は EPGStation の `isMainProgram()` が未定義ならtrueを返すため、番組の通常取り込みには影響しない |
| `isFree` | 常に `true` 固定 | 無料/有料の判別ができない |
| 放送時間未定 (`duration: 1`) | 未確認 | 番組表・予約が壊れうる |
| 衛星の `channel` 文字列 (`BS15_0` 形式) | 簡略化 | 表示のみ。実害は小さい |

**EPGStation 側の対応が正式版に取り込まれた場合の影響**: 本プロジェクトは `Service.channel` を配列で返すよう
実装したため、§4 の `ChannelDB` 修正 (配列・単一オブジェクトの両対応) が正式リリースに入るかどうかに関わらず
放送局登録は通る。`tunerServerType` についても `GET /config/server` を実装したため、EPGStation 側が
`auto` のままでも Mirakurun と判定される。**したがって、この 2 点はもう EPGStation 側の未コミット修正に
依存しない。**

### 残っている作業 (優先度順)

1. ~~**実起動での疎通確認**~~ — 2026-08-12 に実施済み (§5.2)。ただし**録画そのものは未検証**:
   `GET /programs/{id}/stream` の EIT[p/f] ゲートが実際の放送波で開閉するかは、EPGStation から
   予約を通して初めて確認できる (§7)
2. ~~`X-Mirakurun-Priority` をチューナー競合ポリシーへ反映する~~ — 2026-08-22 実装 (§5.6)。実起動での競合検証は未実施
3. `Program.relatedItems`、放送時間未定 (`duration: 1`) — `relatedItems` はイベントリレー実装が前提。放送時間未定は別途収集モデルの拡張が前提
4. ~~`NW1`〜`NW40` (県外地上波)~~ — 2026-08-12 実装 (§5.3)。衛星の `channel` 文字列 (`BS15_0` 形式) は未対応のまま

## 7. 未確認事項

- **API の疎通確認は 2026-08-12 に実施済み** (§5.2)。上の 3 点のうち 2 (`/events/stream` の
  チャンク境界) と 3 (`/docs` 経由の operationId 解決) は実サーバーに対して確認できた。
  **未確認のまま残っているのは 1 の `GET /programs/{id}/stream` の EIT[p/f] ゲート**
  (present の検出、別イベント present での終了) で、これは EPGStation から実際に予約を入れて
  録画させないと観測できない。§5.2 で入れたサービスフィルタもこの経路を通るため、
  **最初の 1 本は録画結果 (映像・音声・字幕が揃っているか、ファイル冒頭が欠けていないか) を必ず確認すること**
- §5.2 / §5.3 の修正はいずれも**稼働中のサーバーへはまだ反映されていない** (このワークツリーでの
  ビルドまで)。デプロイ後に確認すること:
  1. `/services` の件数が実サービス数まで減っていること (本番データでは 770 → 307)、EPGStation 側の
     放送局一覧が重複なく登録されること
  2. `[mirakurun] home_region` を設定した場合、番組表のタブが地域ごとに分かれること。**設定を
     後から変えると EPGStation 側の `channelType` が一斉に変わる**ため、変更するなら EPGStation の
     放送局更新を挟むこと (放送局 ID は変わらないので予約・録画は維持される)
- `decode` クエリを無視して常時デコード済みを返す運用で、EPGStation 側に不都合が出ないか
- §5.6 の優先度伝搬が実際の競合で意図どおり働くか (録画が視聴を退避できるか、逆が起きないか)。
  競合が起きる構成でしか観測できない
- §5.6 の「priority > 0 なら録画扱い」ヒューリスティックが、EPGStation 側の
  `streamingPriority` を 0 より大きく設定している利用者で誤判定しないか。誤判定すると
  ライブ視聴がラグで切断される (録画としては正しい挙動だが視聴としては過剰)
- §1・§3・§4・§6 に記した EPGStation 側の改修 (`ChannelDB` の配列/単一オブジェクト両対応、
  `tunerServerType` の明示指定、`/docs` 取得失敗時のログ) は**実装は完了しているが未コミット**であり、
  いつ・どのバージョンで正式リリースに取り込まれるかは未確定。本ファイルの当該記述は
  2026-08-09 時点の作業ツリーの状態に基づく (`git status` で未コミットの差分として確認済み)。
  EPGStation側の実起動は未確認。互換APIの実機疎通は下記§7に追記。
- §1 に記した上流 Mirakurun (`/path/to/Mirakurun`, `upstream-main`) の `api.yml` 修正
  (`Service.channel` の配列化) も**未コミット**であり、EPGStation の `node_modules/mirakurun` に反映される
  タイミングは未確定。反映前の EPGStation 環境では `/docs` 相当の同梱定義は依然として単数を宣言している

### 2026-08-30 実機4K疎通メモ

`http://192.0.2.10:40080` で実起動APIを確認した。`GET /mirakurun/api/services` は
4K 5サービスを NID=11/SID=141,151,161,171,181 として返した一方、SI未取得の
BonDriverラベル「ＮＨＫ ＢＳ８Ｋ」を `id=0`, `networkId=0`, `serviceId=0` のサービスとして
返していた。原因は `recisdb-proxy/src/scheduler/scan_scheduler.rs:1089-1101` の
SIなし仮登録。修正後はこの行をDBへ登録しないため、EPGStationへ偽サービスを広告しない。

同実機の `GET /mirakurun/api/services/1100141/stream` はチューナー競合時503を返し、
再試行では実TSを取得できなかった。視聴成功・録画成功・H.265再生は未確認。
