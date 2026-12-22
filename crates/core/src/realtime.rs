use std::collections::{BTreeSet, HashMap};
#[cfg(feature = "native")]
use std::time::Duration;

use serde::{Deserialize, Serialize};
#[cfg(feature = "native")]
use sqlx::postgres::PgListener;
#[cfg(feature = "native")]
use tokio::sync::mpsc;

use crate::model::RowId;

pub const NOTIFY_CHANNEL: &str = "teabloom_changes";
pub const COALESCE_WINDOW_MS: u64 = 16;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawChangeNotification {
    pub table: String,
    pub op: String,
    pub id: RowId,
    pub ver: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RealtimeEvent {
    RowChanges {
        table: String,
        upserted_ids: Vec<RowId>,
        deleted_ids: Vec<RowId>,
        #[serde(with = "row_version_map")]
        versions: HashMap<RowId, i64>,
    },
    SchemaChanged {
        table: String,
    },
    ViewsChanged {
        table: String,
    },
    TablesChanged,
    Reconnected,
}

/// Serde adapter for `HashMap<RowId, i64>` inside internally-tagged enums (`#[serde(tag = "type")]`),
/// where serde's `Content` buffer requires explicit string-key parsing for integer map keys.
pub(crate) mod row_version_map {
    use std::collections::HashMap;
    use std::fmt;

    use serde::de::{self, MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserializer, Serializer};

    use crate::model::RowId;

    pub fn serialize<S>(map: &HashMap<RowId, i64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut s = serializer.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            s.serialize_entry(&k.to_string(), v)?;
        }
        s.end()
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<HashMap<RowId, i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct MapVisitor;

        impl<'de> Visitor<'de> for MapVisitor {
            type Value = HashMap<RowId, i64>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of stringified row IDs to i64 versions")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut map = HashMap::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((key, value)) = access.next_entry::<String, i64>()? {
                    let row_id = key
                        .parse::<RowId>()
                        .map_err(|e| de::Error::custom(format!("invalid row_id `{key}`: {e}")))?;
                    map.insert(row_id, value);
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(MapVisitor)
    }
}

#[derive(Default)]
struct PendingTableBatch {
    upserted: BTreeSet<RowId>,
    deleted: BTreeSet<RowId>,
    versions: HashMap<RowId, i64>,
    schema_changed: bool,
    views_changed: bool,
}

#[derive(Default)]
pub struct ChangeCoalescer {
    by_table: HashMap<String, PendingTableBatch>,
    tables_changed: bool,
}

impl ChangeCoalescer {
    pub fn push(&mut self, msg: RawChangeNotification) {
        match msg.op.as_str() {
            "I" | "U" => {
                let entry = self.by_table.entry(msg.table).or_default();
                entry.deleted.remove(&msg.id);
                entry.upserted.insert(msg.id);
                entry
                    .versions
                    .entry(msg.id)
                    .and_modify(|v| *v = (*v).max(msg.ver))
                    .or_insert(msg.ver);
            }
            "D" => {
                let entry = self.by_table.entry(msg.table).or_default();
                entry.upserted.remove(&msg.id);
                entry.deleted.insert(msg.id);
                entry.versions.insert(msg.id, msg.ver);
            }
            "S" => {
                let entry = self.by_table.entry(msg.table).or_default();
                entry.schema_changed = true;
            }
            "V" => {
                let entry = self.by_table.entry(msg.table).or_default();
                entry.views_changed = true;
            }
            "T" => {
                self.tables_changed = true;
            }
            _ => {}
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_table.is_empty() && !self.tables_changed
    }

    pub fn drain_events(&mut self) -> Vec<RealtimeEvent> {
        let mut events = Vec::new();
        if self.tables_changed {
            self.tables_changed = false;
            events.push(RealtimeEvent::TablesChanged);
        }
        let mut tables: Vec<String> = self.by_table.keys().cloned().collect();
        tables.sort();
        for table in tables {
            if let Some(batch) = self.by_table.remove(&table) {
                if batch.schema_changed {
                    events.push(RealtimeEvent::SchemaChanged {
                        table: table.clone(),
                    });
                }
                if batch.views_changed {
                    events.push(RealtimeEvent::ViewsChanged {
                        table: table.clone(),
                    });
                }
                if !batch.upserted.is_empty() || !batch.deleted.is_empty() {
                    events.push(RealtimeEvent::RowChanges {
                        table,
                        upserted_ids: batch.upserted.into_iter().collect(),
                        deleted_ids: batch.deleted.into_iter().collect(),
                        versions: batch.versions,
                    });
                }
            }
        }
        events
    }
}

/// Spawn a background Tokio task holding a single `PgListener` on `teabloom_changes`,
/// coalescing bursts over a 16 ms window and signaling `Reconnected` after disconnects.
#[cfg(feature = "native")]
pub fn spawn_change_listener(database_url: String) -> mpsc::Receiver<RealtimeEvent> {
    let (tx, rx) = mpsc::channel(128);
    tokio::spawn(async move {
        run_listener_loop(database_url, tx).await;
    });
    rx
}

#[cfg(feature = "native")]
async fn run_listener_loop(database_url: String, tx: mpsc::Sender<RealtimeEvent>) {
    let mut connected_once = false;
    let mut backoff_ms = 250u64;

    loop {
        if tx.is_closed() {
            return;
        }

        let connect_res = tokio::select! {
            _ = tx.closed() => return,
            res = PgListener::connect(&database_url) => res,
        };
        let mut listener = match connect_res {
            Ok(l) => l,
            Err(err) => {
                tracing::warn!("PgListener connect failed: {err}; retrying in {backoff_ms}ms");
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
                backoff_ms = (backoff_ms * 2).min(5_000);
                continue;
            }
        };

        let listen_res = tokio::select! {
            _ = tx.closed() => return,
            res = listener.listen(NOTIFY_CHANNEL) => res,
        };
        if let Err(err) = listen_res {
            tracing::warn!("PgListener LISTEN failed: {err}; retrying in {backoff_ms}ms");
            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
            }
            backoff_ms = (backoff_ms * 2).min(5_000);
            continue;
        }

        backoff_ms = 250;
        if connected_once {
            if tx.send(RealtimeEvent::Reconnected).await.is_err() {
                return;
            }
        } else {
            connected_once = true;
        }

        let mut coalescer = ChangeCoalescer::default();
        let mut flush_deadline: Option<tokio::time::Instant> = None;

        loop {
            if tx.is_closed() {
                return;
            }

            let next_notif = if let Some(deadline) = flush_deadline {
                tokio::select! {
                    _ = tx.closed() => return,
                    res = listener.try_recv() => Some(res),
                    _ = tokio::time::sleep_until(deadline) => None,
                }
            } else {
                tokio::select! {
                    _ = tx.closed() => return,
                    res = listener.try_recv() => Some(res),
                }
            };

            match next_notif {
                Some(Ok(Some(notif))) => {
                    match serde_json::from_str::<RawChangeNotification>(notif.payload()) {
                        Ok(parsed) => {
                            coalescer.push(parsed);
                            if flush_deadline.is_none() {
                                flush_deadline = Some(
                                    tokio::time::Instant::now()
                                        + Duration::from_millis(COALESCE_WINDOW_MS),
                                );
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                "Ignoring malformed pg_notify payload `{}`: {err}",
                                notif.payload()
                            );
                        }
                    }
                }
                Some(Ok(None)) => {
                    // sqlx PgListener reconnected automatically after a dropped connection.
                    flush_deadline = None;
                    let _ = coalescer.drain_events();
                    if tx.send(RealtimeEvent::Reconnected).await.is_err() {
                        return;
                    }
                }
                Some(Err(err)) => {
                    tracing::warn!("PgListener recv error: {err}; reconnecting...");
                    break;
                }
                None => {
                    // Coalesce window expired — flush pending events.
                    flush_deadline = None;
                    for ev in coalescer.drain_events() {
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescer_deduplicates_burst_and_orders_schema_before_rows() {
        let mut c = ChangeCoalescer::default();
        c.push(RawChangeNotification {
            table: "inventory".into(),
            op: "U".into(),
            id: 5,
            ver: 2,
        });
        c.push(RawChangeNotification {
            table: "inventory".into(),
            op: "U".into(),
            id: 5,
            ver: 3,
        });
        c.push(RawChangeNotification {
            table: "inventory".into(),
            op: "I".into(),
            id: 9,
            ver: 1,
        });
        c.push(RawChangeNotification {
            table: "inventory".into(),
            op: "D".into(),
            id: 9,
            ver: 1,
        });
        c.push(RawChangeNotification {
            table: "inventory".into(),
            op: "S".into(),
            id: 1,
            ver: 2,
        });

        let events = c.drain_events();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            RealtimeEvent::SchemaChanged {
                table: "inventory".into()
            }
        );
        match &events[1] {
            RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            } => {
                assert_eq!(table, "inventory");
                assert_eq!(upserted_ids, &vec![5]);
                assert_eq!(deleted_ids, &vec![9]);
                assert_eq!(versions.get(&5), Some(&3));
            }
            other => panic!("unexpected event {other:?}"),
        }
        assert!(c.is_empty());
    }

    #[test]
    fn coalescer_emits_views_changed_event() {
        let mut c = ChangeCoalescer::default();
        c.push(RawChangeNotification {
            table: "todos".into(),
            op: "V".into(),
            id: 42,
            ver: 1,
        });
        c.push(RawChangeNotification {
            table: "todos".into(),
            op: "V".into(),
            id: 43,
            ver: 1,
        });
        let events = c.drain_events();
        assert_eq!(
            events,
            vec![RealtimeEvent::ViewsChanged {
                table: "todos".into()
            }]
        );
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn listener_loop_exits_promptly_when_receiver_dropped() {
        let (tx, rx) = mpsc::channel(4);
        let handle = tokio::spawn(run_listener_loop(
            "postgres://127.0.0.1:1/nonexistent".to_string(),
            tx,
        ));
        // Drop the receiver right away (simulating WorkspaceView drop on window close).
        drop(rx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("listener loop should exit promptly once receiver is dropped")
            .expect("listener task should not panic");
    }
}
