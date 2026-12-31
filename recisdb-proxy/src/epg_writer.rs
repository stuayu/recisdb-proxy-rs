//! Background task that batches parsed EIT events into periodic UPSERTs
//! against the `programs` table (Migration 015).
//!
//! `EpgCollector` (`tuner/epg_collector.rs`) runs inside the tuner reader
//! thread and has no `Database` handle available to it (see that module's
//! doc comment for why). Instead it forwards parsed rows through a
//! process-wide mpsc channel, installed here in [`EpgWriter::new`] and
//! drained by [`EpgWriter::run`].
//!
//! Shaped like `alert::AlertManager` (owns the shared `DatabaseHandle`,
//! `run(self)` loop spawned once from `main.rs`), but driven by the mpsc
//! channel instead of a fixed timer alone: events are buffered in memory
//! (deduped by `(nid, sid, tsid, event_id)`, keeping the newest `updated_at`) and
//! flushed either when [`FLUSH_INTERVAL`] elapses or [`FLUSH_BATCH_SIZE`]
//! records have queued up, whichever comes first — "毎チャンク書くのでは
//! なく、一定間隔(例: 10秒)か一定件数でフラッシュ" from the design.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;

use log::{debug, error, info, warn};
use tokio::sync::{broadcast, mpsc};
use tokio::time::MissedTickBehavior;

use crate::database::ProgramUpsert;
use crate::server::listener::DatabaseHandle;
use crate::tuner::epg_collector;

/// Flush the buffered batch after this much time, even if it hasn't reached
/// [`FLUSH_BATCH_SIZE`].
const FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// Flush early once this many distinct events are buffered, so a busy
/// multiplex (BS carries schedule-other sections for many services at
/// once) doesn't grow the in-memory buffer unbounded between timer ticks.
const FLUSH_BATCH_SIZE: usize = 500;

/// Prune rows older than 24h only once every this-many flushes (a `DELETE
/// ... WHERE` full-table scan does not need to run on every 10s flush).
/// 30 flushes at the default 10s interval is ~5 minutes.
const PRUNE_EVERY_N_FLUSHES: u32 = 30;
/// Coverage is auxiliary and expensive to derive from all program rows.
/// Passive writes arrive continuously, so refresh at most once per minute.
const COVERAGE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// EPG batching/UPSERT task. See module doc comment.
pub struct EpgWriter {
    database: DatabaseHandle,
    rx: mpsc::Receiver<ProgramUpsert>,
    /// Fan-out for `GET /mirakurun/api/events/stream`
    /// (`web/mirakurun_events.rs`) — every record that is successfully
    /// UPSERTed is also broadcast here so EPGStation's incremental EPG
    /// updater sees it without waiting for its next full `/programs` poll.
    /// The `Sender` is created once in `main.rs` and shared with
    /// `web::state::WebState` so both sides hold the same channel; see that
    /// field's doc comment for the capacity rationale.
    events_tx: broadcast::Sender<ProgramUpsert>,
}

impl EpgWriter {
    /// Create the writer and install its sender as the process-wide target
    /// for every `EpgCollector` (`tuner/epg_collector.rs`). Must be called
    /// at most once per process — there is only one `Database`/writer.
    /// A second call is logged as a warning (not a panic: a programming
    /// mistake here must never bring down the server) and its `EpgWriter`
    /// will simply receive no events.
    ///
    /// `events_tx` is the same `broadcast::Sender` handed to
    /// `web::state::WebState` (wired up in `main.rs`) — see
    /// [`Self::flush`] for what gets sent through it and when.
    pub fn new(database: DatabaseHandle, events_tx: broadcast::Sender<ProgramUpsert>) -> Self {
        let (tx, rx) = mpsc::channel(epg_collector::EPG_CHANNEL_CAPACITY);
        if !epg_collector::set_global_sender(tx) {
            warn!(
                "[EpgWriter] a global EPG sender was already installed; this EpgWriter \
                 instance will receive no events (EpgWriter::new called more than once?)"
            );
        }
        Self {
            database,
            rx,
            events_tx,
        }
    }

