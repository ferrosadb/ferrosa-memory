//! A private, temporary on-disk database per phase. Neither SQLite nor CPU
//! heavy pair comparisons run on a Tokio executor thread. A dropped reader
//! closes the bounded channel, allowing the producer to release its file.
use anyhow::Result;
use rusqlite::Connection;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Clone)]
pub(crate) struct ScratchDb(Arc<Mutex<Connection>>);
impl ScratchDb {
    pub async fn new(schema: &'static str) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            // An empty filename requests a delete-on-close temporary database.
            let conn = Connection::open("")?;
            conn.execute_batch(
                "PRAGMA temp_store=FILE; PRAGMA cache_size=-2048;
                PRAGMA cache_spill=ON; PRAGMA mmap_size=0; PRAGMA synchronous=OFF;",
            )?;
            conn.create_collation("turn_order", crate::document_chunking::natural_cmp)?;
            conn.execute_batch(schema)?;
            Ok(Self(Arc::new(Mutex::new(conn))))
        })
        .await?
    }
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn =
                db.0.lock()
                    .map_err(|_| anyhow::anyhow!("Dream scratch worker panicked"))?;
            work(&mut conn)
        })
        .await?
    }

    /// A query owns the connection until the last page has been sent. Never
    /// request another operation on this database while consuming its stream.
    pub fn stream<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection, &mpsc::Sender<Result<T>>) -> Result<()> + Send + 'static,
    ) -> mpsc::Receiver<Result<T>> {
        let (tx, rx) = mpsc::channel(1);
        let db = self.clone();
        tokio::spawn(async move {
            let writer = tx.clone();
            if let Err(e) = db.run(move |conn| work(conn, &writer)).await {
                crate::storage::send_stream_error(&tx, e).await;
            }
        });
        rx
    }
}

#[cfg(test)]
impl ScratchDb {
    pub(super) fn release_probe(&self) -> impl Fn() -> bool + use<> {
        let weak = Arc::downgrade(&self.0);
        move || weak.upgrade().is_none()
    }
}
