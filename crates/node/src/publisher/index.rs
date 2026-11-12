//! Rebuildable disk index of the durable publisher event log. Historical bodies
//! stay in SQLite; normal startup reads only the log tail and queued sigils.
use super::*;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;

const WATCHED_QUERY: &str =
    "SELECT bid,body,handles FROM batches WHERE ingested=0 OR on_chain=0 ORDER BY id";
const CARRIED_QUERY: &str =
    "SELECT body FROM batches JOIN carriers ON carriers.batch=batches.id WHERE carriers.handle=?";
const RECONCILE_ABOVE_QUERY: &str = "SELECT EXISTS(SELECT 1 FROM batches WHERE max_landing>?)";
const RECONCILE_ANY_QUERY: &str =
    "SELECT EXISTS(SELECT 1 FROM batches WHERE max_landing IS NOT NULL)";

pub(super) struct Index(Connection);
fn io<T>(result: rusqlite::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::other(format!("publisher index: {e}")))
}
// JSON object member order is not part of a DA handle's value. Sorting
// recursively also keeps keys stable if serde_json enables preserve_order.
fn carrier_key(handle: &impl Serialize) -> io::Result<String> {
    fn ordered(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(object) => {
                let mut entries: Vec<_> = object.into_iter().collect();
                entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                serde_json::Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, ordered(value)))
                        .collect(),
                )
            }
            serde_json::Value::Array(array) => {
                serde_json::Value::Array(array.into_iter().map(ordered).collect())
            }
            scalar => scalar,
        }
    }
    let value = serde_json::to_value(handle).map_err(io::Error::other)?;
    serde_json::to_string(&ordered(value)).map_err(io::Error::other)
}