    /// Run the batching/UPSERT loop. Never returns during normal operation
    /// (same convention as `alert::AlertManager::run`); intended to be
    /// `tokio::spawn`ed once from `main.rs`.
    pub async fn run(mut self) {
        // Keyed by (nid, sid, tsid, event_id) — the table's UNIQUE constraint —
        // so a burst of duplicate present/following + schedule sections for
        // the same event within one flush window collapses into a single
        // UPSERT, keeping only the newest `updated_at`.
        let mut batch: HashMap<(u16, u16, u16, u16, u8), ProgramUpsert> = HashMap::new();
        let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut flush_count: u32 = 0;
        let mut last_coverage_refresh = None;
        let mut pending_coverage_muxes = HashSet::new();

        loop {
            tokio::select! {
                maybe_event = self.rx.recv() => {
                    match maybe_event {
                        Some(record) => {
                            let key = (record.nid, record.sid, record.tsid, record.event_id, record.source as u8);
                            match batch.entry(key) {
                                Entry::Occupied(mut e) => {
                                    merge_batched(e.get_mut(), record);
                                }
                                Entry::Vacant(e) => {
                                    e.insert(record);
                                }
                            }
                            if batch.len() >= FLUSH_BATCH_SIZE {
                                self.flush(&mut batch, &mut flush_count, &mut last_coverage_refresh, &mut pending_coverage_muxes).await;
                            }
                        }
                        None => {
                            // The static sender lives for the process
                            // lifetime, so this should not normally happen.
                            // Flush what we have and stop rather than spin.
                            self.flush(&mut batch, &mut flush_count, &mut last_coverage_refresh, &mut pending_coverage_muxes).await;
                            info!("[EpgWriter] channel closed, stopping");
                            return;
                        }
                    }
                }
                _ = ticker.tick() => {
                    self.flush(&mut batch, &mut flush_count, &mut last_coverage_refresh, &mut pending_coverage_muxes).await;
                }
            }
        }
    }

    async fn flush(
        &self,
        batch: &mut HashMap<(u16, u16, u16, u16, u8), ProgramUpsert>,
        flush_count: &mut u32,
        last_coverage_refresh: &mut Option<Instant>,
        pending_coverage_muxes: &mut HashSet<(u16, u16)>,
    ) {
        let records: Vec<ProgramUpsert> = batch.drain().map(|(_, v)| v).collect();
        let count = records.len();
        let muxes = coverage_muxes(&records);

        let mut db = self.database.lock().await;
        match if records.is_empty() {
            Ok(Vec::new())
        } else {
            db.upsert_programs_changed(&records)
        } {
            Ok(changed) => {
                debug!(
                    "[EpgWriter] flushed {} program row(s); dropped_program_rows={}",
                    count,
                    epg_collector::dropped_program_rows()
                );
                let now = Instant::now();
                pending_coverage_muxes.extend(muxes);
                if coverage_refresh_due(
                    *last_coverage_refresh,
                    now,
                    !pending_coverage_muxes.is_empty(),
                ) {
                    let pending: Vec<_> = pending_coverage_muxes.iter().copied().collect();
                    if let Err(e) = db.refresh_epg_coverage_for_muxes(&pending) {
                        warn!("[EpgWriter] failed to refresh coverage: {}", e);
                    } else {
                        pending_coverage_muxes.clear();
                        *last_coverage_refresh = Some(now);
                    }
                }
                // Fan out to `/mirakurun/api/events/stream` subscribers only
                // *after* the UPSERT actually succeeded — a subscriber must
                // never observe an event for a row that failed to persist.
                // `name.is_none()` rows are dropped here (not upstream in
                // `EpgCollector`): EPGStation discards any `program` event
                // whose `data.name` is `undefined`
                // (`EPGUpdateManageModel.ts:554`, see `mirakurun_events.rs`
                // module doc comment), so forwarding them would be pure
                // waste. `type` is always `"update"` — this project's UPSERT
                // does not distinguish "new row" from "existing row changed"
                // (see `mirakurun_events.rs` for the full rationale), and
                // EPGStation treats `create`/`update` identically anyway.
                // `broadcast::Sender::send` errors only when there are zero
                // subscribers (nobody has opened `/events/stream`); that is
                // the common case, not a failure, so the `Result` is
                // deliberately ignored.
                for record in &changed {
                    if record.name.is_some() {
                        let _ = self.events_tx.send(record.clone());
                    }
                }
            }
            Err(e) => error!(
                "[EpgWriter] failed to upsert {} program row(s): {}",
                count, e
            ),
        }

        if records.is_empty() {
            return;
        }
        *flush_count += 1;
        if flush_count.is_multiple_of(PRUNE_EVERY_N_FLUSHES) {
            let now = chrono::Utc::now().timestamp();
            match db.prune_old_programs(now) {
                Ok(n) if n > 0 => debug!("[EpgWriter] pruned {} stale program row(s)", n),
                Ok(_) => {}
                Err(e) => error!("[EpgWriter] failed to prune old programs: {}", e),
            }
            if let Err(e) = db.refresh_epg_coverage() {
                warn!("[EpgWriter] failed to refresh coverage after prune: {}", e);
            } else {
                *last_coverage_refresh = Some(Instant::now());
            }
        }
    }
}

