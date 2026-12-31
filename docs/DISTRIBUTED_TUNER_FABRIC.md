# Distributed Tuner Fabric

## EPG remote execution

`remote_prefer_metadata_execution` 有効時は認証済み
`POST /node/v3/epg/metadata` でremote node側のEIT解析を使う。remote側は通常の
`acquire()` とbroadcast購読側の `EpgCollector::new_metadata()` を使い、放送TSではなく
`ProgramUpsert`相当の結果だけを返す。scheduler と `LocalMuxServer` のmetadata収集は
ストリーム用とは別の `MuxLeaseManager` で `(network_id, tsid)` を排他する。長いEPG dwell中は
guardがTTLの3分の1ごとに更新し、guard dropやタスクキャンセルで即時解放する。プロセス停止時は
TTLで回収する。stream leaseはEPG mux lockを取らず、通常の`acquire()`で選んだチューナーを
`RemoteLeaseManager` がstream leaseとして管理する。
`remote_allow_ts_transport` が無効でも、このmetadata経路はTS転送を行わない。

### EPG番組行の定期同期

ペアリング済み・有効なノードから、チューナーを使わずに番組行を取得する。供給側の
`POST /node/v3/epg/programs` は `network_ids`、`cursor_updated_at`、`cursor_id`、`limit` と任意の
`max_updated_at` を受け取り、終了していない行を `(updated_at, id)` のkeyset順で返す。初回要求で
`max_updated_at` がない場合、供給側が自身の時計で `now - 120秒` を決めて返答へechoする。要求側は
その値を後続ページにも渡し、1周期の全ページで同じ上限を使う。`updated_at` の上限によりページ中の
行集合を安定させ、10秒以内のEpgWriter遅延で未反映の行は次周期に拾う。部分周期はカーソルを
巻き戻さず、受信済み最終行の位置から次周期へ進むため、大量の集中データでも同じ範囲を繰り返さない。
`limit` は1〜2000に丸める（既定1000）。要求側は1ページ2000行（供給側の上限と同じ）で取得する。
初回ページ（カーソル0,0）または要求側が `include_coverage=true` を付けたページでは `epg_scan_states` の
mux単位section coverageも返す。要求側は周期ごとの最初のページで `include_coverage` を立てるので、
coverageは周期ごとに更新される。p/f・scheduleの更新時計も失わない。

同期タスクはノード機能有効時だけ起動し、起動60秒後、その後600秒ごとに実行する。DBの実効設定で
`enabled` と `allow_remote` が有効なときだけ、ローカルの有効チャンネルから得たNIDを要求する。
ノードごとにカーソルをメモリ保持し、1周期100ページまで、受信行はEpgWriterのキューを通さず
1ページ単位でDBへ書き込む。未知NIDは破棄し、coverageは各時刻の大きい値へマージする。接続先は
route syncと同じ有効endpointの先頭応答を使う。同期はペアノードを並列に処理し（1ノードの接続待ちが他ノードを遅らせない）、ノードごとのHTTPクライアントは周期をまたいで再利用する（資格情報が変わったときだけ作り直す）。EPG応答（`/node/v3/epg/metadata`・`/node/v3/epg/programs`）だけgzip圧縮し、TS streamとprobeは圧縮しない。供給側のEpgWriterは受信から最大10秒遅れて書き込むため、
旧サーバーからwatermarkのechoがない場合は従来互換動作に戻り、周期完了時にカーソルを120秒巻き戻す。
要求・返答の追加フィールドは `#[serde(default)]` で省略可能にしてある。多段中継では上流の古い
`updated_at` 行がカーソルより前に入り得るため、完全な履歴再同期を保証しない。旧ノードの404/405は
互換性上のdebug扱いとする。

`POST /node/v3/epg/metadata` の `RemoteEpgMetadataRequest` は、従来の固定滞在時間
`dwell_secs` に加えて `dwell: Option<RemoteEpgDwell>` を持つ。`RemoteEpgDwell` のフィールドは
`min_dwell_secs`、`normal_dwell_secs`、`max_dwell_secs`、`idle_section_timeout_secs`、
`target_future_coverage_hours` である。

`RemoteEpgMetadataReply` は `programs` に加えて `status`、`elapsed_secs`、`sections_seen`、
`services_total`、`services_complete`、`coverage_until` を返す。追加フィールドはすべて
`#[serde(default)]` の任意値である。

新ノードから旧ノードへ送る場合、旧ノードは `dwell` を無視して従来の固定滞在を続ける。
旧ノードから新ノードへ返る場合、追加フィールドが欠落していてもdefaultで受理し、番組行が
あれば `Partial`、0件なら `NoData` として扱う。このため新旧どちらの組み合わせでも
metadata経路を利用できる。remote metadataではsection/TSは自ノードへ転送されないため、
返却された `coverage_until` は受信側の `epg_scan_states.section_coverage_until` に保存し、
`epg_service_coverage` のローカルsection行は作らない。

## Dashboard setup flow