impl Index {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let mut db = io(Connection::open(dir.join("publisher-index.sqlite")))?;
        let version: u32 = io(db.query_row("PRAGMA user_version", [], |r| r.get(0)))?;
        if version > 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported publisher index schema",
            ));
        }
        io(db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS progress (id INTEGER PRIMARY KEY CHECK(id=1), offset INTEGER NOT NULL);
            INSERT OR IGNORE INTO progress VALUES (1,0);
            CREATE TABLE IF NOT EXISTS blocks (ordinal INTEGER PRIMARY KEY, body BLOB NOT NULL, batch TEXT);
            CREATE INDEX IF NOT EXISTS unposted ON blocks(batch,ordinal);
            CREATE TABLE IF NOT EXISTS sigils (body BLOB PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS batches (id INTEGER PRIMARY KEY, bid TEXT UNIQUE, body BLOB, handles TEXT NOT NULL DEFAULT '[]', landed TEXT NOT NULL DEFAULT '[]', ingested INTEGER NOT NULL DEFAULT 0, on_chain INTEGER NOT NULL DEFAULT 1);
            CREATE INDEX IF NOT EXISTS watched_active ON batches(id) WHERE ingested=0 OR on_chain=0;
            CREATE TABLE IF NOT EXISTS carriers(handle TEXT PRIMARY KEY, batch INTEGER NOT NULL);"))?;
        if version < 3 {
            let tx = io(db.transaction())?;
            // Legacy keys preserved a serializer's property order. Rebuild
            // just the handle metadata once, without loading batch bodies.
            io(tx.execute("DELETE FROM carriers", []))?;
            {
                let mut statement = io(tx.prepare("SELECT id,handles FROM batches ORDER BY id"))?;
                let mut rows = io(statement.query([]))?;
                while let Some(row) = io(rows.next())? {
                    let batch: i64 = io(row.get(0))?;
                    let handles: String = io(row.get(1))?;
                    let handles: Vec<serde_json::Value> =
                        serde_json::from_str(&handles).map_err(io::Error::other)?;
                    for handle in handles {
                        io(tx.execute(
                            "INSERT OR REPLACE INTO carriers(handle,batch) VALUES (?,?)",
                            params![carrier_key(&handle)?, batch],
                        ))?;
                    }
                }
            }
            if version < 2 {
                io(tx.execute_batch(
                    "ALTER TABLE batches ADD COLUMN max_landing INTEGER;
                    UPDATE batches SET max_landing=(SELECT MAX(value) FROM json_each(landed));",
                ))?;
            }
            io(tx.execute_batch("PRAGMA user_version=3;"))?;
            io(tx.commit())?;
        }
        io(db.execute_batch("CREATE INDEX IF NOT EXISTS landed_height ON batches(max_landing) WHERE max_landing IS NOT NULL;"))?;
        Ok(Self(db))
    }
    pub fn offset(&self) -> io::Result<u64> {
        io(self
            .0
            .query_row("SELECT offset FROM progress", [], |r| r.get(0)))
    }
    pub fn apply<H: Serialize + DeserializeOwned>(
        &mut self,
        event: Event<H>,
        offset: u64,
    ) -> io::Result<()> {
        let tx = io(self.0.transaction())?;
        match event {
            Event::Sequenced { block } => {
                let bytes =
                    hex::decode(block).map_err(|_| io::Error::other("bad logged block hex"))?;
                let block =
                    L2Block::decode(&bytes).ok_or_else(|| io::Error::other("bad logged block"))?;
                let held: Option<Vec<u8>> = io(tx
                    .query_row(
                        "SELECT body FROM blocks WHERE ordinal=?",
                        [block.ordinal],
                        |r| r.get(0),
                    )
                    .optional())?;
                if held.as_ref().is_some_and(|held| held != &bytes) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "conflicting signed ordinal in publisher log",
                    ));
                }
                io(tx.execute(
                    "INSERT OR IGNORE INTO blocks(ordinal,body) VALUES (?,?)",
                    params![block.ordinal, bytes],
                ))?;
                for sigil in block.sigils {
                    io(tx.execute(
                        "INSERT OR IGNORE INTO sigils VALUES (?)",
                        [sigil.canonical_bytes().as_slice()],
                    ))?;
                }
            }
            Event::Published { bytes } => {
                let bytes =
                    hex::decode(bytes).map_err(|_| io::Error::other("bad logged batch hex"))?;
                let batch =
                    Batch::decode(&bytes).ok_or_else(|| io::Error::other("bad logged batch"))?;
                let bid = hex::encode(hash_bytes(&bytes));
                for block in batch.blocks {
                    let held: Option<Vec<u8>> = io(tx
                        .query_row(
                            "SELECT body FROM blocks WHERE ordinal=?",
                            [block.ordinal],
                            |r| r.get(0),
                        )
                        .optional())?;
                    if held.as_deref() != Some(block.encode().as_slice()) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "batch missing or conflicting sequenced record",
                        ));
                    }
                    io(tx.execute(
                        "UPDATE blocks SET batch=? WHERE ordinal=?",
                        params![bid, block.ordinal],
                    ))?;
                }
                io(tx.execute(
                    "INSERT INTO batches(bid,body) VALUES (?,?)",
                    params![bid, bytes],
                ))?;
            }
            Event::Broadcast { bid, handle } => {
                let held: Option<String> = io(tx
                    .query_row("SELECT handles FROM batches WHERE bid=?", [&bid], |r| {
                        r.get(0)
                    })
                    .optional())?;
                if let Some(held) = held {
                    let mut handles: Vec<H> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    let encoded = carrier_key(&handle)?;
                    io(tx.execute("INSERT OR REPLACE INTO carriers(handle,batch) SELECT ?,id FROM batches WHERE bid=?", params![encoded,bid]))?;
                    handles.push(handle);
                    io(tx.execute(
                        "UPDATE batches SET handles=? WHERE bid=?",
                        params![
                            serde_json::to_string(&handles).map_err(io::Error::other)?,
                            bid
                        ],
                    ))?;
                }
            }
            Event::Landed { bid, height } => {
                let held: Option<String> = io(tx
                    .query_row("SELECT landed FROM batches WHERE bid=?", [&bid], |r| {
                        r.get(0)
                    })
                    .optional())?;
                if let Some(held) = held {
                    let mut landed: Vec<u32> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    landed.push(height);
                    io(tx.execute(
                        "UPDATE batches SET landed=?,max_landing=?,on_chain=1 WHERE bid=?",
                        params![
                            serde_json::to_string(&landed).map_err(io::Error::other)?,
                            landed.iter().max().copied(),
                            bid
                        ],
                    ))?;
                }
            }
            Event::Ingested { bid } => {
                io(tx.execute("UPDATE batches SET ingested=1 WHERE bid=?", [bid]))?;
            }
            Event::Reorg { fork }
            | Event::Reconciled {
                through: Some(fork),
            } => {
                // Only recent landings can change during a resumable reorg;
                // the SQL predicate avoids loading historical batch bodies.
                let rows = {
                    let mut stmt =
                        io(tx.prepare("SELECT bid,landed FROM batches WHERE max_landing>?"))?;
                    let rows = io(stmt.query_map([fork], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }))?;
                    io(rows.collect::<rusqlite::Result<Vec<_>>>())?
                };
                for (bid, held) in rows {
                    let mut landed: Vec<u32> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    landed.retain(|height| *height <= fork);
                    io(tx.execute(
                        "UPDATE batches SET landed=?,max_landing=?,on_chain=? WHERE bid=?",
                        params![
                            serde_json::to_string(&landed).map_err(io::Error::other)?,
                            landed.iter().max().copied(),
                            !landed.is_empty(),
                            bid
                        ],
                    ))?;
                }
            }
            Event::Reconciled { through: None } => {
                io(tx.execute(
                    "UPDATE batches SET landed='[]',max_landing=NULL,on_chain=0 WHERE max_landing IS NOT NULL",
                    [],
                ))?;
            }
        }
        io(tx.execute("UPDATE progress SET offset=?", [offset]))?;
        io(tx.commit())
    }
    pub fn count(&self) -> u64 {
        self.0
            .query_row("SELECT COALESCE(MAX(ordinal),0) FROM blocks", [], |r| {
                r.get(0)
            })
            .expect("publisher index count")
    }
    pub fn block(&self, ordinal: u64) -> Option<L2Block> {
        let bytes: Option<Vec<u8>> = self
            .0
            .query_row("SELECT body FROM blocks WHERE ordinal=?", [ordinal], |r| {
                r.get(0)
            })
            .optional()
            .expect("publisher block lookup");
        bytes.and_then(|bytes| L2Block::decode(&bytes))
    }
    pub fn queued(&self, sigil: &Sigil) -> bool {
        !self
            .0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sigils WHERE body=?)",
                [sigil.canonical_bytes().as_slice()],
                |r| r.get::<_, bool>(0),
            )
            .expect("publisher sigil lookup")
    }
    pub fn in_flight(&self) -> bool {
        self.0
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM batches WHERE ingested=0)",
                [],
                |r| r.get(0),
            )
            .expect("publisher flight lookup")
    }
    pub fn unposted(&self) -> Vec<L2Block> {
        let mut stmt = self
            .0
            .prepare("SELECT body FROM blocks WHERE batch IS NULL ORDER BY ordinal LIMIT 2048")
            .expect("publisher unposted query");
        let mut blocks = Vec::new();
        let mut bytes = 3;
        let mut rows = stmt.query([]).expect("publisher unposted rows");
        while let Some(row) = rows.next().expect("publisher unposted read") {
            let body: Vec<u8> = row.get(0).expect("publisher unposted body");
            if bytes + body.len() > MAX_BATCH_BYTES && !blocks.is_empty() {
                break;
            }
            bytes += body.len();
            blocks.push(L2Block::decode(&body).expect("indexed block"));
        }
        blocks
    }
    pub fn listing<H: DeserializeOwned>(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> Vec<SequencedBlock<H>> {
        let mut stmt = self.0.prepare("SELECT b.body,p.handles,p.landed,p.ingested,p.on_chain FROM blocks b LEFT JOIN batches p ON b.batch=p.bid WHERE ordinal<? ORDER BY ordinal DESC LIMIT ?").expect("publisher page query");
        let mut rows = stmt
            .query(params![
                before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64),
                (limit as u64).min(i64::MAX as u64)
            ])
            .expect("publisher page rows");
        let mut page = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next().expect("publisher page read") {
            let body: Vec<u8> = row.get(0).expect("publisher page body");
            if bytes + body.len() > MAX_BATCH_BYTES && !page.is_empty() {
                break;
            }
            bytes += body.len();
            let handles: Option<String> = row.get(1).expect("publisher page handles");
            let posting = if let Some(handles) = handles {
                let handles = serde_json::from_str(&handles).expect("indexed handles");
                let landed: Vec<u32> =
                    serde_json::from_str(&row.get::<_, String>(2).expect("landed"))
                        .expect("indexed heights");
                if row.get::<_, bool>(3).expect("ingested")
                    && row.get::<_, bool>(4).expect("on chain")
                    && !landed.is_empty()
                {
                    Posting::Landed {
                        handles,
                        height: *landed.last().expect("nonempty"),
                    }
                } else {
                    Posting::Posted { handles }
                }
            } else {
                Posting::Sequenced
            };
            page.push(SequencedBlock {
                block: L2Block::decode(&body).expect("indexed block"),
                posting,
            });
        }
        page
    }
    pub fn watched<H: DeserializeOwned>(&self) -> Vec<(Digest, Vec<u8>, Vec<H>)> {
        let mut stmt = self
            .0
            .prepare(WATCHED_QUERY)
            .expect("publisher watched query");
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .expect("watched rows")
        .map(|row| {
            let (bid, body, handles) = row.expect("watched row");
            (
                hex::decode(bid).expect("bid").try_into().expect("digest"),
                body,
                serde_json::from_str(&handles).expect("handles"),
            )
        })
        .collect()
    }
    pub fn ingested(&self, bid: Digest) -> Option<bool> {
        self.0
            .query_row(
                "SELECT ingested FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup")
    }
    pub fn needs_reconcile(&self, through: Option<u32>) -> io::Result<bool> {
        match through {
            Some(height) => io(self
                .0
                .query_row(RECONCILE_ABOVE_QUERY, [height], |r| r.get(0))),
            None => io(self.0.query_row(RECONCILE_ANY_QUERY, [], |r| r.get(0))),
        }
    }
    pub fn carried<H: Serialize>(&self, handle: &H) -> Option<Vec<u8>> {
        let handle = carrier_key(handle).expect("DA handles serialize");
        self.0
            .query_row(CARRIED_QUERY, [handle], |r| r.get(0))
            .optional()
            .expect("indexed carrier lookup")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryHandle;

    fn legacy_index(tag: &str, version: u32) -> (std::path::PathBuf, String, MemoryHandle) {
        let dir = std::env::temp_dir().join(format!(
            "glass-publisher-index-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("publisher-index.sqlite")).unwrap();
        // This is the old schema, including its superseded non-partial index.
        db.execute_batch("CREATE TABLE batches (id INTEGER PRIMARY KEY, bid TEXT UNIQUE, body BLOB, handles TEXT NOT NULL DEFAULT '[]', landed TEXT NOT NULL DEFAULT '[]', ingested INTEGER NOT NULL DEFAULT 0, on_chain INTEGER NOT NULL DEFAULT 1);
            CREATE INDEX watched ON batches(ingested,on_chain);
            CREATE TABLE carriers(handle TEXT PRIMARY KEY, batch INTEGER NOT NULL);").unwrap();
        let string_handle = "txid containing \\\"quotes\\\" and Unicode 硬币".to_string();
        let object_handle = MemoryHandle {
            height: 42,
            hash: [9; 32],
        };
        let handles = [
            serde_json::to_string(&vec![string_handle.clone()]).unwrap(),
            serde_json::to_string(&vec![object_handle]).unwrap(),
            serde_json::to_string(&vec![string_handle.clone()]).unwrap(),
        ];
        for (i, (handles, landed)) in handles.iter().zip(["[10,3]", "[]", "[4]"]).enumerate() {
            db.execute("INSERT INTO batches(id,bid,body,handles,landed,ingested,on_chain) VALUES (?,?,?,?,?,1,1)",
                params![i + 1, hex::encode([i as u8;32]), vec![i as u8], handles, landed]).unwrap();
        }
        if version >= 1 {
            // Version 1 already maintained carrier keys on each broadcast.
            for (handle, batch) in [
                (serde_json::to_string(&string_handle).unwrap(), 3),
                (serde_json::to_string(&object_handle).unwrap(), 2),
            ] {
                db.execute("INSERT INTO carriers VALUES (?,?)", params![handle, batch])
                    .unwrap();
            }
        }
        if version >= 2 {
            db.execute_batch("ALTER TABLE batches ADD COLUMN max_landing INTEGER; UPDATE batches SET max_landing=(SELECT MAX(value) FROM json_each(landed));").unwrap();
        }
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        (dir, string_handle, object_handle)
    }

    fn plan(db: &Connection, query: &str, parameters: impl rusqlite::Params) -> Vec<String> {
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap();
        statement
            .query_map(parameters, |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn legacy_schema_migration_backfills_string_and_object_carriers_and_landing_maxima() {
        for version in [0, 1, 2] {
            let (dir, string_handle, object_handle) =
                legacy_index(&format!("migration-{version}"), version);
            let index = Index::open(&dir).unwrap();
            assert_eq!(
                index.carried(&string_handle),
                Some(vec![2]),
                "latest batch wins a duplicate handle"
            );
            assert_eq!(
                index.carried(&object_handle),
                Some(vec![1]),
                "object field order must match serialized DA handles"
            );
            assert!(index.carried(&"missing transaction").is_none());
            assert_eq!(
                index
                    .0
                    .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                    .unwrap(),
                3
            );
            assert_eq!(
                index
                    .0
                    .query_row("SELECT max_landing FROM batches WHERE id=1", [], |r| r
                        .get::<_, u32>(0))
                    .unwrap(),
                10,
                "use actual max, not last array element"
            );
            assert_eq!(
                index
                    .0
                    .query_row("SELECT max_landing FROM batches WHERE id=2", [], |r| r
                        .get::<_, Option<
                        u32,
                    >>(
                        0
                    ))
                    .unwrap(),
                None
            );
            assert_eq!(
                index
                    .0
                    .query_row("SELECT COUNT(*) FROM carriers", [], |r| r.get::<_, u32>(0))
                    .unwrap(),
                2
            );
            drop(index);
            let reopened = Index::open(&dir).unwrap();
            assert_eq!(reopened.carried(&string_handle), Some(vec![2]));
            assert_eq!(reopened.carried(&object_handle), Some(vec![1]));
            drop(reopened);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn carrier_keys_ignore_recursive_object_member_order_on_broadcast_and_migration() {
        #[derive(Serialize)]
        struct Left {
            z: u32,
            a: u32,
        }
        #[derive(Serialize)]
        struct Right {
            a: u32,
            z: u32,
        }
        let left = Left { z: 2, a: 1 };
        let right = Right { a: 1, z: 2 };
        assert_ne!(
            serde_json::to_string(&left).unwrap(),
            serde_json::to_string(&right).unwrap()
        );
        assert_eq!(carrier_key(&left).unwrap(), carrier_key(&right).unwrap());
        let (dir, _, _) = legacy_index("canonical-carriers", 2);
        let db = Connection::open(dir.join("publisher-index.sqlite")).unwrap();
        db.execute(
            "INSERT INTO batches(id,bid,body,handles) VALUES (4,?,X'04',?)",
            params![
                hex::encode([4; 32]),
                format!("[{}]", serde_json::to_string(&left).unwrap())
            ],
        )
        .unwrap();
        drop(db);
        let mut index = Index::open(&dir).unwrap();
        assert_eq!(
            index.carried(&right),
            Some(vec![4]),
            "migrate property order before indexed lookup"
        );
        let first: std::collections::HashMap<String, serde_json::Value> = [
            ("nested".into(), serde_json::json!({"z":2,"a":1})),
            ("array".into(), serde_json::json!([{"q":4,"b":3}])),
        ]
        .into_iter()
        .collect();
        let second: std::collections::HashMap<String, serde_json::Value> = first
            .iter()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(first, second);
        index
            .apply::<std::collections::HashMap<String, serde_json::Value>>(
                Event::Broadcast {
                    bid: hex::encode([4; 32]),
                    handle: first,
                },
                1,
            )
            .unwrap();
        assert_eq!(
            index.carried(&second),
            Some(vec![4]),
            "broadcast and lookup share canonical object keys"
        );
        drop(index);
        let reopened = Index::open(&dir).unwrap();
        assert_eq!(reopened.carried(&second), Some(vec![4]));
        assert_eq!(reopened.carried(&right), Some(vec![4]));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn production_hot_queries_use_carrier_active_and_landing_indexes() {
        let (dir, string_handle, _) = legacy_index("query-plans", 0);
        let index = Index::open(&dir).unwrap();
        // These constants are the exact SQL used by carried(), watched(), and
        // needs_reconcile(), so changing a production query changes this test.
        let carried = plan(
            &index.0,
            CARRIED_QUERY,
            [serde_json::to_string(&string_handle).unwrap()],
        );
        assert!(
            carried
                .iter()
                .any(|p| p.contains("SEARCH carriers") && p.contains("handle=?")),
            "{carried:?}"
        );
        assert!(
            carried
                .iter()
                .any(|p| p.contains("SEARCH batches USING INTEGER PRIMARY KEY")),
            "{carried:?}"
        );
        assert!(!carried.iter().any(|p| p.contains("SCAN")), "{carried:?}");
        let watched = plan(&index.0, WATCHED_QUERY, []);
        assert!(
            watched
                .iter()
                .any(|p| p.contains("USING INDEX watched_active")),
            "{watched:?}"
        );
        assert!(
            !watched.iter().any(|p| p.contains("TEMP B-TREE")),
            "{watched:?}"
        );
        let above = plan(&index.0, RECONCILE_ABOVE_QUERY, [10]);
        assert!(
            above
                .iter()
                .any(|p| p.contains("SEARCH batches") && p.contains("landed_height")),
            "{above:?}"
        );
        let any = plan(&index.0, RECONCILE_ANY_QUERY, []);
        assert!(any.iter().any(|p| p.contains("landed_height")), "{any:?}");
        assert!(index.watched::<serde_json::Value>().is_empty());
        index
            .0
            .execute("UPDATE batches SET ingested=0 WHERE id=2", [])
            .unwrap();
        let active = index.watched::<serde_json::Value>();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, vec![1]);
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn out_of_order_landings_and_reconciliation_maintain_the_indexed_maximum() {
        let (dir, _, _) = legacy_index("reconcile-max", 0);
        let mut index = Index::open(&dir).unwrap();
        let bid = hex::encode([0; 32]);
        index
            .apply::<String>(
                Event::Landed {
                    bid: bid.clone(),
                    height: 8,
                },
                1,
            )
            .unwrap();
        assert!(
            index.needs_reconcile(Some(8)).unwrap(),
            "older high landing still matters"
        );
        index
            .apply::<String>(Event::Reconciled { through: Some(8) }, 2)
            .unwrap();
        assert!(!index.needs_reconcile(Some(8)).unwrap());
        assert!(index.needs_reconcile(Some(7)).unwrap());
        index.apply::<String>(Event::Reorg { fork: 4 }, 3).unwrap();
        assert_eq!(
            index
                .0
                .query_row("SELECT max_landing FROM batches WHERE bid=?", [&bid], |r| r
                    .get::<_, Option<u32>>(0))
                .unwrap(),
            Some(3)
        );
        assert!(!index.needs_reconcile(Some(4)).unwrap());
        assert!(index.needs_reconcile(None).unwrap());
        index
            .apply::<String>(Event::Reconciled { through: None }, 4)
            .unwrap();
        assert!(!index.needs_reconcile(None).unwrap());
        assert_eq!(
            index.watched::<serde_json::Value>().len(),
            2,
            "only batches losing known landings are watched"
        );
        drop(index);
        let reopened = Index::open(&dir).unwrap();
        assert!(!reopened.needs_reconcile(None).unwrap());
        assert_eq!(reopened.offset().unwrap(), 4);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