fn coverage_refresh_due(last: Option<Instant>, now: Instant, has_upserts: bool) -> bool {
    has_upserts && last.is_none_or(|last| now.duration_since(last) >= COVERAGE_REFRESH_INTERVAL)
}

fn coverage_muxes(records: &[ProgramUpsert]) -> HashSet<(u16, u16)> {
    records
        .iter()
        .filter(|record| record.sid != 0 && record.tsid != 0)
        .map(|record| (record.nid, record.tsid))
        .collect()
}

#[cfg(test)]
mod coverage_tests {
    use super::*;

    #[test]
    fn coverage_refresh_is_throttled_and_requires_upserts() {
        let start = Instant::now();
        assert!(coverage_refresh_due(None, start, true));
        assert!(!coverage_refresh_due(
            Some(start),
            start + Duration::from_secs(59),
            true
        ));
        assert!(coverage_refresh_due(
            Some(start),
            start + Duration::from_secs(60),
            true
        ));
        assert!(!coverage_refresh_due(None, start, false));
    }

    #[test]
    fn coverage_muxes_from_separate_batches_accumulate_until_refresh() {
        fn record(nid: u16, sid: u16, tsid: u16) -> ProgramUpsert {
            ProgramUpsert {
                nid,
                sid,
                tsid,
                event_id: 1,
                start_at: 0,
                duration_secs: 0,
                free_ca_mode: false,
                name: None,
                description: None,
                extended: None,
                genre: None,
                genres: None,
                audios: None,
                video: None,
                updated_at: 1,
                source: crate::database::EpgSource::Schedule,
                basic_updated_at: None,
                extended_updated_at: None,
                shared_sid: None,
                shared_event_id: None,
            }
        }

        let mut pending = HashSet::new();
        pending.extend(coverage_muxes(&[record(1, 10, 100)]));
        pending.extend(coverage_muxes(&[record(2, 20, 200), record(3, 0, 300)]));
        assert_eq!(pending, HashSet::from([(1, 100), (2, 200)]));
        // Only a successful coverage refresh clears the accumulated work.
        pending.clear();
        assert!(pending.is_empty());
    }
}