The Vue dashboard presents distributed nodes as local/remote PC and reception
area concepts. Normal setup uses a four-step wizard: purpose, one-time pairing
connection information, automatic transport confirmation, and final review.
Node IDs, credentials, endpoint kinds, weights, and raw path measurements are
available only under Expert Mode. The existing pairing API remains unchanged;
the browser receives the credential only through the one-time pairing flow and
`GET /api/nodes` continues to expose only `paired`.

The dashboard translates probe values into human-readable speed, stability,
viewing, and recording states. Cloudflare Public paths are explicitly shown as
view-only when `record_allowed` is false. The topology preview is rendered in
Vue/SVG-compatible markup and changes to a vertical layout on narrow screens.

`GET /api/nodes` also returns backend-owned `setup_status` items, topology data,
and route-area members. Route areas can be renamed, deleted, and updated through
the dashboard without changing the route selection algorithm. Manual node
updates use the existing `POST /api/nodes` upsert; an omitted credential
preserves the stored credential, so credentials are never read back to the
browser. API failures include a stable `error_code` alongside the raw detail
for UI translation.

The wizard performs the pairing handshake as a temporary registration, then
runs the existing VIEW/PREVIEW/RECORD probe. If no VIEW path is admitted, the
new local peer is deleted automatically and the UI reports the rollback. The
remote node may retain its reciprocal peer entry because the pairing protocol
persists both sides during the handshake.

Probe results are cached in process memory for topology display. A path without
a cached result is reported as `unmeasured`, not healthy. Continuous passive
measurement and persistent path-health storage remain future work.

The dashboard bundles the browser entry of `qrcode` and displays the same
offline-safe `recisdb://pair?...` value as a QR and copyable text. Expired codes
are rejected in the UI and can be reissued without changing the connection
format.

When deleting a paired node, the dashboard API first calls the authenticated
`DELETE /node/v3/peer` endpoint on the remote node. If every endpoint is
unreachable, local deletion still completes but the response and UI tell the
operator to remove the reciprocal entry on the other node. This fallback is
necessary because the remote peer cannot be deleted without a live authenticated
transport connection.

Automatic transport selection must not be described as continuously optimal.
Current normal routing is still the static preference order LAN, Tailscale,
Cloudflare private, Static, direct Internet, and Cloudflare public. `score_path`
is used by explicit probing and admission decisions; continuous PathHealth
storage and dynamic failover remain future work.

Status: implementation design for `feat/distributed-tuner-fabric`.

The goal is not merely remote BonDriver access. The fabric must keep viewing
responsive and recordings reliable when RF reception, BonDriver behaviour,
remote hosts, WAN paths, VPNs or tunnels are degraded independently.

## 1. Separate identities from routes

A broadcast service and the way it reaches a tuner are different things.

```text
LogicalService (NID/TSID/SID)
        |
        v
LogicalMux (NID/TSID)
        |
        +-- ReceptionRoute: site-a UHF xx, direct ISDB-T
        +-- ReceptionRoute: site-a UHF yy, weak repeater
        +-- ReceptionRoute: site-b node, direct ISDB-T
        +-- ReceptionRoute: CATV TSMF carrying logical BS
```

`NID/TSID/SID` is never replaced by a service name or RF channel number as an
identity key. The same mux may have multiple reception routes.

`LogicalBroadcastType` and `DeliveryType` are independent. For example, a BS
mux received through CATV transmodulation is represented as:

```text
logical_broadcast = BS
ultimate_delivery = CATV_TRANSMODULATION / CATV_TSMF
```

This lets channel/EPG identity remain BS while route selection can prefer a
direct satellite reception route and keep CATV as a later fallback.

## 2. Reception qualification

A one-time NID/TSID decode is discovery, not proof that a route is usable.
Physical routes transition through:

```text
Discovered -> Validated -> Usable -> Preferred
                     \-> Degraded -> Quarantined
```

A quarantined route remains in the database and is re-probed at low priority;
it is not deleted. This matters for antenna changes, maintenance, fading and
seasonal changes.

Qualification considers at least:

- PAT/SDT presence and expected NID/TSID
- sustained sample byte count and bitrate
- TEI / continuity-counter / sync error rates
- scramble rate where applicable
- tune latency and first-TS latency
- locally normalized signal quality

Raw `IBonDriver::GetSignalLevel()` values are diagnostic only. They are not
compared between different driver families or sites because BonDriver does not
standardize one common physical meaning for that float.

Promotion/quarantine thresholds and route-switch hysteresis are recisdb policy,
not claimed ARIB thresholds. Defaults must be operator-tunable and learned
against real hardware.

## 3. Site and route groups

A deployment can define groups containing site-a, site-b and other nodes. A
group limits the search domain;
it does not merge unrelated services.

For a requested NID/TSID, only nodes advertising that logical mux are
candidates. Source selection hard-gates unusable/quarantined routes first, then
considers:

1. already-running identical mux (cheap sharing)
2. reception state / confidence
3. ultimate delivery preference
4. local tuner capacity and load
5. predicted tuner-ready latency
6. normalized source/TS quality
7. network path viability

RF/source quality and network path health are independent failure domains.

## 4. Node transport

The dashboard/Mirakurun HTTP server and the inter-node transport do not share a
listener or connection pool. Node transport has its own listener and starts
automatically. A node with no paired peers only waits for pairing requests and
does not offer a tuner remotely.

