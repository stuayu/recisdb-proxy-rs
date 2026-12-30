# Web APIリファレンス

最終更新: 2026-08-01

Webダッシュボードが使用するAPIの一覧。`/api/*` は、認証が有効な場合に `Authorization: Bearer <token>` が必要です。ストリームとファイル取得を除き、レスポンスはJSONです。

## 監視・セッション

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/stats` | サーバー統計 |
| GET | `/api/clients` | 接続中クライアント一覧 |
| GET | `/api/events` | ダッシュボード更新SSE |
| GET | `/api/client/:id/quality` | クライアント品質 |
| GET | `/api/client/:id/metrics-history` | 5分間のメトリクス履歴 |
| POST | `/api/client/:id/disconnect` | クライアント切断 |
| POST | `/api/client/:id/controls` | 優先度・排他制御の上書き |
| GET | `/api/session-history` | セッション履歴 |

## BonDriver

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/tuners` | 互換用チューナー一覧 |
| GET | `/api/bondrivers` | BonDriver一覧 |
| POST | `/api/bondriver` | BonDriver登録 |
| GET | `/api/bondriver/:id` | BonDriver詳細 |
| POST | `/api/bondriver/:id` | BonDriver更新 |
| DELETE | `/api/bondriver/:id` | BonDriver削除 |
| POST | `/api/bondriver/:id/scan` | 手動スキャン開始 |
| GET | `/api/bondriver/:id/quality` | ドライバー品質 |
| GET | `/api/bondrivers/ranking` | ドライバー品質ランキング |
| GET | `/api/scan-history` | スキャン履歴 |

`POST /api/bondriver` と `POST /api/bondriver/:id` は、`dll_path` が `tsmfbond:` で始まるのに
形式が不正な場合 (搬送波が2本未満、チャンネル数とBonDriver数の不一致など) は 400 を返します。

`GET /api/tuners` はBonDriverごとに `state` と `stopping_readers` を返します。`stopping_readers` は停止要求後も
リーダータスクが終了していないインスタンス数です。ダッシュボードはこれを「停止待ち」と表示します。

## チャンネル・クライアント設定

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/channels` | チャンネル一覧。`bondriver_id`、`enabled_only`、`group_logical`、`limit` / `offset`、`q`、`sort` / `desc`、`sort2` / `desc2`、`sort3` / `desc3` に対応。ソートキーは `ChannelsView.vue` の列キーを固定allowlistで解決し、未対応値は `channel_name` にフォールバックする。 |
| POST | `/api/channel` | チャンネル登録 |
| POST | `/api/channel/:id` | チャンネル更新 |
| DELETE | `/api/channel/:id` | チャンネル削除 |
| POST | `/api/channel/:id/toggle` | 有効・無効切替 |
| POST | `/api/channels/batch` | 複数行の更新・削除 |
| GET | `/api/channels/export` | CSVエクスポート |
| POST | `/api/channels/import` | CSVインポート (`text/csv`) |
| GET | `/api/client-view/targets` | `Tuner=` 候補一覧 |
| GET | `/api/client-view` | 仮想チューニング空間のプレビュー |
| GET | `/api/client-view/files/:kind` | TVTest・EDCB設定ファイル生成 |

チャンネル更新・一括更新は `channel_name`、`priority`、`is_enabled`、`bon_driver_id`、`nid`、`sid`、`tsid`、`bon_space`、`bon_channel` を扱います。`bon_space` / `bon_channel` は、キーを省略すると変更なし、`null` で消去、数値で設定です(空欄は `null` として送られます)。CSV更新でも同じ物理割当を反映します。

## アラート

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/alerts` | アラート一覧 |
| POST | `/api/alerts/:id/acknowledge` | 確認済みに変更 |
| GET | `/api/alert-rules` | ルール一覧 |
| POST | `/api/alert-rules` | ルール登録 |
| DELETE | `/api/alert-rules/:id` | ルール削除 |

## 設定

