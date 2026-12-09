//! Reformed's durable model receipt state. This is the SQLite equivalent of Mercury's ContextHistory.

use crate::native_reliquary::profile::config_error;
use hermes_core::AgentError;
use reliquary_memory::{
    EarlierMemoryContextPackage, MemoryDeliveryOperation, MemoryDeliveryStatus,
};
use rusqlite::{params, OptionalExtension};
use std::path::{Path, PathBuf};

pub(super) struct History {
    home: PathBuf,
    scope: String,
    conversation: String,
}

impl History {
    pub(super) fn new(home: &Path, scope: String, conversation: String) -> Self {
        Self {
            home: home.to_owned(),
            scope,
            conversation,
        }
    }

    fn db(&self) -> Result<rusqlite::Connection, AgentError> {
        let db = super::capture::connection(&self.home)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS reliquary_model_receipts (
                operation_id TEXT PRIMARY KEY,
                scope TEXT NOT NULL,
                conversation TEXT NOT NULL,
                turn TEXT NOT NULL,
                operation TEXT NOT NULL,
                received INTEGER,
                kind TEXT NOT NULL DEFAULT 'context',
                applied INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS reliquary_context_packages (
                package_id TEXT PRIMARY KEY,
                operation_id TEXT NOT NULL
            );",
        )
        .map_err(config_error)?;
        Ok(db)
    }