Baseline transport is HTTP/2. It is used as framing/multiplex infrastructure,
not as a REST design constraint and not through gRPC.

- `https://`: TLS (HTTP/2 through ALPN), suitable for direct Internet exposure.
- `http://`: HTTP/2 prior knowledge (h2c), permitted only on an already encrypted
  trusted overlay such as Tailscale or a Cloudflare private network.
- Cloudflare published/public hostname transport is a fallback and bootstrap
  path, not the preferred sustained RECORD path.

Future HTTP/3/QUIC can be negotiated as an optional capability without changing
lease or TS-frame semantics.

Connection policy should eventually maintain separate pools for:

- control/topology/lease renewal
- VIEW
- PREVIEW
- RECORD (prefer dedicated connection per recording)
- active probes

A lossy or congested live-view connection must not consume the flow-control
window used by an unrelated recording.

### 4.1 Pairing (`POST /node/v3/pair`)

Every other node endpoint requires a `NodeCredential` (32 random bytes, hex) in
`Authorization: Bearer` plus `x-recisdb-node-id`. Pairing is the one endpoint
that establishes the first credential, and it is therefore the only one not
authenticated that way.

Being reachable is deliberately **not** sufficient. Sitting on the same
Tailnet, LAN or Cloudflare private network gets a caller to the listener and no
further: without a live one-time code the request is `401`.

Flow:

1. On node A the operator issues a code from the dashboard
   (`POST /api/nodes/pairing`). The plaintext code (64 bits of entropy,
   formatted `XXXX-XXXX-XXXX-XXXX`) is returned **once, in that response**.
   Only its SHA-256 is written to `node_pending_pairings`, so a database dump or
   backup cannot be replayed into a trusted peer, and the dashboard can only
   ever report *that* a code is outstanding and until when.
2. On node B the operator enters A's node-transport URL and the code
   (`POST /api/nodes/pairing/redeem`). The dashboard shows B's automatically
   discovered, editable endpoint candidates (all enabled by default; Tailscale
   first) and sends them with B's `NodeIdentity` to A's `POST /node/v3/pair`.
   These are the endpoints A should use to reach B back.
3. A redeems the code with a single `DELETE ... WHERE code_hash = ? AND
   expires_at_unix_ms > ?`. Because that is one statement, two concurrent
   redemptions cannot both succeed — exactly one sees a non-zero row count.
   A then generates the shared `NodeCredential`, stores B as a `remote_nodes`
   row, trusts it in memory immediately (no restart), and returns
   `PairingAcceptance { identity, credential }`.
4. B stores the same credential against A. Both sides now authenticate with it,
   and A's `remote_nodes`/`node_endpoints` rows contain B's advertised
   endpoints. An empty endpoint list remains accepted for old clients, but it
   does not provide a reciprocal route until an endpoint is added.

Rules that must not be relaxed:

- TTL is 10 minutes (`PAIRING_CODE_TTL`) and redemption is single-use.
- The credential is never logged, never rendered in `Debug`
  (`NodeCredential`'s impl prints `**redacted**`), and never serialized back to
  the browser. `GET /api/nodes` reports `paired: true/false` only.
- `/node/v3/pair` is rate limited (10 failures per 60s fixed window,
  `PAIRING_ATTEMPT_LIMIT`/`PAIRING_ATTEMPT_WINDOW`) and answers `401`
  identically for a malformed code, an unknown code and an expired one; once
  the window's budget is spent every further attempt is `429`, again without
  distinguishing the cases. Every rejected attempt counts towards the same
  budget — a malformed code and the self-pairing check included — or the
  limiter would be bypassed by interleaving requests that take a cheaper exit.
  A *successful* redemption clears the failure count (those failures were an
  operator mistyping the code, and the next node to pair must not be locked
  out by them) but **not** the window itself: restarting the window would hand
  a fresh full budget of guesses to anyone who obtains, or merely observes,
  one valid pairing.
- On startup `NodeTransportState::reload_peers()` repopulates the in-memory
  credential map from `remote_nodes`, so pairings survive restarts.

The node listener is enabled by default, but its default bind is deliberately
narrow: loopback plus the local Tailscale addresses (`100.64.0.0/10` and
`fd7a:115c:a1e0::/48`) on the next port after `[server] listen`. Thus the
standard `0.0.0.0:40070` proxy listener does **not** imply a
`0.0.0.0:40071` node listener. If the proxy uses port 65535, the node listener
uses the safe fallback port 20773. Tailscale addresses are rechecked
periodically, so a node started before Tailscale still adds its listener later.

`[node] enabled = false` disables the node listener and the Web-router merge.
`[node] listen` accepts one address or an array and is the explicit opt-in for
LAN, wildcard, or Internet binds. A non-loopback, non-Tailscale bind logs a
warning because the transport is plaintext h2c. `[node] serve_on_web = true`
also mounts `/node/v3/*` on the Web port and logs a warning; its default is
false. The display name can be changed at runtime from the dashboard's
「分散ノード」 screen.

#### Endpoint advertisement

The bind address is not itself a peer address. For a wildcard listener
(`0.0.0.0` or `::`), the server enumerates addresses from the existing OS
commands (`ip -o addr`/`ifconfig`, or Windows `ipconfig`) and also consults
`tailscale status --json` when available. Loopback, link-local, multicast and
unspecified addresses are omitted. Candidates are emitted as `http://` URLs on
the node port, ordered Tailscale (`100.64.0.0/10` or
`fd7a:115c:a1e0::/48`), private LAN, then other interface addresses. A
non-wildcard listener contributes only that address. No new interface-discovery
crate is required.

`POST /api/nodes/pairing` keeps the legacy `node_listen_addr` field and adds an
`endpoints` array. `GET /api/nodes` includes the same array under `local`, and
authenticated `GET /node/v3/hello` advertises it as well. These fields use
`#[serde(default)]` where received, so an alpha.20 peer that omits them remains
compatible. The pairing wizard uses the first enabled candidate for the QR/text
connection, and lets the redeeming operator uncheck or edit its own candidates.

### 4.2 Leases (`POST /node/v3/lease`)

`node/serve.rs` (supply) and `node/consume.rs` (demand) are the two halves of
using a peer's tuner.

Serving side (`LocalMuxServer::open_lease`):

1. `RequestContext::enter_node` runs first — loop detection, hop cap and the
   shared end-to-end budget. The caller subtracts what it already spent
   (`spent_ms`); a hop never restarts a full timeout.
2. The logical mux is resolved to **every** local physical route and handed to
   `tuner::acquire::acquire` as one request, carrying the peer's
   `EffectiveClaim` verbatim. A remote recording therefore contends with local
   viewers under exactly the same policy — no per-hop reinterpretation.
3. A `RemoteMuxLease` is created and a pump task takes a `TunerSubscription`
   *before* returning, so the reader never looks idle in the window between
   acquire and the task being scheduled.
4. The pump re-aligns broadcast chunks to 188-byte boundaries and publishes
   `NodeTsFrame`s into the lease's replay buffer and live fanout.

The pump follows the RECORD rule: a `broadcast` `Lagged` on a RECORD lease
closes the lease loudly (`record_broadcast_lag`) rather than emitting a stream
with an unannounced hole. VIEW/PREVIEW clear the carry buffer, set
`DISCONTINUITY` on the next frame and continue.

When the source is waiting for its first converted TS, the pump emits a
zero-payload `STARTING` frame using the existing `NodeTsFrame` version. The
frame is progress, not TS: the new consumer ignores it and extends the
first-data deadline. A new `OpenLeaseReply.first_data_grace_ms` carries the
supplier's derived deadline and is `#[serde(default)]`; an older reply omits it
and the consumer keeps the legacy wait-until-close behavior. Older frame
decoders already accept the existing version and zero-length payload, so an
older peer neither needs the new JSON field nor sees fabricated TS packets.

Consuming side (`RemoteMuxStream`):

- Republishes into a plain `broadcast::Sender<Bytes>` — the same shape
  `SharedTuner` hands local consumers, so downstream needs no remote branch.
- Renews at half the lease TTL, and releases explicitly on drop (the TTL is the
  backstop if that request never lands). TTLs are per stream class
  (`LeasePolicy`: VIEW 8s, PREVIEW 10s, RECORD 25s) — RECORD gets the longest
  window because it is the one that must survive a transport flap, VIEW the
  shortest because a dead viewer should free the peer's tuner quickly.
- A consumer that crashes sends no release at all. Its lease then expires on
  its own: the serving side's pump re-checks the lease every second and stops
  when it is gone, and a janitor task (`main.rs`, every 5s,
  `RemoteLeaseManager::reap_expired`) is the backstop for a lease whose pump is
  no longer running.
- On connection loss it reconnects with `from_seq = last_sequence + 1`. If the
  peer's replay buffer no longer covers that point it answers `410 Gone`:
  **RECORD ends with an error**, VIEW/PREVIEW restart from live.

Status: both halves are implemented and reachable over the transport. The
request-path arbitration fallback is now shared by HTTP/Mirakurun and BNDP
sessions; the serving side remains local-only by construction.

#### Raw MMT/TLV leases (`payload: "tlv"`)

A lease can carry the raw MMT/TLV a 4K reader receives before conversion,
for Mirakurun `?format=tlv` requests served from a peer
(`docs/FOURK_SETUP.md`「Mirakurun 互換 API で生 TLV を取る」).

- `OpenLeaseRequest.payload` and `OpenLeaseReply.payload` are
  `"ts"` (default) or `"tlv"`, `#[serde(default)]` and **omitted when TS**,
  so a TS request/reply is byte-identical to what older nodes exchange.
- The supplier checks after `acquire` that the reader runs the MMT/TLV
  converter (`SharedTuner::delivers_tlv`); otherwise it answers
  `406 Not Acceptable` and schedules the idle reader for close. It then
  subscribes to the reader's raw TLV fanout instead of the TS one.
- The pump cuts frames at TLV packet boundaries (`TlvPacketizer`, at most
  188,000 bytes of whole packets per frame) and sets the new frame
  flag `TLV` (`1 << 4`). Only TLV frames may have a payload that is not a
  multiple of 188. Packet-aligned frames keep a VIEW discontinuity (dropped
  frames) on a packet boundary, so the consumer's bytes stay parseable; a
  resync inside the source stream is marked `DISCONTINUITY`. RECORD keeps the
  no-silent-gap rule unchanged.
- Mixed versions: an older supplier ignores the request field and opens a TS
  lease; its reply has no `payload`, which reads as TS. The consumer
  (`RemoteMuxStream::open_with_payload`) then releases that lease at once and
  reports `FormatUnavailable` — TS is never handed out as TLV. An older
  consumer never sends `payload`, so it never receives `TLV` frames.
  `NodeCapabilities.supports_tlv` (default `false` when absent) is
  informational only.
- `open_best_with_payload` skips a peer that refused the format and tries the
  next. If no peer succeeded and at least one refused the format, the HTTP
  layer answers 406 so EPGStation retries as TS (which any peer can serve).
- `programs/:id/stream?format=tlv` from a peer opens a second, TS lease on the
  same peer and endpoint (`RemoteMuxStream::open_companion`) to feed the
  EIT[p/f] gate. The peer's ordinary arbitration places it; normally it joins
  the reader that already serves the TLV lease (not verified on hardware).
  Both leases are released with the response body.

### 4.3 Route advertisement sync (`GET /node/v3/routes`)

`node/advertise.rs` builds what this node offers. `node/sync.rs` keeps the
60-second tick as a recovery path, but occupancy changes also refresh the local
advertisement immediately and send an authenticated, best-effort change notice
to paired peers. A notice only wakes the receiver to pull `GET /routes`; it does
not carry route data and an older peer simply continues with the periodic tick.

Outbound, one advertisement per (mux, driver, tuning) triple from the enabled
`channels` rows. Three fields that are easy to get wrong:

- `logical_broadcast` comes from the **NID** first (`classify_nid`), so a 4K
  mux is 4K even on a row scanned before band classification existed — nothing
  downstream may run B25 over it (`docs/FOURK_SETUP.md`).
- `ingress_delivery` / `ultimate_delivery` are separate from the logical
  family. A BS mux arriving over CATV is `logical_broadcast: bs` with a CATV
  delivery, never "a CATV channel".
- `available_slots = 0` is still advertised. "Busy" and "cannot receive this"
  are different answers, and a peer needs to tell them apart. The field keeps
  its legacy meaning: truly free slots plus slots held only by background work.
  New peers also receive `running`, `free_slots`, `background_slots`,
  `lowest_client_priority`, `locked_slots`, and `capacity_info_known`. The last
  field distinguishes a real zero from an old advertisement that omitted the
  live-capacity fields.

Inbound, each peer's list replaces that peer's rows in `reception_routes`
wholesale — a route it stopped advertising must stop being a candidate. Route
ids are namespaced per node (`<node>::<route_id>`) because two nodes can
legitimately use the same DLL path and tuning. Advertisements that would route
back through this node are dropped by `validate_for` (loop detection).

Non-routable states (`Discovered`, `Quarantined`, `Disabled`) are stored but
never returned as candidates, so a weak or duplicated relay can be re-probed
later instead of being deleted and rediscovered forever (§2).

The stored picture is a **cache, not an authority**: a peer can still refuse
the lease, and `available_slots` may already be stale when it is read.

`available_slots` in an advertisement includes readers held only by background
work (EPG active scan / background scan): a viewer or a peer lease evicts those
(`EntryState::background_only`). `free_slots` counts slots with no occupying
reader; `background_slots` counts occupied background-only readers;
`lowest_client_priority` ignores locked slots; and `locked_slots` counts slots
with an exclusive claim. All added wire fields use serde defaults. An older
peer is treated as capacity-unknown and tried in the ordinary available tier,
preserving compatibility while retaining the cached-route caveat.

### 4.4 Using a peer from HTTP/Mirakurun and BNDP paths

`channel_resolve::start_source_for_service_with_claim` returns a
`StreamSource`: either a local `SharedTuner` or a `RemoteMuxStream`.

The three BNDP selection paths (`SetChannelSpace`, v1 `SetChannel`, and
`SelectLogicalChannel`) use the same `tuner::acquire::AcquireError` admission
predicate (`channel_resolve::should_try_remote_fallback`) and the same
remote lease helper. For a mux classified as FourK by its NID, a BNDP client
advertising raw TLV tries a TLV lease first and falls back to TS when the
format is unavailable. Other muxes request TS directly; the actual lease
payload determines whether BNDP sends `TlvData` or `TsData`. The mux identity comes from the resolved
channel map entry (`NID`, `TSID`); the session's canonical claim and
`StreamClass` are passed through unchanged. This permits the operator to keep
the site-a-side site-b `channels` rows while setting that driver's
`max_instances=0`: local acquire fails by typed capacity/lock/start errors and
the BNDP session opens the site-b lease directly instead of using a cascaded
BonDriver.

Session delivery is an exclusive `SessionStreamSource`: local mode owns a
`TunerSubscription`; remote mode owns a `RemoteMuxStream` and its
`broadcast::Receiver<Bytes>`. Replacing or dropping the remote variant sends
lease release (with the lease TTL as backstop), including channel switches,
`CloseTuner`, and disconnect cleanup. `StopStream` and `PurgeStream` retain
the lease; while no receiver is attached, frames are discarded until the next
`StartStream` or until the handle is dropped. RECORD keeps
the existing fatal `broadcast::Lagged` behavior. Remote BNDP signal level is
20 dB while frames arrived within the active window, otherwise 0 dB; this
avoids scan code treating a live peer as an absent channel.

**The remote path is a fallback, never a preference.** It is only tried when
no local tuner could serve the request. A locally receivable channel is never
sent over the network just because a peer also has it — the local path has no
transport failure domain at all.

Peer selection uses a pure requester-side policy (`node::route::rank_remote_routes`):

1. the exact mux is already running on the advertised route;
2. a truly free or background-only slot exists;
3. a non-locked client slot has a lower priority than the requester's claim;
4. the advertisement reports only locked or higher-priority occupied slots.
   A legacy peer that omits the new fields is treated as tier 2 (ordinary
   available) for compatibility.

Within a tier, configured route priority, reception confidence, source quality,
and the best known transport-path score are compared in that order. The lease
endpoint remains authoritative, so a stale tier-1/2 result can still return
409/503 and is skipped immediately. The request has one end-to-end real-time
deadline. Lease-open HTTP requests use the remaining request budget, including
slow local tune/reader startup; control, probe, and lease-maintenance requests
have bounded operation timeouts. Stream open bounds only response headers; its
body remains long-lived.

Within a selected peer, endpoints are ordered by measured path health when a
dashboard probe has persisted it, then by the existing fallback order: LAN,
Tailscale, Cloudflare private, static, direct Internet, Cloudflare public. Two
of those rules are not mere preference:

- RECORD only uses endpoints the operator marked `record_allowed`.
- RECORD refuses `CloudflarePublic` outright — a general-purpose HTTP proxy is
  a bootstrap and fallback path, not a sustained recording path (§4).

The whole search shares one `REMOTE_SEARCH_BUDGET_MS` budget across every peer
and endpoint tried; it is never reset per attempt. Parallel hedging is
intentionally not used: opening two leases temporarily consumes two tuner
slots, and cancelling the loser races with the winner becoming visible. The
advertised priority tiers already avoid avoidable 409 attempts without that
capacity spike.

Downstream is unchanged: `BodyReceiver::Remote` is just a
`broadcast::Receiver<Bytes>`, so service filtering, the EIT gate and the
RECORD `LossPolicy::Fatal` rule all behave identically. The dashboard shows
`node:<peer> (<url>)` in the tuner column so a busy tuner still explains
itself.

## 5. End-to-end request context

Every inter-node acquisition carries one immutable arbitration context:

```text
request_id
trace_id
stream_class
EffectiveClaim { priority, exclusive }
remaining end-to-end deadline
origin_node
visited_nodes
hop_count / max_hops
```

Each hop subtracts time already spent. A remote hop never starts a fresh full
retry budget. Re-visiting a NodeId or exceeding `max_hops` is an immediate route
error.

`EffectiveClaim` is computed once. `exclusive` is a second ranking component;
it is never encoded by replacing priority with `i32::MAX`.

## 6. Transport path selection

A reception route identifies *which source*. A `TransportPath` identifies *how
to reach the same remote source*.

Candidates include:

- LAN
- direct Internet TLS
- Tailscale Direct
- Tailscale Peer Relay
- Tailscale DERP
- Cloudflare private route / mesh-style private path
- Cloudflare published/public tunnel
- operator-specified static endpoint

Path health stores conservative measurements such as RTT p50/p95, p10 and EWMA
throughput, jitter, stall/reconnect rates and confidence. RECORD gives much
more weight to stalls/reconnects and requires bandwidth headroom; VIEW gives
more weight to startup latency and RTT.

Active bandwidth probes are lower priority than useful traffic. Passive
measurements are preferred; full active probes are suppressed while RECORD
traffic is active.

Tailscale/cloudflared are adapters, not hard runtime dependencies. If an adapter
is unavailable, statically configured endpoints keep working.

## 7. Connection-independent RemoteMuxLease

A network connection is not tuner ownership.

```text
Physical tuner -> RemoteMuxLease -> ReplayBuffer -> TransportPath
```

Each lease stores the authenticated requester NodeId separately from the
supplying `owner_node`. Renew, release, and stream operations require the same
requester; another paired peer receives a not-found response. Lease IDs are
therefore not the object-level authorization boundary.

If the active Tailscale path dies, the source node keeps the tuner lease alive
for a bounded grace period while continuing to append RECORD data to its replay
window. The consumer may reconnect to the same lease through Cloudflare/direct
transport.

Node TS frames carry:

```text
generation
sequence
source monotonic timestamp
flags
188-byte-aligned TS payload
```

The reconnecting node requests `from_seq=N`. If the requested generation and
sequence remain in the replay window, the same source can resume without a
silent gap.

An **empty** window is not the same as "nothing was lost": `prune` drops every
entry once the source has been quiet for `max_age`. `replay_from` therefore
compares against `next_sequence` (the number the next frame will carry) when
there is no oldest entry, so a stale `from_seq` is still answered `TooOld`
rather than an empty success that would resume at the live edge with an
unannounced hole.

Replay limits are both time- and byte-bounded; message count is not a memory
budget. A RECORD replay gap or lease loss takes the sole local broadcast sender
ownership and closes all downstream receivers; pump termination alone is not a
channel-close guarantee. VIEW/PREVIEW transport interruptions still reconnect
and resume when replay permits it.

Remote stream lifecycle uses persistent cancellation state shared by pump and
renew tasks. Drop sets the state before notifying waiters, and an in-flight
renew request is raced against cancellation, so a dropped stream cannot start
another renewal after the request returns.

A generation change means a different source epoch. RECORD must not silently
stitch a different reception route merely because NID/TSID matches. Seamless
cross-source failover would require an explicit TS stitcher handling PCR,
continuity counters, PSI versions and timestamps and is a separate feature.

## 8. Stream classes

### VIEW / PREVIEW

Loss may be tolerated to stay near live edge. A detected node-frame gap marks a
discontinuity and the receiver may continue.

### RECORD

Silent loss is forbidden. A broadcast receiver lag, a **closed source**
(the tuner reader stopped, or the peer node went away), a node-frame sequence
gap, an expired replay request or an unrecoverable source change terminates the
stream with an explicit error. Ending the HTTP body *normally* on a closed
source is not acceptable either: the response is already `200 OK`, so a clean
EOF reads downstream as a complete recording that happens to be short
(`disconnect_reason = record_source_closed`). Upstream EPGStation/Mirakurun can then retry instead of
producing a file that looks successful but contains an unknown hole.

The existing Mirakurun program-recording endpoint follows this rule as well.

## 9. BonDriver health

Packet integrity alone is insufficient. A driver that eventually succeeds but
needs seconds for every open/tune/first-TS must be demoted before users suffer
that latency repeatedly.

Runtime health includes:

- OpenTuner latency/failures
- SetChannel latency/failures
- first-TS latency/timeouts
- no-data stalls
- worker restarts/crashes when worker isolation is enabled

The combined driver score multiplies stream-integrity quality by runtime-health
quality so either kind of failure can demote the route.

### 9.1 Where the numbers come from

- **Startup latency** is measured across `SharedTuner::start_reader` in
  `tuner::acquire` (open + SetChannel + ready, as one number — the DLL does not
  separate them for us).
- **First-TS latency** is recorded by the reader loop on its first chunk. A
  reader that ran its whole life without ever producing TS is recorded as a
  `first_ts_timeout`: "said yes, then delivered nothing" is invisible to packet
  statistics, because there are no packets to be wrong about.
- **Soft stalls** and **hard no-data timeouts** are counted separately by the
  reader watchdog. The soft threshold is half the configured hard timeout,
  clamped to 3–10 s, and each gap counts once rather than once per second — a
  single 30 s outage must not bury a driver's score.
- **Open/tune failures** are written immediately when `start_reader` fails, so
  a driver that cannot start is demoted without waiting for anything.
  `AddrNotAvailable` is classified as a *tuning* failure ("no such channel on
  this driver"), not an unhealthy driver.
- Everything else is written once when the reader stops, because stalls only
  accumulate while it runs.

A driver with no samples scores a neutral `1.0`. Treating "unknown" as "bad"
would make selection avoid every newly added tuner.

### 9.2 Circuit breaker (`tuner::open_backoff`)

```text
Healthy ──repeated slow opens──▶ Degraded
   │                                │
   └────repeated failures───────────┴──▶ Open
                                         │ cooldown elapsed
                                         ▼
                                      HalfOpen ──success──▶ Healthy
                                         │ failure
                                         └──────────────▶ Open
```

- **Degraded** comes from the *soft* deadline: an open that succeeds but takes
  longer than 5 s, three times in a row. The path stays admitted — a slow tuner
  beats no tuner — but its failure threshold drops from 3 to 2, and
  `tuner::policy` already ranks it below healthy siblings through the quality
  score.
- **Open** rejects every request until an exponential cooldown elapses (capped
  at 30 s, so a permanently broken driver is still retried at a human-visible
  cadence).
- **HalfOpen** admits **exactly one** trial. Before this, a queue of clients
  waiting out a cooldown all hit the DLL the instant it expired. A trial nobody
  reports back on is released after 30 s, so one lost caller cannot close the
  path forever.

`acquire` calls `try_admit` once per attempt (it *takes* the trial slot) and
reports the outcome through `record_success_with_latency` / `record_failure`.

The dashboard's BonDriver list shows the state in the 状態 column with the
remaining cooldown, because "the circuit is open for another 12 s" is a reason
a user can act on and a bare failure is not.

Long term, untrusted/poor native BonDriver code should run in a supervisor-owned
worker process. Tokio blocking-task timeouts can abandon a waiter but cannot
force a hung native DLL callback to return; a process boundary is required for
hard containment.

## 10. GUI principles

Normal setup should require only:

1. Add/pair node (code/QR)
2. Give it a display/site name
3. Optionally add it to a route group such as `Kanto`
4. Leave transport selection on `Auto`

The detail screen may show discovered paths, current transport, RTT, conservative
bandwidth, stability, Tailscale Direct/PeerRelay/DERP state, and source/tuner
health. Operator controls are overrides (`disable path`, `record not allowed`,
`metered`, `priority`) rather than overwriting automatic measurements.

## 11. Failure-domain rule

Never punish a reception route for an unrelated network failure.

```text
SourceHealth    RF / TS / BonDriver
NodeHealth      process / CPU / memory / workers
TransportHealth direct / Tailscale / Cloudflare path
```

Example: a Cloudflare path to site-a can be Degraded while the site-a UHF
route remains Healthy. Route learning must preserve that distinction.

## 12. Implementation status

The feature branch introduces domain types, route/path selection, qualification,
HTTP/2 node transport, application-level node credentials, Tailscale probing,
connection-independent remote leases, sequenced framing, RECORD replay and
SQLite fabric tables. Existing tuner/session/Mirakurun acquisition paths are
being migrated incrementally so the critical local tuner path remains usable at
each commit.

Done:

- Node domain types, store schema, path scoring, qualification, replay/framing.
- Node transport listener (always-on, derived from `[server] listen` port + 1),
  wired into `main.rs` and served on its own port. The same `/node/v3/*`
  routes are also merged into the web dashboard listener, so a site reachable
  only through a dashboard HTTP tunnel (e.g. a Cloudflare Tunnel public
  hostname for `web_listen`) can be paired and leased via
  `https://<that hostname>` without publishing another port. A bind failure is logged while
  the dashboard and local proxy continue running.
- One-time pairing (§4.1), dashboard API and the 分散ノード dashboard tab,
  including issuing/redeeming codes and per-class path probes.
- Central arbitration correctness the fabric depends on: a single canonical
  `EffectiveClaim` per request, all-candidates acquire, no caller-side
  preselection, `Stopping` never reused, RAII slot-permit transfer.

- Lease supply and demand (§4.2): `POST /node/v3/lease`, the local pump, and
  `RemoteMuxStream` with renew / reconnect / `from_seq` resume and the RECORD
  no-silent-gap rule.
- Route advertisement build/exchange/persistence (§4.3).
- Circuit breaker on the driver open path (§9.2).
- Driver runtime health is now actually measured and fed into selection
  (§9): startup latency, first-TS latency, soft stalls, hard no-data timeouts
  and open/tune failures. Before this the table existed and `tuner::policy`
  already multiplied by `runtime_score`, but nothing ever wrote a sample, so
  the score was permanently `1.0`.
- Remote fallback for `GET /mirakurun/api/services/:id/stream` and
  `/programs/:id/stream` (§4.4), including per-class endpoint admission.
- Remote fallback for BNDP `SetChannelSpace`, v1 `SetChannel`, and
  `SelectLogicalChannel`, with the same typed error predicate and lease source
  helper as HTTP.
- Raw MMT/TLV leases (§4.2「Raw MMT/TLV leases」) for Mirakurun
  `?format=tlv` on `services/:id/stream` and `programs/:id/stream`. Unit
  tested (framing, packetizer, wire compatibility); not yet run between two
  real nodes.

### 12.1 First real two-site test (2026-09-28, anonymized WAN test)

The first test with two physical sites exposed three defects that no unit test
covered, all fixed:

- **The node listener spoke HTTP/1.1 only.** axum was built without its
  `http2` feature while `NodeTransportClient` uses `http2_prior_knowledge()`,
  so every node request (pair, hello, lease) was reset. A regression test now
  issues an h2c request over a real TCP socket
  (`listener_accepts_http2_prior_knowledge_over_tcp`).
- **IPv6 endpoints were advertised by a `0.0.0.0` listener.** They could never
  connect. A `0.0.0.0` listener now advertises IPv4 only; `::` keeps both.
- **Unreachable endpoints made a probe take ~100 s.** Node clients now bound
  TCP connect to 5 s, and a probe skips the download samples when every ping
  failed.

The physical two-site test confirmed the BNDP remote fallback path in a real
environment. It also confirmed that route admission can intentionally reject
one direction when measured capacity is below the VIEW requirement. Detailed
bandwidth, RTT, congestion-counter and per-site switching results are omitted.

The test also confirmed that a retained `channels` row with
`max_instances=0` can resolve a service while forcing the BNDP session to open
a remote lease. `allow_remote=true` then permits EIT retrieval as remote
metadata. Lease release on `CloseTuner` was confirmed.

Not done yet:

- **Local and remote are not ranked together.** Remote is a fallback tried
  after local arbitration fails, not a candidate `tuner::policy::decide` weighs
  against local drivers. Ranking them in one place needs a single lease type
  covering both a local `SharedTuner` and a remote stream (the TunerManager
  step below). Until then a healthy peer cannot beat a marginal local tuner.
- **Path selection on the request path is static, not measured** (§4.4).
- Route-group weights are stored but not consulted during candidate
  generation.
- **No per-operation soft/hard deadlines.** The breaker below distinguishes a
  slow open from a failed one, but `SetChannel`, first-TS and `Stop` still
  share one timeout budget each rather than a soft/hard pair.
- **No BonDriver process isolation** (`recisdb-driver-worker`,
  `DriverSupervisor`). `spawn_blocking` + timeout cannot kill a thread stuck
  inside a native DLL call, and a DLL crash still takes the proxy with it.