| Method | Path | 用途 |
| --- | --- | --- |
| GET/POST | `/api/config` | 互換用一括設定 |
| GET/POST | `/api/scan-config` | スキャン設定。確認間隔は最大5秒以内、同時実行数は次回の確認時、タイムアウト等は次に開始するスキャンから反映(再起動不要) |
| GET/POST | `/api/tuner-config` | チューナー最適化設定 |
| GET/POST | `/api/tsreplace-config` | BNDPセッション向け外部エンコード設定 |
| GET/POST | `/api/preview-config` | ブラウザプレビュー設定 |
| GET/POST | `/api/encode-profiles` | エンコードプロファイル一覧・登録 |
| POST/DELETE | `/api/encode-profiles/:id` | エンコードプロファイル更新・削除。`target_bitrate` / `extra_args` は、キーを省略すると変更なし、`null` で消去 |

## サーバー管理

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/service/status` | OSサービスの登録状況・稼働状況と、現在の再起動方式 |
| POST | `/api/service/restart` | サーバー自身の再起動 |

`GET /api/service/status` は既定で自プロセスの登録名（サービスとして起動されていない場合は `recisdb-proxy`）をシステムスコープで問い合わせます。`?name=<名前>`・`?scope=user` で対象を変えられます。名前に使えるのは英数字と `.` `_` `-` のみで、それ以外は400を返します。

レスポンス例:

```json
{
  "success": true,
  "supported": true,
  "running_under_service_manager": true,
  "restart_method": "service_manager_respawn",
  "service": {
    "supported": true,
    "manager": "systemd",
    "name": "recisdb-proxy",
    "scope": "system",
    "installed": true,
    "running": true,
    "enabled": true,
    "detail": "active"
  }
}
```

`restart_method` は `POST /api/service/restart` が実際に取る手段です。

- `service_manager_respawn` — プロセスを終了し、systemd の `Restart=always` / launchd の `KeepAlive` による自動再起動に任せる（root権限不要）
- `service_control_manager` — 切り離したプロセスから `sc stop` → `sc start` を実行する（Windowsサービスとして動作中）
- `exec_self` — サービス管理下ではないので、同じ引数で自分自身を起動し直す

再起動すると視聴中・録画中のセッションはすべて切断されます。応答を返し切ってから再起動するため、実際の停止までには約1秒の猶予があります。

サービスの**登録・削除はWeb APIにはありません**。管理者権限が必要な操作であり、任意の実行ファイルをネットワーク越しに常駐登録できると権限昇格の経路になるためです。登録はセットアップウィザードか `recisdb-proxy service install` から行います。

### BonDriverの健全性

`GET /api/bondrivers` の各行に次が入る。

- `breaker_state` — `healthy` / `degraded`（開けるが毎回遅すぎる）/ `open`（連続失敗で一時停止中）/ `half_open`（復旧確認の1件だけ通している）
- `breaker_retry_in_secs` — `open` のとき、次に試すまでの秒数
- `quality_score` — ストリーム品質 × 実行時ヘルス（起動レイテンシ・stall・失敗）の積。`1.0` は「観測がまだ無い」も意味する

ダッシュボードの「状態」列に出る。詳細: `docs/DISTRIBUTED_TUNER_FABRIC.md` §9。

## 分散ノード

ノードトランスポートは常時起動する（未ペアリング時は待機のみ）。これらは
**ダッシュボード側**のAPIで、通常の `/api/*` 認証に従う。
待ち受け先はプロキシ本体の `[server] listen` と同じIP・ポート+1で自動決定し、
ペアリングコード発行レスポンスの `node_listen_addr` に表示する。
ノード間通信そのものは別リスナー・別名前空間 (`/node/v3/*`、`NodeCredential` 認証) で、
ダッシュボードのBearerトークンとは無関係。

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/nodes` | ローカルID・登録ノード・エンドポイント・ルートグループ・発行済みペアリング・ノードごとの受信可能経路数の一覧 |
| POST | `/api/nodes/local` | ローカルノードの表示名をDBへ保存し、再起動なしでピアへの表示へ反映 |
| POST | `/api/nodes` | リモートノードの手動登録・編集（エンドポイントは丸ごと置換） |
| POST | `/api/nodes/:id/state` | リモートノードの利用を一時停止/再開（資格情報と経路キャッシュは保持） |
| DELETE | `/api/nodes/:id` | リモートノードと資格情報・経路キャッシュを削除 |
| POST | `/api/nodes/:id/probe` | 全エンドポイントを実測し、VIEW/PREVIEW/RECORD ごとの最良経路を返す |
| POST | `/api/nodes/pairing` | ワンタイムのペアリングコードを発行する |
| POST | `/api/nodes/pairing/redeem` | 相手ノードのURLとコードを指定してペアリングする |
| POST | `/api/node-route-groups` | 受信エリア（ルートグループ）を作成、または `id` 指定で改名する |
| DELETE | `/api/node-route-groups/:id` | 受信エリアを削除する（所属ノードの割り当ても消える） |
| POST | `/api/node-route-groups/member` | ルートグループを作成し、ノードを重み付きで追加・更新する |
| DELETE | `/api/node-route-groups/member` | ノードを受信エリアから外す |

`route_groups.name` は UNIQUE。`POST /api/node-route-groups` に既存の名前を渡した場合の挙動は
`id` の有無で分かれる。**`id` なし**は同名の既存エリアをそのまま返す（作成は冪等）。
**`id` あり**で他のエリアが既にその名前を使っていれば `409 route_group_name_taken` を返す
（SQLiteのUNIQUE違反を500として素通しにしない）。存在しない `id` は `404 not_found`。

`POST /api/nodes` の `endpoints` は丸ごと置換で、**同一エンドポイントの重複は保存前に畳む**
（`node_endpoints` の `UNIQUE(node_id, endpoint_json)` を踏ませない）。

**クレデンシャルはレスポンスに出さない。** `GET /api/nodes` が返すのは `paired: true/false` だけ。
`POST /api/nodes/pairing` が返す平文コードは**その1回だけ**で、サーバーにはSHA-256しか保存しない
（失くしたら再発行する）。有効期限10分・1回限り。詳細は `docs/DISTRIBUTED_TUNER_FABRIC.md` §4.1。

## ストリームと静的資産

| Method | Path | 用途 |
| --- | --- | --- |
| GET | `/api/stream/service/:sid` | 生TSまたは `?profile=preview` の変換TS |
| GET | `/logos/:file` | チャンネルロゴ |
| GET | `/static/vue/*path` | バイナリに埋め込んだVue成果物 |

`mpegts.js` はnpm依存としてVueバンドルへ同梱されるため、CDNや別置きの `/static/mpegts.js` には依存しません。

## Mirakurun互換API

`[mirakurun] enabled = true` の場合のみ `/mirakurun/api` にマウントされます。この名前空間はMirakurunクライアント互換性のためBearer認証を使用しません。

- `GET /version`
- `GET /status`
- `GET /channels`
- `GET /services`
- `GET /services/:id/stream`
- `GET /channels/:type/:channel/stream`

`GET /services/:id/stream`、`GET /programs/:id/stream`、`GET /channels/:type/:channel/stream` は、クエリ `format` で形式を選ぶ。

- `format` 省略・`ts`・未知の値: MPEG-2 TS (`video/mp2t`)
- `format=tlv`: 生の MMT/TLV (`application/octet-stream`)。サービス抽出はせず、多重化全体を返す。チューナーが TLV を出さないとき、または他ノードも TLV を出せないときは 406 を返す
- `programs/:id/stream?format=tlv` は TS と同じく EIT[p/f] で番組の開始・終了を判定し、本体だけを TLV で返す

詳細は `docs/FOURK_SETUP.md` の「Mirakurun 互換 API で生 TLV を取る」と `docs/EPGSTATION_COMPAT.md` §5.9 を参照。
