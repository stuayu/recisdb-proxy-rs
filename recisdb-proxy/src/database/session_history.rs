//! Session history database operations.

use rusqlite::params;

use super::{Database, Result, SessionHistoryRecord};

impl Database {
    /// Configured session-history retention in days. Zero disables pruning.
    pub fn get_session_history_retention_days(&self) -> Result<u32> {
        let days = self.conn.query_row(
            "SELECT retention_days FROM session_history_config WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(days.max(0) as u32)
    }

    /// Persist session-history retention. Zero means retain all rows.
    pub fn set_session_history_retention_days(&self, days: u32) -> Result<()> {
        self.conn.execute(
            "UPDATE session_history_config SET retention_days = ?1 WHERE id = 1",
            [i64::from(days)],
        )?;
        Ok(())
    }

    /// Return the deletion cutoff for the configured policy. `None` is the
    /// disabled setting and must skip pruning entirely.
    pub fn session_history_retention_cutoff(&self, now: i64) -> Result<Option<i64>> {
        let days = self.get_session_history_retention_days()?;
        if days == 0 {
            return Ok(None);
        }
        Ok(Some(now.saturating_sub(
            i64::from(days).saturating_mul(24 * 60 * 60),
        )))
    }

    /// Delete one bounded batch when a retention cutoff is configured. `None`
    /// means retention is disabled and performs no DELETE at all.
    pub fn prune_session_history_batch(&self, now: i64, batch_size: u32) -> Result<usize> {
        let Some(cutoff) = self.session_history_retention_cutoff(now)? else {
            return Ok(0);
        };
        if batch_size == 0 {
            return Ok(0);
        }
        let deleted = self.conn.execute(
            "DELETE FROM session_history
             WHERE id IN (
                 SELECT id FROM session_history
                 WHERE ended_at IS NOT NULL AND ended_at < ?1
                 ORDER BY ended_at ASC
                 LIMIT ?2
             )",
            params![cutoff, i64::from(batch_size)],
        )?;
        if deleted > 0 {
            self.session_count_cache.set(None);
        }
        Ok(deleted)
    }

    /// Insert session start record.
    pub fn insert_session_start(
        &self,
        session_id: u64,
        client_address: &str,
        tuner_path: Option<&str>,
        channel_info: Option<&str>,
        channel_name: Option<&str>,
        started_at: i64,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO session_history (session_id, client_address, tuner_path, channel_info, channel_name, started_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id as i64, client_address, tuner_path, channel_info, channel_name, started_at],
        )?;
        self.session_count_cache.set(None);
        Ok(self.conn.last_insert_rowid())
    }

