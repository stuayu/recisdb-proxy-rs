//! DB-backed EPG runtime configuration and effective-value resolution.
//!
//! This is the only configuration boundary used by the EPG scheduler/API.
//! `NULL` in preset/tuner rows means inheritance; it is never exposed as such
//! to the UI.

use crate::database::{Database, DatabaseError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const EPG_SCHEMA_SQL: &str = r#"
-- reserve_tuners, preemptible, and reserve_for_recording_override are legacy
-- columns. They remain for existing
-- databases, but are intentionally absent from the runtime/API model: tuner
-- capacity is governed by max_concurrent_scans and EPG claims always yield to
-- higher-priority recording/viewing requests.
CREATE TABLE IF NOT EXISTS epg_global_settings (
 id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL DEFAULT 1,
 auto_tuner_scan_enabled INTEGER NOT NULL DEFAULT 1,
 scheduler_interval_secs INTEGER NOT NULL DEFAULT 300, target_refresh_secs INTEGER NOT NULL DEFAULT 21600,
 max_stale_secs INTEGER NOT NULL DEFAULT 43200, min_future_coverage_hours INTEGER NOT NULL DEFAULT 24,
 target_future_coverage_hours INTEGER NOT NULL DEFAULT 168, startup_delay_secs INTEGER NOT NULL DEFAULT 30,
 startup_jitter_secs INTEGER NOT NULL DEFAULT 30, min_dwell_secs INTEGER NOT NULL DEFAULT 30,
 normal_dwell_secs INTEGER NOT NULL DEFAULT 180, max_dwell_secs INTEGER NOT NULL DEFAULT 600,
 idle_section_timeout_secs INTEGER NOT NULL DEFAULT 90, max_concurrent_scans INTEGER NOT NULL DEFAULT 1,
 reserve_tuners INTEGER NOT NULL DEFAULT 0, prefer_local INTEGER NOT NULL DEFAULT 1,
 allow_remote INTEGER NOT NULL DEFAULT 0, preemptible INTEGER NOT NULL DEFAULT 1,
 cpu_soft_limit_percent INTEGER NOT NULL DEFAULT 70, cpu_hard_limit_percent INTEGER NOT NULL DEFAULT 90,
 remote_prefer_metadata_execution INTEGER NOT NULL DEFAULT 1, remote_allow_ts_transport INTEGER NOT NULL DEFAULT 0,
 created_at INTEGER NOT NULL DEFAULT(strftime('%s','now')), updated_at INTEGER NOT NULL DEFAULT(strftime('%s','now'))
);
CREATE TABLE IF NOT EXISTS epg_scan_presets (
 id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, description TEXT NOT NULL DEFAULT '',
 is_system INTEGER NOT NULL DEFAULT 0, enabled INTEGER NOT NULL DEFAULT 1,
 auto_tuner_scan_enabled INTEGER,
 target_refresh_secs INTEGER, max_stale_secs INTEGER, min_future_coverage_hours INTEGER,
 target_future_coverage_hours INTEGER, min_dwell_secs INTEGER, normal_dwell_secs INTEGER,
 max_dwell_secs INTEGER, idle_section_timeout_secs INTEGER, reserve_tuners INTEGER,
 prefer_local INTEGER, allow_remote INTEGER, preemptible INTEGER, cpu_soft_limit_percent INTEGER,
 cpu_hard_limit_percent INTEGER, remote_prefer_metadata_execution INTEGER, remote_allow_ts_transport INTEGER,
 created_at INTEGER NOT NULL DEFAULT(strftime('%s','now')), updated_at INTEGER NOT NULL DEFAULT(strftime('%s','now'))
);
CREATE TABLE IF NOT EXISTS physical_tuner_epg_settings (
 physical_tuner_id INTEGER PRIMARY KEY, enabled_override INTEGER,
 auto_tuner_scan_enabled_override INTEGER, preset_id INTEGER,
 target_refresh_secs_override INTEGER, max_stale_secs_override INTEGER,
 min_dwell_secs_override INTEGER, normal_dwell_secs_override INTEGER, max_dwell_secs_override INTEGER,
 allow_remote_override INTEGER, prefer_local_override INTEGER, preemptible_override INTEGER,
 reserve_for_recording_override INTEGER, created_at INTEGER NOT NULL DEFAULT(strftime('%s','now')),
 updated_at INTEGER NOT NULL DEFAULT(strftime('%s','now')), FOREIGN KEY(preset_id) REFERENCES epg_scan_presets(id) ON DELETE SET NULL
);
CREATE TABLE IF NOT EXISTS epg_scan_states (
 network_id INTEGER NOT NULL, tsid INTEGER NOT NULL,
 last_scan_started_at INTEGER, last_scan_completed_at INTEGER,
 last_eit_received_at INTEGER, coverage_until INTEGER, next_eligible_at INTEGER, last_tuner_id INTEGER,
 last_node_id TEXT, failure_count INTEGER NOT NULL DEFAULT 0, last_failure_reason TEXT,
 PRIMARY KEY(network_id, tsid)
);
CREATE TABLE IF NOT EXISTS epg_scan_history (
 id INTEGER PRIMARY KEY AUTOINCREMENT, started_at INTEGER NOT NULL, finished_at INTEGER,
 status TEXT NOT NULL, reason TEXT, physical_tuner_id INTEGER, node_id TEXT, network_id INTEGER, tsid INTEGER,
 coverage_before INTEGER, coverage_after INTEGER, error TEXT
);
CREATE TABLE IF NOT EXISTS epg_scan_retention (id INTEGER PRIMARY KEY CHECK(id=1), max_rows INTEGER NOT NULL DEFAULT 1000,
 max_age_days INTEGER NOT NULL DEFAULT 30);
CREATE INDEX IF NOT EXISTS idx_epg_scan_history_started_at ON epg_scan_history(started_at);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgGlobalSettings {
    pub enabled: bool,
    #[serde(rename = "autoTunerScanEnabled", alias = "auto_tuner_scan_enabled")]
    pub auto_tuner_scan_enabled: bool,
    pub scheduler_interval_secs: i64,
    pub target_refresh_secs: i64,
    pub max_stale_secs: i64,
    pub min_future_coverage_hours: i64,
    pub target_future_coverage_hours: i64,
    pub startup_delay_secs: i64,
    pub startup_jitter_secs: i64,
    pub min_dwell_secs: i64,
    pub normal_dwell_secs: i64,
    pub max_dwell_secs: i64,
    pub idle_section_timeout_secs: i64,
    pub max_concurrent_scans: i64,
    pub prefer_local: bool,
    pub allow_remote: bool,
    pub cpu_soft_limit_percent: i64,
    pub cpu_hard_limit_percent: i64,
    pub remote_prefer_metadata_execution: bool,
    pub remote_allow_ts_transport: bool,
    pub selected_preset_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgPreset {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub is_system: bool,
    pub enabled: bool,
    #[serde(rename = "autoTunerScanEnabled", alias = "auto_tuner_scan_enabled")]
    pub auto_tuner_scan_enabled: Option<bool>,
    pub target_refresh_secs: Option<i64>,
    pub max_stale_secs: Option<i64>,
    pub min_future_coverage_hours: Option<i64>,
    pub target_future_coverage_hours: Option<i64>,
    pub min_dwell_secs: Option<i64>,
    pub normal_dwell_secs: Option<i64>,
    pub max_dwell_secs: Option<i64>,
    pub idle_section_timeout_secs: Option<i64>,
    pub prefer_local: Option<bool>,
    pub allow_remote: Option<bool>,
    pub cpu_soft_limit_percent: Option<i64>,
    pub cpu_hard_limit_percent: Option<i64>,
    pub remote_prefer_metadata_execution: Option<bool>,
    pub remote_allow_ts_transport: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PhysicalTunerEpgSettings {
    pub physical_tuner_id: i64,
    pub enabled_override: Option<bool>,
    #[serde(
        rename = "autoTunerScanEnabledOverride",
        alias = "auto_tuner_scan_enabled_override"
    )]
    pub auto_tuner_scan_enabled_override: Option<bool>,
    pub preset_id: Option<i64>,
    pub target_refresh_secs_override: Option<i64>,
    pub max_stale_secs_override: Option<i64>,
    pub min_dwell_secs_override: Option<i64>,
    pub normal_dwell_secs_override: Option<i64>,
    pub max_dwell_secs_override: Option<i64>,
    pub allow_remote_override: Option<bool>,
    pub prefer_local_override: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpgScanState {
    pub network_id: u16,
    pub tsid: u16,
    pub last_scan_started_at: Option<i64>,
    pub last_scan_completed_at: Option<i64>,
    pub last_eit_received_at: Option<i64>,
    pub coverage_until: Option<i64>,
    pub section_coverage_until: Option<i64>,
    pub services_total: Option<i64>,
    pub services_complete: Option<i64>,
    pub last_complete_at: Option<i64>,
    pub last_scan_status: Option<String>,
    pub next_eligible_at: Option<i64>,
    pub last_tuner_id: Option<i64>,
    pub last_node_id: Option<String>,
    pub failure_count: i64,
    pub last_failure_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EpgReasonCode {
    Scheduled,
    NoTunerAvailable,
    CpuSoftLimit,
    CpuHardLimit,
    /// Reserved until `acquire` exposes the incumbent stream class.
    PreemptedByRecord,
    /// Reserved until `acquire` exposes the incumbent stream class.
    PreemptedByView,
    Backoff,
    AutoTunerScanDisabled,
    Disabled,
    NotDue,
    ScanFailed,
    NoCompatibleTuner,
    MuxLeaseUnavailable,
    RemoteMetadataFailed,
    RemoteTsFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EpgReason {
    pub code: EpgReasonCode,
    pub details: Value,
}

pub fn epg_reason(code: EpgReasonCode, details: Value) -> String {
    serde_json::to_string(&EpgReason { code, details }).unwrap_or_else(|_| "{}".to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectiveEpgScanConfig {
    pub effective: EpgGlobalSettings,
    #[serde(rename = "autoTunerScanEnabled")]
    pub auto_tuner_scan_enabled: bool,
    pub source: serde_json::Value,
}

fn b(v: bool) -> i64 {
    i64::from(v)
}
fn valid(c: &EpgGlobalSettings) -> bool {
    c.min_dwell_secs <= c.normal_dwell_secs
        && c.normal_dwell_secs <= c.max_dwell_secs
        && c.cpu_soft_limit_percent < c.cpu_hard_limit_percent
        && c.min_future_coverage_hours <= c.target_future_coverage_hours
}

pub(crate) fn seed_defaults(c: &Connection) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO epg_global_settings(id) VALUES(1)",
        [],
    )?;
    c.execute("INSERT OR IGNORE INTO epg_scan_retention(id) VALUES(1)", [])?;
    for (name, desc) in [
        ("標準", "録画・視聴を優先しながら自動更新"),
        ("EPG優先", "番組表の鮮度を優先"),
        ("低負荷", "システムが空いている時だけ更新"),
        ("地デジ向け", "地デジの物理TSを優先"),
        ("BS/CS向け", "衛星放送のOther-TS EITを活用"),
        ("4K低負荷", "4Kの変換負荷を抑制"),
        ("リモート環境向け", "リモート実行を優先"),
    ] {
        c.execute(
            "INSERT OR IGNORE INTO epg_scan_presets(name,description,is_system) VALUES(?1,?2,1)",
            params![name, desc],
        )?;
    }
    Ok(())
}

impl Database {
    /// Persist a scheduler decision. State is always current; history is
    /// edge-triggered so a five-second evaluation loop cannot create rows.
    pub fn record_epg_deferred(
        &self,
        network_id: u16,
        tsid: u16,
        reason: &str,
        record_history: bool,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let previous: Option<String> = self
            .connection()
            .query_row(
                "SELECT last_failure_reason FROM epg_scan_states WHERE network_id=? AND tsid=?",
                params![network_id, tsid],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        self.connection().execute(
            "INSERT INTO epg_scan_states(network_id,tsid,last_failure_reason) VALUES(?1,?2,?3) ON CONFLICT(network_id,tsid) DO UPDATE SET last_failure_reason=?3",
            params![network_id, tsid, reason],
        )?;
        if record_history && previous.as_deref() != Some(reason) {
            self.connection().execute(
                "INSERT INTO epg_scan_history(started_at,finished_at,status,reason,network_id,tsid) VALUES(?1,?1,'deferred',?2,?3,?4)",
                params![now, reason, network_id, tsid],
            )?;
        }
        Ok(())
    }

    pub fn epg_scan_started(
        &self,
        tuner_id: i64,
        network_id: u16,
        tsid: u16,
        reason: &str,
    ) -> Result<i64> {
        let now = chrono::Utc::now().timestamp();
        self.connection().execute("INSERT INTO epg_scan_states(network_id,tsid,last_scan_started_at,last_tuner_id,last_failure_reason) VALUES(?1,?2,?3,?4,NULL) ON CONFLICT(network_id,tsid) DO UPDATE SET last_scan_started_at=?3,last_tuner_id=?4,last_failure_reason=NULL", params![network_id,tsid,now,tuner_id])?;
        self.connection().execute("INSERT INTO epg_scan_history(started_at,status,reason,physical_tuner_id,network_id,tsid) VALUES(?1,'running',?2,?3,?4,?5)", params![now,reason,tuner_id,network_id,tsid])?;
        Ok(self.connection().last_insert_rowid())
    }
    pub fn epg_scan_finished(
        &self,
        history_id: i64,
        status: &str,
        network_id: u16,
        tsid: u16,
        error: Option<&str>,
        target_refresh_secs: i64,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.connection().execute(
            "UPDATE epg_scan_history SET finished_at=?1,status=?2,reason=COALESCE(?3,reason),error=?3 WHERE id=?4",
            params![now, status, error, history_id],
        )?;
        let previous_failure_count: i64 = self
            .connection()
            .query_row(
                "SELECT failure_count FROM epg_scan_states
                 WHERE network_id=?1 AND tsid=?2",
                params![network_id, tsid],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let (failure_count, next_eligible_at): (i64, i64) = match status {
            // Complete も Partial と同じ間隔を空ける。dwell 側の完了判定は tracker が
            // 見たサービスだけを母数にするので、channels 側の母数で未完了のままだと
            // stale 判定が立ち続け、間隔なしでは同じ mux を連続で取り直してしまう。
            "completed" => (0, now + target_refresh_secs.max(0).min(1800)),
            "partial" => (
                previous_failure_count,
                now + target_refresh_secs.max(0).min(1800),
            ),
            // CPU 上限や視聴・録画の割り込みで打ち切られたのは mux の落ち度ではない。
            // 失敗に数えると、負荷の高いホストでは全 mux が指数 backoff で最大1時間
            // ずつ遠ざかり、空いた時間帯にも取りに行かなくなる。短く空けて再試行する。
            "cpu_aborted" | "preempted" => (previous_failure_count, now + 60),
            _ => {
                let failure_count = previous_failure_count.saturating_add(1);
                let shift = failure_count.saturating_sub(1).min(6) as u32;
                (
                    failure_count,
                    now + (60_i64.saturating_mul(1_i64 << shift)).min(3600),
                )
            }
        };
        self.connection().execute(
            "UPDATE epg_scan_states
             SET last_scan_completed_at=?1,
                 failure_count=?2,
                 last_failure_reason=?3,
                 next_eligible_at=?4
             WHERE network_id=?5 AND tsid=?6",
            params![
                now,
                failure_count,
                error,
                next_eligible_at,
                network_id,
                tsid,
            ],
        )?;
        self.connection().execute("DELETE FROM epg_scan_history WHERE id NOT IN (SELECT id FROM epg_scan_history ORDER BY started_at DESC LIMIT (SELECT max_rows FROM epg_scan_retention WHERE id=1)) OR started_at < ?1-(SELECT max_age_days FROM epg_scan_retention WHERE id=1)*86400",[now])?;
        Ok(())
    }
    pub fn epg_last_event_time(&self) -> Result<Option<i64>> {
        Ok(self
            .connection()
            .query_row("SELECT MAX(updated_at) FROM programs", [], |r| r.get(0))?)
    }

    /// Reconcile state with rows actually retained in `programs`.
    ///
    /// This is a programs-derived auxiliary metric, not an EPG acquisition
    /// completion signal. Completion is determined by
    /// `refresh_epg_section_coverage` and `epg_scan_states.section_coverage_until`.
    /// Called after writer flushes, never from the reader loop.
    pub fn refresh_epg_coverage(&self) -> Result<Option<i64>> {
        let tx = self.connection().unchecked_transaction()?;
        let coverage: Option<i64> = tx.query_row(
            "SELECT MAX(start_at + duration_secs) FROM programs",
            [],
            |r| r.get(0),
        )?;
        let configured: Vec<(i64, i64)> = tx
            .prepare(
                "SELECT DISTINCT nid,tsid FROM channels
                 -- Keep this in sync with
                 -- recisdb_protocol::broadcast_region::is_real_broadcast_service:
                 -- sid != 0 AND tsid != 0.
                 WHERE sid != 0 AND tsid != 0",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (nid, tsid) in configured {
            tx.execute(
                "INSERT INTO epg_scan_states(network_id,tsid) VALUES(?1,?2) ON CONFLICT(network_id,tsid) DO NOTHING",
                params![nid, tsid],
            )?;
        }
        let grouped: Vec<_> = tx.prepare("SELECT nid,tsid,MAX(start_at + duration_secs),MAX(updated_at) FROM programs WHERE sid != 0 AND tsid != 0 GROUP BY nid,tsid")?.query_map([], |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?, r.get::<_,Option<i64>>(2)?, r.get::<_,Option<i64>>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for (nid, tsid, until, updated) in grouped {
            tx.execute("INSERT INTO epg_scan_states(network_id,tsid,coverage_until,last_eit_received_at) VALUES(?1,?2,?3,?4) ON CONFLICT(network_id,tsid) DO UPDATE SET coverage_until=?3,last_eit_received_at=CASE WHEN ?4 IS NULL THEN epg_scan_states.last_eit_received_at ELSE MAX(COALESCE(epg_scan_states.last_eit_received_at,0),?4) END", params![nid,tsid,until,updated])?;
        }
        // `coverage_until` is derived only from retained program rows, while
        // `last_eit_received_at` tracks section freshness (including valid
        // empty schedule sections) and must survive an empty programs table.
        tx.execute("UPDATE epg_scan_states SET coverage_until=NULL WHERE NOT EXISTS (SELECT 1 FROM programs p WHERE p.nid=epg_scan_states.network_id AND p.tsid=epg_scan_states.tsid)", [])?;
        tx.commit()?;
        Ok(coverage)
    }

    /// Refresh the auxiliary program coverage for only the multiplexes whose
    /// program rows were touched by the latest EPG batch.
    pub fn refresh_epg_coverage_for_muxes(&self, muxes: &[(u16, u16)]) -> Result<()> {
        if muxes.is_empty() {
            return Ok(());
        }
        let tx = self.connection().unchecked_transaction()?;
        {
            let mut state = tx.prepare_cached(
                "INSERT INTO epg_scan_states(network_id,tsid) VALUES(?1,?2)
             ON CONFLICT(network_id,tsid) DO NOTHING",
            )?;
            let mut coverage = tx.prepare_cached(
                "SELECT MAX(start_at + duration_secs), MAX(updated_at)
             FROM programs WHERE nid=?1 AND tsid=?2 AND sid != 0",
            )?;
            let mut update = tx.prepare_cached(
                "UPDATE epg_scan_states SET coverage_until=?3,
             last_eit_received_at=CASE WHEN ?4 IS NULL THEN last_eit_received_at
               ELSE MAX(COALESCE(last_eit_received_at,0),?4) END
             WHERE network_id=?1 AND tsid=?2",
            )?;
            for &(nid, tsid) in muxes {
                state.execute(params![nid, tsid])?;
                let (until, updated): (Option<i64>, Option<i64>) =
                    coverage.query_row(params![nid, tsid], |r| Ok((r.get(0)?, r.get(1)?)))?;
                update.execute(params![nid, tsid, until, updated])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn get_epg_scan_states(&self) -> Result<Vec<EpgScanState>> {
        let mut stmt = self.connection().prepare("SELECT network_id,tsid,last_scan_started_at,last_scan_completed_at,last_eit_received_at,coverage_until,section_coverage_until,services_total,services_complete,last_complete_at,last_scan_status,next_eligible_at,last_tuner_id,last_node_id,failure_count,last_failure_reason FROM epg_scan_states ORDER BY network_id,tsid")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(EpgScanState {
                    network_id: r.get::<_, i64>(0)? as u16,
                    tsid: r.get::<_, i64>(1)? as u16,
                    last_scan_started_at: r.get(2)?,
                    last_scan_completed_at: r.get(3)?,
                    last_eit_received_at: r.get(4)?,
                    coverage_until: r.get(5)?,
                    section_coverage_until: r.get(6)?,
                    services_total: r.get(7)?,
                    services_complete: r.get(8)?,
                    last_complete_at: r.get(9)?,
                    last_scan_status: r.get(10)?,
                    next_eligible_at: r.get(11)?,
                    last_tuner_id: r.get(12)?,
                    last_node_id: r.get(13)?,
                    failure_count: r.get(14)?,
                    last_failure_reason: r.get(15)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
    pub fn get_epg_global_settings(&self) -> Result<EpgGlobalSettings> {
        self.connection().query_row("SELECT enabled,auto_tuner_scan_enabled,scheduler_interval_secs,target_refresh_secs,max_stale_secs,min_future_coverage_hours,target_future_coverage_hours,startup_delay_secs,startup_jitter_secs,min_dwell_secs,normal_dwell_secs,max_dwell_secs,idle_section_timeout_secs,max_concurrent_scans,prefer_local,allow_remote,cpu_soft_limit_percent,cpu_hard_limit_percent,remote_prefer_metadata_execution,remote_allow_ts_transport,selected_preset_id FROM epg_global_settings WHERE id=1",[],|r|Ok(EpgGlobalSettings{enabled:r.get::<_,i64>(0)?!=0,auto_tuner_scan_enabled:r.get::<_,i64>(1)?!=0,scheduler_interval_secs:r.get(2)?,target_refresh_secs:r.get(3)?,max_stale_secs:r.get(4)?,min_future_coverage_hours:r.get(5)?,target_future_coverage_hours:r.get(6)?,startup_delay_secs:r.get(7)?,startup_jitter_secs:r.get(8)?,min_dwell_secs:r.get(9)?,normal_dwell_secs:r.get(10)?,max_dwell_secs:r.get(11)?,idle_section_timeout_secs:r.get(12)?,max_concurrent_scans:r.get(13)?,prefer_local:r.get::<_,i64>(14)?!=0,allow_remote:r.get::<_,i64>(15)?!=0,cpu_soft_limit_percent:r.get(16)?,cpu_hard_limit_percent:r.get(17)?,remote_prefer_metadata_execution:r.get::<_,i64>(18)?!=0,remote_allow_ts_transport:r.get::<_,i64>(19)?!=0,selected_preset_id:r.get(20)?})).map_err(Into::into)
    }
    pub fn update_epg_global_settings(&self, c: &EpgGlobalSettings) -> Result<()> {
        if !valid(c) {
            return Err(DatabaseError::MigrationFailed(
                "invalid EPG settings ordering or CPU limits".into(),
            ));
        }
        self.connection().execute("UPDATE epg_global_settings SET enabled=?1,auto_tuner_scan_enabled=?2,scheduler_interval_secs=?3,target_refresh_secs=?4,max_stale_secs=?5,min_future_coverage_hours=?6,target_future_coverage_hours=?7,startup_delay_secs=?8,startup_jitter_secs=?9,min_dwell_secs=?10,normal_dwell_secs=?11,max_dwell_secs=?12,idle_section_timeout_secs=?13,max_concurrent_scans=?14,prefer_local=?15,allow_remote=?16,cpu_soft_limit_percent=?17,cpu_hard_limit_percent=?18,remote_prefer_metadata_execution=?19,remote_allow_ts_transport=?20,selected_preset_id=?21,updated_at=strftime('%s','now') WHERE id=1",params![b(c.enabled),b(c.auto_tuner_scan_enabled),c.scheduler_interval_secs,c.target_refresh_secs,c.max_stale_secs,c.min_future_coverage_hours,c.target_future_coverage_hours,c.startup_delay_secs,c.startup_jitter_secs,c.min_dwell_secs,c.normal_dwell_secs,c.max_dwell_secs,c.idle_section_timeout_secs,c.max_concurrent_scans,b(c.prefer_local),b(c.allow_remote),c.cpu_soft_limit_percent,c.cpu_hard_limit_percent,b(c.remote_prefer_metadata_execution),b(c.remote_allow_ts_transport),c.selected_preset_id])?;
        Ok(())
    }
    pub fn list_epg_presets(&self) -> Result<Vec<EpgPreset>> {
        let mut s=self.connection().prepare("SELECT id,name,description,is_system,enabled,auto_tuner_scan_enabled,target_refresh_secs,max_stale_secs,min_future_coverage_hours,target_future_coverage_hours,min_dwell_secs,normal_dwell_secs,max_dwell_secs,idle_section_timeout_secs,prefer_local,allow_remote,cpu_soft_limit_percent,cpu_hard_limit_percent,remote_prefer_metadata_execution,remote_allow_ts_transport FROM epg_scan_presets ORDER BY is_system DESC,id")?;
        let rows = s
            .query_map([], |r| {
                Ok(EpgPreset {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    description: r.get(2)?,
                    is_system: r.get::<_, i64>(3)? != 0,
                    enabled: r.get::<_, i64>(4)? != 0,
                    auto_tuner_scan_enabled: r.get::<_, Option<i64>>(5)?.map(|v| v != 0),
                    target_refresh_secs: r.get(6)?,
                    max_stale_secs: r.get(7)?,
                    min_future_coverage_hours: r.get(8)?,
                    target_future_coverage_hours: r.get(9)?,
                    min_dwell_secs: r.get(10)?,
                    normal_dwell_secs: r.get(11)?,
                    max_dwell_secs: r.get(12)?,
                    idle_section_timeout_secs: r.get(13)?,
                    prefer_local: r.get::<_, Option<i64>>(14)?.map(|v| v != 0),
                    allow_remote: r.get::<_, Option<i64>>(15)?.map(|v| v != 0),
                    cpu_soft_limit_percent: r.get(16)?,
                    cpu_hard_limit_percent: r.get(17)?,
                    remote_prefer_metadata_execution: r.get::<_, Option<i64>>(18)?.map(|v| v != 0),
                    remote_allow_ts_transport: r.get::<_, Option<i64>>(19)?.map(|v| v != 0),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
    pub fn get_physical_tuner_epg_settings(&self, id: i64) -> Result<PhysicalTunerEpgSettings> {
        Ok(self.connection().query_row("SELECT enabled_override,auto_tuner_scan_enabled_override,preset_id,target_refresh_secs_override,max_stale_secs_override,min_dwell_secs_override,normal_dwell_secs_override,max_dwell_secs_override,allow_remote_override,prefer_local_override FROM physical_tuner_epg_settings WHERE physical_tuner_id=?", [id], |r| Ok(PhysicalTunerEpgSettings { physical_tuner_id:id, enabled_override:r.get::<_,Option<i64>>(0)?.map(|v|v!=0), auto_tuner_scan_enabled_override:r.get::<_,Option<i64>>(1)?.map(|v|v!=0), preset_id:r.get(2)?, target_refresh_secs_override:r.get(3)?, max_stale_secs_override:r.get(4)?, min_dwell_secs_override:r.get(5)?, normal_dwell_secs_override:r.get(6)?, max_dwell_secs_override:r.get(7)?, allow_remote_override:r.get::<_,Option<i64>>(8)?.map(|v|v!=0), prefer_local_override:r.get::<_,Option<i64>>(9)?.map(|v|v!=0) })).optional()?.unwrap_or(PhysicalTunerEpgSettings { physical_tuner_id:id, ..Default::default() }))
    }
    pub fn update_physical_tuner_epg_settings(&self, c: &PhysicalTunerEpgSettings) -> Result<()> {
        self.connection().execute("INSERT INTO physical_tuner_epg_settings(physical_tuner_id,enabled_override,auto_tuner_scan_enabled_override,preset_id,target_refresh_secs_override,max_stale_secs_override,min_dwell_secs_override,normal_dwell_secs_override,max_dwell_secs_override,allow_remote_override,prefer_local_override,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,strftime('%s','now')) ON CONFLICT(physical_tuner_id) DO UPDATE SET enabled_override=?2,auto_tuner_scan_enabled_override=?3,preset_id=?4,target_refresh_secs_override=?5,max_stale_secs_override=?6,min_dwell_secs_override=?7,normal_dwell_secs_override=?8,max_dwell_secs_override=?9,allow_remote_override=?10,prefer_local_override=?11,updated_at=strftime('%s','now')", params![c.physical_tuner_id,c.enabled_override.map(b),c.auto_tuner_scan_enabled_override.map(b),c.preset_id,c.target_refresh_secs_override,c.max_stale_secs_override,c.min_dwell_secs_override,c.normal_dwell_secs_override,c.max_dwell_secs_override,c.allow_remote_override.map(b),c.prefer_local_override.map(b)])?;
        Ok(())
    }
    pub fn get_epg_effective(&self, tuner_id: Option<i64>) -> Result<EffectiveEpgScanConfig> {
        let g = self.get_epg_global_settings()?;
        let physical = tuner_id.and_then(|id| self.get_physical_tuner_epg_settings(id).ok());
        let p=tuner_id.and_then(|id|self.connection().query_row("SELECT preset_id FROM physical_tuner_epg_settings WHERE physical_tuner_id=?",[id],|r|r.get::<_,Option<i64>>(0)).optional().ok().flatten()).flatten().or(g.selected_preset_id);
        let preset = p.and_then(|id| {
            self.list_epg_presets()
                .ok()?
                .into_iter()
                .find(|x| x.id == id)
        });
        let mut e = g.clone();
        let mut src = serde_json::Map::new();
        macro_rules! pick {
            ($f:ident) => {
                if let Some(ref x) = preset {
                    if let Some(v) = x.$f {
                        e.$f = v;
                        src.insert(stringify!($f).into(), serde_json::json!("preset"));
                    } else {
                        src.insert(stringify!($f).into(), serde_json::json!("global"));
                    }
                } else {
                    src.insert(stringify!($f).into(), serde_json::json!("global"));
                }
            };
        }
        if let Some(ref x) = preset {
            e.enabled = x.enabled;
            src.insert("enabled".into(), serde_json::json!("preset"));
        } else {
            src.insert("enabled".into(), serde_json::json!("global"));
        }
        pick!(target_refresh_secs);
        pick!(max_stale_secs);
        pick!(min_future_coverage_hours);
        pick!(target_future_coverage_hours);
        pick!(min_dwell_secs);
        pick!(normal_dwell_secs);
        pick!(max_dwell_secs);
        pick!(idle_section_timeout_secs);
        pick!(cpu_soft_limit_percent);
        pick!(cpu_hard_limit_percent);
        if let Some(ref x) = preset {
            if let Some(v) = x.auto_tuner_scan_enabled {
                e.auto_tuner_scan_enabled = v;
                src.insert(
                    "auto_tuner_scan_enabled".into(),
                    serde_json::json!("preset"),
                );
            } else {
                src.insert(
                    "auto_tuner_scan_enabled".into(),
                    serde_json::json!("global"),
                );
            }
        } else {
            src.insert(
                "auto_tuner_scan_enabled".into(),
                serde_json::json!("global"),
            );
        }
        if let Some(ref x) = physical {
            if let Some(v) = x.enabled_override {
                e.enabled = v;
                src.insert("enabled".into(), serde_json::json!("tunerOverride"));
            }
            if let Some(v) = x.auto_tuner_scan_enabled_override {
                e.auto_tuner_scan_enabled = v;
                src.insert(
                    "auto_tuner_scan_enabled".into(),
                    serde_json::json!("tunerOverride"),
                );
            }
            if let Some(v) = x.target_refresh_secs_override {
                e.target_refresh_secs = v;
                src.insert(
                    "target_refresh_secs".into(),
                    serde_json::json!("tunerOverride"),
                );
            }
            if let Some(v) = x.max_stale_secs_override {
                e.max_stale_secs = v;
                src.insert("max_stale_secs".into(), serde_json::json!("tunerOverride"));
            }
            if let Some(v) = x.min_dwell_secs_override {
                e.min_dwell_secs = v;
                src.insert("min_dwell_secs".into(), serde_json::json!("tunerOverride"));
            }
            if let Some(v) = x.normal_dwell_secs_override {
                e.normal_dwell_secs = v;
                src.insert(
                    "normal_dwell_secs".into(),
                    serde_json::json!("tunerOverride"),
                );
            }
            if let Some(v) = x.max_dwell_secs_override {
                e.max_dwell_secs = v;
                src.insert("max_dwell_secs".into(), serde_json::json!("tunerOverride"));
            }
        }
        Ok(EffectiveEpgScanConfig {
            auto_tuner_scan_enabled: e.auto_tuner_scan_enabled,
            effective: e,
            source: serde_json::Value::Object(src),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::ProgramUpsert;

    #[test]
    fn epg_defaults_are_bootstrapped_in_db() {
        let db = Database::open_in_memory().unwrap();
        let global = db.get_epg_global_settings().unwrap();
        assert!(global.enabled);
        assert_eq!(global.target_refresh_secs, 21_600);
        assert_eq!(global.min_dwell_secs, 30);
        assert_eq!(global.normal_dwell_secs, 180);
        assert_eq!(global.max_dwell_secs, 600);
        assert_eq!(global.idle_section_timeout_secs, 90);
        assert_eq!(db.list_epg_presets().unwrap().len(), 7);
    }

    #[test]
    fn dwell_default_migration_updates_only_old_defaults_and_is_idempotent() {
        let db = Database::open_in_memory().unwrap();
        db.connection()
            .execute(
                "UPDATE epg_global_settings
                 SET normal_dwell_secs=90, max_dwell_secs=180,
                     idle_section_timeout_secs=20",
                [],
            )
            .unwrap();
        db.connection()
            .execute(
                "UPDATE epg_scan_presets
                 SET normal_dwell_secs=90, max_dwell_secs=180,
                     idle_section_timeout_secs=20
                 WHERE id=1",
                [],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO epg_scan_presets
                 (name, description, is_system, normal_dwell_secs,
                  max_dwell_secs, idle_section_timeout_secs)
                 VALUES ('custom-old', '', 0, 90, 180, 20)",
                [],
            )
            .unwrap();
        db.connection()
            .execute("UPDATE epg_global_settings SET normal_dwell_secs=123", [])
            .unwrap();
        db.connection()
            .execute_batch("PRAGMA user_version = 37")
            .unwrap();
        db.apply_migrations().unwrap();

        let global = db.get_epg_global_settings().unwrap();
        assert_eq!(global.normal_dwell_secs, 123);
        assert_eq!(global.max_dwell_secs, 600);
        assert_eq!(global.idle_section_timeout_secs, 90);
        let preset = db.list_epg_presets().unwrap().into_iter().next().unwrap();
        assert_eq!(preset.normal_dwell_secs, Some(180));
        assert_eq!(preset.max_dwell_secs, Some(600));
        assert_eq!(preset.idle_section_timeout_secs, Some(90));
        let custom = db
            .list_epg_presets()
            .unwrap()
            .into_iter()
            .find(|preset| preset.name == "custom-old")
            .unwrap();
        assert_eq!(custom.normal_dwell_secs, Some(90));
        assert_eq!(custom.max_dwell_secs, Some(180));
        assert_eq!(custom.idle_section_timeout_secs, Some(20));

        db.apply_migrations().unwrap();
        assert_eq!(db.get_epg_global_settings().unwrap().normal_dwell_secs, 123);
    }

    #[test]
    fn interrupted_scans_are_not_counted_as_failures() {
        let db = Database::open_in_memory().unwrap();
        for status in ["cpu_aborted", "preempted", "cpu_aborted"] {
            let history = db.epg_scan_started(1, 1, 2, "test").unwrap();
            db.epg_scan_finished(history, status, 1, 2, None, 7200)
                .unwrap();
        }
        let state = db
            .get_epg_scan_states()
            .unwrap()
            .into_iter()
            .find(|state| state.network_id == 1 && state.tsid == 2)
            .unwrap();
        assert_eq!(state.failure_count, 0);
        assert_eq!(
            state.next_eligible_at.unwrap() - state.last_scan_completed_at.unwrap(),
            60
        );
    }

    #[test]
    fn scan_finished_uses_partial_delay_and_exponential_failure_backoff() {
        let db = Database::open_in_memory().unwrap();
        let history = db.epg_scan_started(1, 1, 2, "test").unwrap();
        db.epg_scan_finished(history, "partial", 1, 2, None, 7200)
            .unwrap();
        let state = db
            .get_epg_scan_states()
            .unwrap()
            .into_iter()
            .find(|state| state.network_id == 1 && state.tsid == 2)
            .unwrap();
        assert_eq!(state.failure_count, 0);
        assert_eq!(
            state.next_eligible_at.unwrap() - state.last_scan_completed_at.unwrap(),
            1800
        );

        let history = db.epg_scan_started(1, 1, 2, "test").unwrap();
        db.epg_scan_finished(history, "failed", 1, 2, None, 7200)
            .unwrap();
        let state = db
            .get_epg_scan_states()
            .unwrap()
            .into_iter()
            .find(|state| state.network_id == 1 && state.tsid == 2)
            .unwrap();
        assert_eq!(state.failure_count, 1);
        assert_eq!(
            state.next_eligible_at.unwrap() - state.last_scan_completed_at.unwrap(),
            60
        );
    }

    /// Round-trips every global setting through UPDATE and SELECT. The two
    /// statements list their columns independently, so a params list that
    /// drops one value shifts every later binding — and the failure only
    /// surfaces when the dashboard actually saves. `max_concurrent_scans` was
    /// missing from the UPDATE bindings, leaving the statement one parameter
    /// short of its 22 placeholders; the existing tests never exercised the
    /// success path, so nothing caught it.
    #[test]
    fn epg_global_settings_round_trip_through_update() {
        let db = Database::open_in_memory().unwrap();
        let mut global = db.get_epg_global_settings().unwrap();

        // Values distinct from the seeded defaults, kept internally
        // consistent so `valid()` accepts them.
        global.enabled = false;
        global.auto_tuner_scan_enabled = !global.auto_tuner_scan_enabled;
        global.scheduler_interval_secs = 61;
        global.target_refresh_secs = 4_321;
        global.max_stale_secs = 9_876;
        global.min_future_coverage_hours = 11;
        global.target_future_coverage_hours = 77;
        global.startup_delay_secs = 13;
        global.startup_jitter_secs = 17;
        global.min_dwell_secs = 19;
        global.normal_dwell_secs = 23;
        global.max_dwell_secs = 29;
        global.idle_section_timeout_secs = 31;
        global.max_concurrent_scans = 3;
        global.prefer_local = !global.prefer_local;
        global.allow_remote = !global.allow_remote;
        global.cpu_soft_limit_percent = 41;
        global.cpu_hard_limit_percent = 83;
        global.remote_prefer_metadata_execution = !global.remote_prefer_metadata_execution;
        global.remote_allow_ts_transport = !global.remote_allow_ts_transport;

        db.update_epg_global_settings(&global).unwrap();
        let stored = db.get_epg_global_settings().unwrap();

        assert_eq!(stored.enabled, global.enabled);
        assert_eq!(
            stored.auto_tuner_scan_enabled,
            global.auto_tuner_scan_enabled
        );
        assert_eq!(
            stored.scheduler_interval_secs,
            global.scheduler_interval_secs
        );
        assert_eq!(stored.target_refresh_secs, global.target_refresh_secs);
        assert_eq!(stored.max_stale_secs, global.max_stale_secs);
        assert_eq!(
            stored.min_future_coverage_hours,
            global.min_future_coverage_hours
        );
        assert_eq!(
            stored.target_future_coverage_hours,
            global.target_future_coverage_hours
        );
        assert_eq!(stored.startup_delay_secs, global.startup_delay_secs);
        assert_eq!(stored.startup_jitter_secs, global.startup_jitter_secs);
        assert_eq!(stored.min_dwell_secs, global.min_dwell_secs);
        assert_eq!(stored.normal_dwell_secs, global.normal_dwell_secs);
        assert_eq!(stored.max_dwell_secs, global.max_dwell_secs);
        assert_eq!(
            stored.idle_section_timeout_secs,
            global.idle_section_timeout_secs
        );
        assert_eq!(stored.max_concurrent_scans, global.max_concurrent_scans);
        assert_eq!(stored.prefer_local, global.prefer_local);
        assert_eq!(stored.allow_remote, global.allow_remote);
        assert_eq!(stored.cpu_soft_limit_percent, global.cpu_soft_limit_percent);
        assert_eq!(stored.cpu_hard_limit_percent, global.cpu_hard_limit_percent);
        assert_eq!(
            stored.remote_prefer_metadata_execution,
            global.remote_prefer_metadata_execution
        );
        assert_eq!(
            stored.remote_allow_ts_transport,
            global.remote_allow_ts_transport
        );
    }

    #[test]
    fn epg_validation_rejects_inconsistent_limits() {
        let db = Database::open_in_memory().unwrap();
        let mut global = db.get_epg_global_settings().unwrap();
        global.normal_dwell_secs = 10;
        assert!(db.update_epg_global_settings(&global).is_err());
    }

    #[test]
    fn auto_tuner_scan_effective_resolution_uses_global_preset_and_override() {
        let db = Database::open_in_memory().unwrap();
        let mut global = db.get_epg_global_settings().unwrap();
        global.enabled = false;
        global.auto_tuner_scan_enabled = true;
        global.target_refresh_secs = 111;
        global.min_future_coverage_hours = 11;
        global.target_future_coverage_hours = 77;
        let preset_id = db
            .list_epg_presets()
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .id;
        global.selected_preset_id = Some(preset_id);
        db.update_epg_global_settings(&global).unwrap();
        db.connection()
            .execute(
                "UPDATE epg_scan_presets SET enabled=1,auto_tuner_scan_enabled=0,target_refresh_secs=222,min_future_coverage_hours=22,target_future_coverage_hours=88 WHERE id=?",
                [preset_id],
            )
            .unwrap();

        let inherited = db.get_epg_effective(None).unwrap();
        assert!(inherited.effective.enabled);
        assert!(!inherited.auto_tuner_scan_enabled);
        assert!(!inherited.effective.auto_tuner_scan_enabled);
        assert_eq!(inherited.effective.target_refresh_secs, 222);
        assert_eq!(inherited.effective.min_future_coverage_hours, 22);
        assert_eq!(inherited.effective.target_future_coverage_hours, 88);
        assert_eq!(inherited.source["enabled"], "preset");

        db.update_physical_tuner_epg_settings(&PhysicalTunerEpgSettings {
            physical_tuner_id: 42,
            enabled_override: Some(false),
            auto_tuner_scan_enabled_override: Some(true),
            ..Default::default()
        })
        .unwrap();
        let overridden = db.get_epg_effective(Some(42)).unwrap();
        assert!(overridden.auto_tuner_scan_enabled);
        assert!(overridden.effective.auto_tuner_scan_enabled);
        assert!(!overridden.effective.enabled);
        assert_eq!(overridden.source["enabled"], "tunerOverride");
    }

    #[test]
    fn physical_tuner_epg_settings_round_trip_excludes_legacy_recording_reservation() {
        let db = Database::open_in_memory().unwrap();
        let settings = PhysicalTunerEpgSettings {
            physical_tuner_id: 42,
            enabled_override: Some(false),
            auto_tuner_scan_enabled_override: Some(true),
            preset_id: Some(1),
            target_refresh_secs_override: Some(123),
            max_stale_secs_override: Some(456),
            min_dwell_secs_override: Some(7),
            normal_dwell_secs_override: Some(8),
            max_dwell_secs_override: Some(9),
            allow_remote_override: Some(true),
            prefer_local_override: Some(false),
        };

        db.update_physical_tuner_epg_settings(&settings).unwrap();
        assert_eq!(
            db.get_physical_tuner_epg_settings(42)
                .unwrap()
                .physical_tuner_id,
            settings.physical_tuner_id
        );
        assert_eq!(
            db.get_physical_tuner_epg_settings(42)
                .unwrap()
                .enabled_override,
            settings.enabled_override
        );
        assert_eq!(
            db.get_physical_tuner_epg_settings(42)
                .unwrap()
                .target_refresh_secs_override,
            settings.target_refresh_secs_override
        );
        assert_eq!(
            db.connection()
                .query_row(
                    "SELECT reserve_for_recording_override FROM physical_tuner_epg_settings WHERE physical_tuner_id=42",
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn coverage_is_reconciled_from_program_rows() {
        let mut db = Database::open_in_memory().unwrap();
        db.upsert_programs(&[ProgramUpsert {
            nid: 1,
            sid: 2,
            tsid: 3,
            event_id: 4,
            start_at: 10_000,
            duration_secs: 600,
            free_ca_mode: false,
            name: Some("test".into()),
            description: None,
            extended: None,
            genre: None,
            genres: None,
            audios: None,
            video: None,
            updated_at: 9_000,
            source: crate::database::EpgSource::PresentFollowing,
            basic_updated_at: Some(9_000),
            extended_updated_at: None,
            shared_sid: None,
            shared_event_id: None,
        }])
        .unwrap();
        assert_eq!(db.refresh_epg_coverage().unwrap(), Some(10_600));
        assert_eq!(
            db.connection()
                .query_row(
                    "SELECT coverage_until FROM epg_scan_states WHERE network_id=1 AND tsid=3",
                    [],
                    |r| { r.get::<_, Option<i64>>(0) }
                )
                .unwrap(),
            Some(10_600)
        );
    }

    #[test]
    fn program_refresh_without_rows_preserves_section_freshness() {
        let db = Database::open_in_memory().unwrap();
        let driver_id = db
            .connection()
            .execute("INSERT INTO bon_drivers (dll_path) VALUES ('test')", [])
            .map(|_| db.connection().last_insert_rowid())
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO channels (bon_driver_id, nid, sid, tsid, service_type)
                 VALUES (?1, 1, 10, 2, 1)",
                [driver_id],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO epg_scan_states
                    (network_id, tsid, coverage_until, last_eit_received_at,
                     section_coverage_until)
                 VALUES (1, 2, 900, 800, 700)",
                [],
            )
            .unwrap();

        assert_eq!(db.refresh_epg_coverage().unwrap(), None);
        let state = db
            .get_epg_scan_states()
            .unwrap()
            .into_iter()
            .find(|state| (state.network_id, state.tsid) == (1, 2))
            .unwrap();
        assert_eq!(state.coverage_until, None);
        assert_eq!(state.last_eit_received_at, Some(800));
        assert_eq!(state.section_coverage_until, Some(700));
    }

    #[test]
    fn refresh_does_not_create_state_for_placeholder_mux() {
        let db = Database::open_in_memory().unwrap();
        let driver_id = db
            .connection()
            .execute("INSERT INTO bon_drivers (dll_path) VALUES ('test')", [])
            .map(|_| db.connection().last_insert_rowid())
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO channels (bon_driver_id, nid, sid, tsid, service_type)
                 VALUES (?1, 1, 0, 0, NULL), (?1, 1, 100, 0, NULL),
                         (?1, 1, 101, 2, NULL)",
                [driver_id],
            )
            .unwrap();

        db.refresh_epg_coverage().unwrap();

        let muxes: Vec<(i64, i64)> = db
            .connection()
            .prepare("SELECT network_id, tsid FROM epg_scan_states ORDER BY network_id, tsid")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(muxes, vec![(1, 2)]);
    }

    #[test]
    fn deferred_reason_updates_state_and_records_only_edges() {
        let db = Database::open_in_memory().unwrap();
        let reason = epg_reason(
            EpgReasonCode::CpuSoftLimit,
            serde_json::json!({"cpu_percent": 80}),
        );
        db.record_epg_deferred(1, 2, &reason, true).unwrap();
        db.record_epg_deferred(1, 2, &reason, true).unwrap();
        let state = db
            .get_epg_scan_states()
            .unwrap()
            .into_iter()
            .find(|state| (state.network_id, state.tsid) == (1, 2))
            .unwrap();
        assert_eq!(state.last_failure_reason.as_deref(), Some(reason.as_str()));
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM epg_scan_history WHERE network_id=1 AND tsid=2 AND status='deferred'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn deferred_reason_handles_null_after_scan_started() {
        let db = Database::open_in_memory().unwrap();
        let started_reason = epg_reason(EpgReasonCode::Scheduled, serde_json::json!({}));
        db.epg_scan_started(1, 1, 2, &started_reason).unwrap();
        let deferred_reason = epg_reason(
            EpgReasonCode::NoTunerAvailable,
            serde_json::json!({"tuner_id": 1}),
        );

        db.record_epg_deferred(1, 2, &deferred_reason, true)
            .unwrap();

        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM epg_scan_history WHERE network_id=1 AND tsid=2 AND status='deferred'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            db.get_epg_scan_states().unwrap()[0]
                .last_failure_reason
                .as_deref(),
            Some(deferred_reason.as_str())
        );
    }
}
