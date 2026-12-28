//! `/bndp` (WebSocket) の接続トークンと、選局の監査ログ。
//!
//! トークンは拠点・利用者ごとに発行して個別に失効する。保存するのは SHA-256
//! だけで、平文は発行時の応答にしか出ない (トークンは 256bit の乱数)。

use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Database, Result};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bndp_tokens (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER,
    last_used_at INTEGER,
    last_used_address TEXT
);
CREATE TABLE IF NOT EXISTS channel_audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    session_id INTEGER NOT NULL,
    client_address TEXT NOT NULL,
    token_id INTEGER,
    token_name TEXT,
    client_name TEXT,
    tuner_path TEXT,
    request TEXT NOT NULL,
    success INTEGER NOT NULL,
    channel_info TEXT,
    channel_name TEXT
);
CREATE INDEX IF NOT EXISTS idx_channel_audit_at ON channel_audit(at);
CREATE INDEX IF NOT EXISTS idx_channel_audit_token ON channel_audit(token_id, at);
";

/// 監査ログの保存日数。
pub const AUDIT_RETENTION_DAYS: i64 = 180;

#[derive(Debug, Clone, Serialize)]
pub struct BndpToken {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub last_used_address: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ChannelAudit {
    pub id: i64,
    pub at: i64,
    pub session_id: i64,
    pub client_address: String,
    pub token_id: Option<i64>,
    pub token_name: Option<String>,
    pub client_name: Option<String>,
    pub tuner_path: Option<String>,
    /// クライアントが要求した内容 (例: `space=0 channel=3`)。
    pub request: String,
    pub success: bool,
    /// 要求を処理した後にセッションが選んでいる物理チャンネル / 局名。
    pub channel_info: Option<String>,
    pub channel_name: Option<String>,
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Database {
    pub fn create_bndp_token(&self, name: &str, token: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO bndp_tokens (name, token_hash, created_at) VALUES (?1, ?2, ?3)",
            params![name, hash(token), now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_bndp_tokens(&self) -> Result<Vec<BndpToken>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, created_at, revoked_at, last_used_at, last_used_address
             FROM bndp_tokens ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(BndpToken {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    revoked_at: row.get(3)?,
                    last_used_at: row.get(4)?,
                    last_used_address: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 失効していないトークンなら `(id, name)` を返し、最終利用を更新する。
    pub fn use_bndp_token(&self, token: &str, address: &str) -> Result<Option<(i64, String)>> {
        let found: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT id, name FROM bndp_tokens WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![hash(token)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((id, _)) = &found {
            self.conn.execute(
                "UPDATE bndp_tokens SET last_used_at = ?2, last_used_address = ?3 WHERE id = ?1",
                params![id, now(), address],
            )?;
        }
        Ok(found)
    }

    pub fn is_bndp_token_active(&self, id: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM bndp_tokens WHERE id = ?1 AND revoked_at IS NULL",
            params![id],
            |row| row.get::<_, i64>(0),
        )? == 1)
    }

    /// 失効させる。行は監査のために残す。対象がなければ `false`。
    pub fn revoke_bndp_token(&self, id: i64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE bndp_tokens SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
            params![id, now()],
        )? == 1)
    }

    pub fn insert_channel_audit(&self, entry: &ChannelAudit) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channel_audit (at, session_id, client_address, token_id, token_name,
                 client_name, tuner_path, request, success, channel_info, channel_name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                now(),
                entry.session_id,
                entry.client_address,
                entry.token_id,
                entry.token_name,
                entry.client_name,
                entry.tuner_path,
                entry.request,
                entry.success,
                entry.channel_info,
                entry.channel_name,
            ],
        )?;
        Ok(())
    }

    /// 新しい順。`token_id` で絞り込める。
    pub fn get_channel_audit(
        &self,
        token_id: Option<i64>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<ChannelAudit>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, session_id, client_address, token_id, token_name, client_name,
                    tuner_path, request, success, channel_info, channel_name
             FROM channel_audit WHERE ?1 IS NULL OR token_id = ?1
             ORDER BY id DESC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(params![token_id, limit, offset], |row| {
                Ok(ChannelAudit {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    session_id: row.get(2)?,
                    client_address: row.get(3)?,
                    token_id: row.get(4)?,
                    token_name: row.get(5)?,
                    client_name: row.get(6)?,
                    tuner_path: row.get(7)?,
                    request: row.get(8)?,
                    success: row.get(9)?,
                    channel_info: row.get(10)?,
                    channel_name: row.get(11)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn prune_channel_audit(&self, days: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM channel_audit WHERE at < ?1",
            params![now() - days * 86_400],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_revoked_individually_and_stored_hashed() {
        let db = Database::open_in_memory().unwrap();
        let a = db.create_bndp_token("site-a", "token-a").unwrap();
        db.create_bndp_token("site-b", "token-b").unwrap();
        assert!(db.revoke_bndp_token(a).unwrap());
        assert!(!db.revoke_bndp_token(a).unwrap());
        assert!(db.use_bndp_token("token-a", "x").unwrap().is_none());
        assert_eq!(db.use_bndp_token("token-b", "x").unwrap().unwrap().1, "site-b");
        let stored: String = db
            .conn
            .query_row("SELECT token_hash FROM bndp_tokens WHERE id = ?1", [a], |r| r.get(0))
            .unwrap();
        assert_ne!(stored, "token-a");
    }
}