    /// Update session end stats.
    #[allow(clippy::too_many_arguments)]
    pub fn update_session_end(
        &self,
        id: i64,
        ended_at: i64,
        duration_secs: i64,
        packets_sent: u64,
        packets_dropped: u64,
        packets_scrambled: u64,
        packets_error: u64,
        bytes_sent: u64,
        average_bitrate_mbps: Option<f64>,
        average_signal_level: Option<f64>,
        disconnect_reason: Option<&str>,
        tuner_path: Option<&str>,
        channel_info: Option<&str>,
        channel_name: Option<&str>,
        loss_summary: Option<&str>,
        stream_class: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE session_history SET ended_at = ?2, duration_secs = ?3, packets_sent = ?4, packets_dropped = ?5, packets_scrambled = ?6, packets_error = ?7, bytes_sent = ?8, average_bitrate_mbps = ?9, average_signal_level = ?10, disconnect_reason = ?11, tuner_path = ?12, channel_info = ?13, channel_name = ?14, loss_summary = ?15, stream_class = ?16 WHERE id = ?1",
            params![
                id,
                ended_at,
                duration_secs,
                packets_sent as i64,
                packets_dropped as i64,
                packets_scrambled as i64,
                packets_error as i64,
                bytes_sent as i64,
                average_bitrate_mbps,
                average_signal_level,
                disconnect_reason,
                tuner_path,
                channel_info,
                channel_name,
                loss_summary,
                stream_class,
            ],
        )?;
        Ok(())
    }

    /// Update session progress (periodic update during streaming, does NOT set ended_at).
    #[allow(clippy::too_many_arguments)]
    pub fn update_session_progress(
        &self,
        id: i64,
        duration_secs: i64,
        packets_sent: u64,
        packets_dropped: u64,
        packets_scrambled: u64,
        packets_error: u64,
        bytes_sent: u64,
        average_bitrate_mbps: Option<f64>,
        average_signal_level: Option<f64>,
        tuner_path: Option<&str>,
        channel_info: Option<&str>,
        channel_name: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE session_history SET duration_secs = ?2, packets_sent = ?3, packets_dropped = ?4, packets_scrambled = ?5, packets_error = ?6, bytes_sent = ?7, average_bitrate_mbps = ?8, average_signal_level = ?9, tuner_path = ?10, channel_info = ?11, channel_name = ?12 WHERE id = ?1",
            params![
                id,
                duration_secs,
                packets_sent as i64,
                packets_dropped as i64,
                packets_scrambled as i64,
                packets_error as i64,
                bytes_sent as i64,
                average_bitrate_mbps,
                average_signal_level,
                tuner_path,
                channel_info,
                channel_name,
            ],
        )?;
        Ok(())
    }

    /// Get total session count from database.
    pub fn get_total_session_count(&self) -> Result<u64> {
        if let Some(count) = self.session_count_cache.get() {
            return Ok(count);
        }
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM session_history", [], |row| row.get(0))?;
        let count = count as u64;
        self.session_count_cache.set(Some(count));
        Ok(count)
    }

    /// Get session history with pagination and optional client address filter.
    pub fn get_session_history(
        &self,
        page: u32,
        per_page: u32,
        client_address: Option<&str>,
    ) -> Result<(Vec<SessionHistoryRecord>, u32)> {
        let offset = (page.saturating_sub(1) * per_page) as i64;
        let limit = per_page as i64;

        let (count_sql, list_sql, params_vec): (String, String, Vec<rusqlite::types::Value>) =
            if let Some(addr) = client_address {
                let like = format!("%{}%", addr);
                (
                    "SELECT COUNT(*) FROM session_history WHERE client_address LIKE ?1".to_string(),
                    "SELECT id, session_id, client_address, tuner_path, channel_info, channel_name, started_at, ended_at, duration_secs, packets_sent, packets_dropped, packets_scrambled, packets_error, bytes_sent, average_bitrate_mbps, average_signal_level, disconnect_reason, created_at, loss_summary, stream_class FROM session_history WHERE client_address LIKE ?1 ORDER BY started_at DESC LIMIT ?2 OFFSET ?3".to_string(),
                    vec![like.into(), limit.into(), offset.into()],
                )
            } else {
                (
                    "SELECT COUNT(*) FROM session_history".to_string(),
                    "SELECT id, session_id, client_address, tuner_path, channel_info, channel_name, started_at, ended_at, duration_secs, packets_sent, packets_dropped, packets_scrambled, packets_error, bytes_sent, average_bitrate_mbps, average_signal_level, disconnect_reason, created_at, loss_summary, stream_class FROM session_history ORDER BY started_at DESC LIMIT ?1 OFFSET ?2".to_string(),
                    vec![limit.into(), offset.into()],
                )
            };

        let total: u32 = if let Some(addr) = client_address {
            self.conn
                .query_row(&count_sql, params![format!("%{}%", addr)], |row| row.get(0))?
        } else {
            self.conn.query_row(&count_sql, [], |row| row.get(0))?
        };

        let mut stmt = self.conn.prepare(&list_sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params_vec), |row| {
                Ok(SessionHistoryRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    client_address: row.get(2)?,
                    tuner_path: row.get(3)?,
                    channel_info: row.get(4)?,
                    channel_name: row.get(5)?,
                    started_at: row.get(6)?,
                    ended_at: row.get(7)?,
                    duration_secs: row.get(8)?,
                    packets_sent: row.get(9)?,
                    packets_dropped: row.get(10)?,
                    packets_scrambled: row.get(11)?,
                    packets_error: row.get(12)?,
                    bytes_sent: row.get(13)?,
                    average_bitrate_mbps: row.get(14)?,
                    average_signal_level: row.get(15)?,
                    disconnect_reason: row.get(16)?,
                    created_at: row.get(17)?,
                    loss_summary: row.get(18)?,
                    stream_class: row.get(19)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok((rows, total))
    }
}

#[cfg(test)]
mod tests {
    use crate::database::Database;

    #[test]
    fn session_count_cache_is_invalidated_by_new_sessions() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.get_total_session_count().unwrap(), 0);
        db.insert_session_start(10, "127.0.0.1", None, None, None, 100)
            .unwrap();
        assert_eq!(db.get_total_session_count().unwrap(), 1);
    }

    #[test]
    fn history_retention_defaults_to_disabled_and_zero_never_deletes() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.get_session_history_retention_days().unwrap(), 0);
        let id = db
            .insert_session_start(10, "127.0.0.1", None, None, None, 100)
            .unwrap();
        db.update_session_end(
            id, 100, 0, 0, 0, 0, 0, 0, None, None, None, None, None, None, None, None,
        )
        .unwrap();
        db.set_session_history_retention_days(0).unwrap();
        assert_eq!(db.get_session_history_retention_days().unwrap(), 0);
        // The same batch method used by the scheduler performs no DELETE
        // when the configured policy returns no cutoff.
        assert_eq!(db.prune_session_history_batch(200, 2_000).unwrap(), 0);
        assert_eq!(db.get_total_session_count().unwrap(), 1);
    }

    #[test]
    fn history_pruning_removes_old_completed_rows_in_bounded_batches() {
        let db = Database::open_in_memory().unwrap();
        let old = db
            .insert_session_start(1, "127.0.0.1", None, None, None, 100)
            .unwrap();
        let recent = db
            .insert_session_start(2, "127.0.0.1", None, None, None, 190)
            .unwrap();
        let active = db
            .insert_session_start(3, "127.0.0.1", None, None, None, 50)
            .unwrap();
        db.set_session_history_retention_days(1).unwrap();
        db.update_session_end(
            old, 100, 0, 0, 0, 0, 0, 0, None, None, None, None, None, None, None, None,
        )
        .unwrap();
        db.update_session_end(
            recent, 200, 0, 0, 0, 0, 0, 0, None, None, None, None, None, None, None, None,
        )
        .unwrap();
        // Retention is measured from the end time: the long-running session
        // started before the cutoff but ended recently, so it must survive.
        assert_eq!(db.prune_session_history_batch(86_550, 1).unwrap(), 1);
        assert_eq!(db.prune_session_history_batch(86_550, 1).unwrap(), 0);
        let (rows, total) = db.get_session_history(1, 10, None).unwrap();
        assert_eq!(total, 2);
        assert!(rows.iter().any(|row| row.id == recent));
        assert!(rows.iter().any(|row| row.id == active));
    }

    #[test]
    fn retention_setting_is_reloaded_for_each_delete_batch() {
        let db = Database::open_in_memory().unwrap();
        db.set_session_history_retention_days(1).unwrap();
        for session_id in [11, 12] {
            let id = db
                .insert_session_start(session_id, "127.0.0.1", None, None, None, 1)
                .unwrap();
            db.update_session_end(
                id, 9, 8, 0, 0, 0, 0, 0, None, None, None, None, None, None, None, None,
            )
            .unwrap();
        }
        assert_eq!(db.prune_session_history_batch(86_410, 1).unwrap(), 1);
        db.set_session_history_retention_days(0).unwrap();
        assert_eq!(db.prune_session_history_batch(86_410, 1).unwrap(), 0);
        assert_eq!(db.get_total_session_count().unwrap(), 1);
    }
}
