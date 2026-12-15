//! Issued API keys. Keys are stored as SHA-256 hex digests; the plaintext is returned once.

use crate::model::iso;
use anyhow::Result;
use chrono::Utc;
use rand::RngCore;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::history::HistoryStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiScope {
    Read,
    Admin,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyRecord {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub scopes: Vec<ApiScope>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

pub fn hash_api_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Constant-time string comparison (length differences still yield `false`).
pub fn safe_compare(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u8;
    let max = a.len().max(b.len());
    for i in 0..max {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

pub struct ApiKeyStore {
    store: Arc<HistoryStore>,
    /// Throttle per-request last_used_at writes to once per 60s per key.
    last_used_writes: Mutex<HashMap<i64, i64>>,
}

impl ApiKeyStore {
    pub fn new(store: Arc<HistoryStore>) -> Result<Arc<Self>> {
        store.with_conn(|conn| {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS api_keys (
                  id INTEGER PRIMARY KEY AUTOINCREMENT,
                  name TEXT NOT NULL,
                  key_hash TEXT NOT NULL UNIQUE,
                  key_prefix TEXT NOT NULL,
                  scopes TEXT NOT NULL,
                  created_at TEXT NOT NULL,
                  last_used_at TEXT,
                  revoked_at TEXT
                );
                "#,
            )
        })?;
        Ok(Arc::new(Self {
            store,
            last_used_writes: Mutex::new(HashMap::new()),
        }))
    }

    pub fn issue(&self, name: &str, scopes: &[ApiScope]) -> Result<(String, ApiKeyRecord)> {
        if scopes.is_empty() {
            anyhow::bail!("at least one scope is required");
        }
        let mut bytes = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut bytes);
        let key = format!("ow_{}", hex::encode(bytes));
        let key_prefix: String = key.chars().take(11).collect();
        let now = iso(Utc::now());
        let scopes_text = serde_json::to_string(scopes)?;
        let id = self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO api_keys (name, key_hash, key_prefix, scopes, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, hash_api_key(&key), key_prefix, scopes_text, now],
            )?;
            Ok::<i64, rusqlite::Error>(conn.last_insert_rowid())
        })?;
        let record = self
            .get_by_id(id)?
            .ok_or_else(|| anyhow::anyhow!("failed to read back created API key"))?;
        Ok((key, record))
    }

    pub fn verify(&self, key: &str) -> Option<ApiKeyRecord> {
        let hash = hash_api_key(key);
        let record = self
            .store
            .with_conn(|conn| {
                let row = conn
                    .query_row(
                        "SELECT * FROM api_keys WHERE key_hash = ?1 AND revoked_at IS NULL",
                        params![hash],
                        row_to_record,
                    )
                    .optional()?;
                Ok(row)
            })
            .ok()
            .flatten()?;
        let id = record.id;
        let now_ms = Utc::now().timestamp_millis();
        let should_write = {
            let mut cache = self.last_used_writes.lock().expect("last_used lock");
            let write = cache
                .get(&id)
                .map(|last| now_ms - *last > 60_000)
                .unwrap_or(true);
            if write {
                cache.insert(id, now_ms);
            }
            write
        };
        if should_write {
            let now = iso(Utc::now());
            let _ = self.store.with_conn(|conn| {
                conn.execute(
                    "UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2",
                    params![now, id],
                )
            });
        }
        Some(record)
    }

    pub fn list(&self) -> rusqlite::Result<Vec<ApiKeyRecord>> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT * FROM api_keys ORDER BY id DESC")?;
            let rows = stmt.query_map([], row_to_record)?;
            rows.collect()
        })
    }

    pub fn revoke(&self, id: i64) -> rusqlite::Result<bool> {
        let now = iso(Utc::now());
        self.store.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE api_keys SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
                params![now, id],
            )?;
            Ok(changed > 0)
        })
    }

    fn get_by_id(&self, id: i64) -> rusqlite::Result<Option<ApiKeyRecord>> {
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT * FROM api_keys WHERE id = ?1",
                params![id],
                row_to_record,
            )
            .optional()
        })
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRecord> {
    let scopes_text: String = row.get("scopes")?;
    let scopes: Vec<ApiScope> = serde_json::from_str(&scopes_text).unwrap_or_default();
    Ok(ApiKeyRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        key_prefix: row.get("key_prefix")?,
        scopes,
        created_at: row.get("created_at")?,
        last_used_at: row.get("last_used_at")?,
        revoked_at: row.get("revoked_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_verify_revoke() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        let keys = ApiKeyStore::new(store).unwrap();
        let (key, record) = keys.issue("ci", &[ApiScope::Read]).unwrap();
        assert!(key.starts_with("ow_"));
        assert_eq!(record.name, "ci");
        assert_eq!(record.key_prefix, key[..11]);
        assert_eq!(record.scopes, vec![ApiScope::Read]);
        assert!(keys.verify(&key).is_some());
        assert!(keys.verify("ow_bogus").is_none());
        assert!(keys.revoke(record.id).unwrap());
        assert!(keys.verify(&key).is_none());
        assert!(!keys.revoke(record.id).unwrap());
        assert_eq!(keys.list().unwrap().len(), 1);
    }

    #[test]
    fn empty_scopes_rejected() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        let keys = ApiKeyStore::new(store).unwrap();
        assert!(keys.issue("ci", &[]).is_err());
    }

    #[test]
    fn constant_time_compare() {
        assert!(safe_compare("secret", "secret"));
        assert!(!safe_compare("secret", "secreT"));
        assert!(!safe_compare("secret", "secret2"));
        assert!(safe_compare("", ""));
    }
}