    pub(super) fn prepare(
        &self,
        turn: &str,
        operation: &MemoryDeliveryOperation,
        packages: impl IntoIterator<Item = String>,
        kind: &str,
    ) -> Result<(), AgentError> {
        let mut db = self.db()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(config_error)?;
        let serialized = serde_json::to_string(operation).map_err(config_error)?;
        tx.execute(
            "INSERT INTO reliquary_model_receipts(operation_id, scope, conversation, turn, operation, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(operation_id) DO NOTHING",
            params![operation.stable_id, self.scope, self.conversation, turn, serialized, kind],
        ).map_err(config_error)?;
        let exact: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM reliquary_model_receipts
             WHERE operation_id = ?1 AND scope = ?2 AND conversation = ?3 AND turn = ?4
               AND operation = ?5 AND (received IS NULL OR received = 0))",
                params![
                    operation.stable_id,
                    self.scope,
                    self.conversation,
                    turn,
                    serialized
                ],
                |row| row.get(0),
            )
            .map_err(config_error)?;
        if !exact {
            return Err(config_error("conflicting model delivery receipt"));
        }
        tx.execute(
            "UPDATE reliquary_model_receipts SET received = NULL WHERE operation_id = ?1 AND received = 0",
            [&operation.stable_id],
        ).map_err(config_error)?;
        for package in packages {
            tx.execute(
                "INSERT INTO reliquary_context_packages(package_id, operation_id) VALUES (?1, ?2)
                 ON CONFLICT(package_id) DO NOTHING",
                params![package, operation.stable_id],
            )
            .map_err(config_error)?;
        }
        tx.commit().map_err(config_error)
    }

    pub(super) fn settle(&self, id: &str, turn: &str, received: bool) -> Result<(), AgentError> {
        let changed = self
            .db()?
            .execute(
                "UPDATE reliquary_model_receipts SET received = ?1
             WHERE operation_id = ?2 AND scope = ?3 AND conversation = ?4 AND turn = ?5
               AND (received IS NULL OR received = ?1)",
                params![received, id, self.scope, self.conversation, turn],
            )
            .map_err(config_error)?;
        if changed != 1 {
            return Err(config_error(
                "delivery receipt does not belong to the admitted turn",
            ));
        }
        Ok(())
    }

    pub(super) fn status(&self, id: &str) -> Result<MemoryDeliveryStatus, String> {
        let lookup = || -> Result<MemoryDeliveryStatus, AgentError> {
            let found = self
                .db()?
                .query_row(
                    "SELECT operation, received FROM reliquary_model_receipts
                 WHERE operation_id = ?1 AND scope = ?2 AND conversation = ?3",
                    params![id, self.scope, self.conversation],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<bool>>(1)?)),
                )
                .optional()
                .map_err(config_error)?;
            Ok(match found {
                None => MemoryDeliveryStatus::NotFound,
                Some((_, None)) => MemoryDeliveryStatus::Pending,
                Some((_, Some(false))) => MemoryDeliveryStatus::Rejected,
                Some((operation, Some(true))) => MemoryDeliveryStatus::Confirmed(
                    serde_json::from_str(&operation).map_err(config_error)?,
                ),
            })
        };
        lookup().map_err(|_| "Reformed model delivery history unavailable".into())
    }

    pub(super) fn recoverable(&self) -> Result<Vec<(String, String, String)>, AgentError> {
        let db = self.db()?;
        let mut query = db
            .prepare(
                "SELECT operation_id, turn, kind FROM reliquary_model_receipts
             WHERE scope = ?1 AND conversation = ?2 AND received = 1 AND applied = 0
             ORDER BY rowid LIMIT 32",
            )
            .map_err(config_error)?;
        let rows = query
            .query_map(params![self.scope, self.conversation], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(config_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(config_error)
    }

    pub(super) fn mark_applied(&self, id: &str) -> Result<(), AgentError> {
        self.db()?
            .execute(
                "UPDATE reliquary_model_receipts SET applied = 1 WHERE operation_id = ?1
             AND scope = ?2 AND conversation = ?3 AND received = 1",
                params![id, self.scope, self.conversation],
            )
            .map_err(config_error)?;
        Ok(())
    }

    pub(super) fn rearm(&self, id: &str) -> Result<(), AgentError> {
        self.db()?
            .execute(
                "UPDATE reliquary_model_receipts SET received = NULL WHERE operation_id = ?1
             AND scope = ?2 AND conversation = ?3 AND received = 0",
                params![id, self.scope, self.conversation],
            )
            .map_err(config_error)?;
        Ok(())
    }

    pub(super) fn earlier(
        &self,
        ids: Vec<String>,
    ) -> Result<Vec<EarlierMemoryContextPackage>, AgentError> {
        let db = self.db()?;
        let mut query = db
            .prepare(
                "SELECT d.operation_id FROM reliquary_context_packages p
             JOIN reliquary_model_receipts d ON p.operation_id = d.operation_id
             WHERE p.package_id = ?1 AND d.scope = ?2 AND d.conversation = ?3 AND d.received = 1",
            )
            .map_err(config_error)?;
        ids.into_iter()
            .take(32)
            .map(|package_id| {
                let delivery_id = query
                    .query_row(params![package_id, self.scope, self.conversation], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
                    .map_err(config_error)?
                    .unwrap_or_default();
                Ok(EarlierMemoryContextPackage {
                    package_id,
                    delivery_id,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn native_reliquary_delivery_receipts_survive_retry_and_isolate_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let history = History::new(dir.path(), "workspace:one".into(), "conversation".into());
        let sibling = History::new(dir.path(), "workspace:two".into(), "conversation".into());
        let payload = b"fixture memory evidence".to_vec();
        let operation = MemoryDeliveryOperation {
            stable_id: "fixture-receipt".into(),
            payload_digest: Sha256::digest(&payload).into(),
            payload,
        };
        let id = &operation.stable_id;
        let earlier = || vec!["fixture-package".to_owned()];
        assert_eq!(history.status(id).unwrap(), MemoryDeliveryStatus::NotFound);
        history
            .prepare("turn-a", &operation, earlier(), "context")
            .unwrap();
        assert_eq!(history.status(id).unwrap(), MemoryDeliveryStatus::Pending);
        assert!(history.earlier(earlier()).unwrap()[0]
            .delivery_id
            .is_empty());
        assert_eq!(sibling.status(id).unwrap(), MemoryDeliveryStatus::NotFound);
        assert!(sibling.settle(id, "turn-a", true).is_err());
        assert!(history.settle(id, "wrong-turn", true).is_err());
        assert!(history
            .prepare("turn-b", &operation, earlier(), "context")
            .is_err());

        history.settle(id, "turn-a", false).unwrap();
        assert_eq!(history.status(id).unwrap(), MemoryDeliveryStatus::Rejected);
        assert!(history.recoverable().unwrap().is_empty());
        assert!(history.settle(id, "turn-a", true).is_err());
        history.rearm(id).unwrap();
        assert_eq!(history.status(id).unwrap(), MemoryDeliveryStatus::Pending);
        history.settle(id, "turn-a", true).unwrap();
        history.settle(id, "turn-a", true).unwrap();
        assert_eq!(
            history.status(id).unwrap(),
            MemoryDeliveryStatus::Confirmed(operation.clone())
        );

        let reopened = History::new(dir.path(), "workspace:one".into(), "conversation".into());
        assert_eq!(
            reopened.recoverable().unwrap(),
            vec![(id.clone(), "turn-a".into(), "context".into())]
        );
        assert_eq!(&reopened.earlier(earlier()).unwrap()[0].delivery_id, id);
        assert!(sibling.earlier(earlier()).unwrap()[0]
            .delivery_id
            .is_empty());
        reopened.mark_applied(id).unwrap();
        assert!(reopened.recoverable().unwrap().is_empty());

        reopened.db().unwrap().execute(
            "UPDATE reliquary_model_receipts SET operation = 'invalid JSON' WHERE operation_id = ?1",
            [id],
        ).unwrap();
        assert_eq!(
            reopened.status(id).unwrap_err(),
            "Reformed model delivery history unavailable"
        );
    }
}