/// 同じ番組・同じ系統(p/f / schedule)の行がフラッシュ前に重なったときの統合。
///
/// schedule は基本情報(番組名・概要・ジャンル = table 0x50 系)と拡張記述
/// (table 0x58 系)が**別の section** で届き、どちらも同じキーになる。新しい方で
/// 丸ごと置き換えると、10秒のフラッシュ窓に両方届いたとき片方が捨てられ、
/// 番組名の無い行や詳細の無い行が残る(同じ version の section は再送されても
/// collector が捨てるので、次に version が変わるまで埋まらない)。
/// DB の UPSERT と同じく、記述子の系統ごとに新しい方を採る。
fn merge_batched(existing: &mut ProgramUpsert, incoming: ProgramUpsert) {
    if let Some(audios) = incoming.audios.filter(|items| !items.is_empty()) {
        existing.audios = Some(audios);
    }
    if incoming.video.is_some() {
        existing.video = incoming.video;
    }
    if let (Some(shared_sid), Some(shared_event_id)) =
        (incoming.shared_sid, incoming.shared_event_id)
    {
        existing.shared_sid = Some(shared_sid);
        existing.shared_event_id = Some(shared_event_id);
    }
    if incoming.updated_at >= existing.updated_at {
        existing.start_at = incoming.start_at;
        existing.duration_secs = incoming.duration_secs;
        existing.free_ca_mode = incoming.free_ca_mode;
        existing.updated_at = incoming.updated_at;
    }
    if incoming.basic_updated_at.is_some() && incoming.basic_updated_at >= existing.basic_updated_at
    {
        // UPSERT と同じく、基本記述子の中で欠けている項目は既存値を残す。
        existing.name = incoming.name.or(existing.name.take());
        existing.description = incoming.description.or(existing.description.take());
        existing.genre = incoming.genre.or(existing.genre);
        if incoming.genres.is_some() {
            existing.genres = incoming.genres;
        }
        existing.basic_updated_at = incoming.basic_updated_at;
    }
    if incoming.extended_updated_at.is_some()
        && incoming.extended_updated_at >= existing.extended_updated_at
    {
        existing.extended = incoming.extended.or(existing.extended.take());
        existing.extended_updated_at = incoming.extended_updated_at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::EpgSource;

    fn row(updated_at: i64) -> ProgramUpsert {
        ProgramUpsert {
            nid: 1,
            sid: 2,
            tsid: 3,
            event_id: 4,
            start_at: 1000,
            duration_secs: 600,
            free_ca_mode: false,
            name: None,
            description: None,
            extended: None,
            genre: None,
            genres: None,
            audios: None,
            video: None,
            updated_at,
            source: EpgSource::Schedule,
            basic_updated_at: None,
            extended_updated_at: None,
            shared_sid: None,
            shared_event_id: None,
        }
    }

    #[test]
    fn schedule_basic_and_extended_in_one_batch_keep_both() {
        // table 0x50 (番組名) のあとに table 0x58 (拡張記述) が同じ窓で届く。
        let mut batched = ProgramUpsert {
            name: Some("番組".into()),
            description: Some("概要".into()),
            genre: Some(0x21),
            basic_updated_at: Some(10),
            ..row(10)
        };
        merge_batched(
            &mut batched,
            ProgramUpsert {
                extended: Some("出演者: A".into()),
                extended_updated_at: Some(11),
                ..row(11)
            },
        );
        assert_eq!(batched.name.as_deref(), Some("番組"));
        assert_eq!(batched.description.as_deref(), Some("概要"));
        assert_eq!(batched.genre, Some(0x21));
        assert_eq!(batched.extended.as_deref(), Some("出演者: A"));
        assert_eq!(batched.updated_at, 11);
        assert_eq!(batched.basic_updated_at, Some(10));
        assert_eq!(batched.extended_updated_at, Some(11));
    }

    #[test]
    fn batched_events_keep_audio_video_metadata_from_either_section() {
        let mut existing = row(10);
        let incoming = ProgramUpsert {
            audios: Some(vec![crate::ts_analyzer::EitAudioComponent {
                component_type: 3,
                component_tag: 1,
                is_main: true,
                sampling_rate: 48_000,
                langs: vec!["jpn".into()],
            }]),
            video: Some(crate::ts_analyzer::EitVideoComponent {
                video_type: Some("h.264".into()),
                resolution: Some("1080i".into()),
                stream_content: 5,
                component_type: 0xB1,
            }),
            ..row(11)
        };
        merge_batched(&mut existing, incoming);
        assert_eq!(existing.audios.as_ref().unwrap()[0].langs, ["jpn"]);
        assert_eq!(
            existing.video.as_ref().unwrap().resolution.as_deref(),
            Some("1080i")
        );
    }

    #[test]
    fn extended_then_basic_in_one_batch_keep_both() {
        let mut batched = ProgramUpsert {
            extended: Some("出演者: A".into()),
            extended_updated_at: Some(10),
            ..row(10)
        };
        merge_batched(
            &mut batched,
            ProgramUpsert {
                name: Some("番組".into()),
                basic_updated_at: Some(10),
                ..row(10)
            },
        );
        assert_eq!(batched.name.as_deref(), Some("番組"));
        assert_eq!(batched.extended.as_deref(), Some("出演者: A"));
    }

    #[test]
    fn older_row_does_not_replace_newer_timing_or_text() {
        let mut batched = ProgramUpsert {
            name: Some("新".into()),
            basic_updated_at: Some(20),
            start_at: 2000,
            ..row(20)
        };
        merge_batched(
            &mut batched,
            ProgramUpsert {
                name: Some("旧".into()),
                basic_updated_at: Some(10),
                ..row(10)
            },
        );
        assert_eq!(batched.name.as_deref(), Some("新"));
        assert_eq!(batched.start_at, 2000);
        assert_eq!(batched.updated_at, 20);
    }

    #[test]
    fn shared_reference_is_kept_when_metadata_arrives_in_a_later_section() {
        let mut batched = row(10);
        let mut incoming = row(11);
        incoming.shared_sid = Some(100);
        incoming.shared_event_id = Some(7);
        merge_batched(&mut batched, incoming);
        assert_eq!(batched.shared_sid, Some(100));
        assert_eq!(batched.shared_event_id, Some(7));
    }
}
