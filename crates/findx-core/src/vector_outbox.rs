use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use turbovec::IdMapIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistanceMetric {
    Cosine,
    L2,
    InnerProduct,
}

#[derive(Debug, Clone)]
pub struct VectorHit {
    pub chunk_id: u64,
    pub distance: f32,
}

/// Engine-agnostic ANN interface implemented by TurboVect in `findx-core`.
pub trait VectorIndex: Send + Sync {
    fn dimensions(&self) -> usize;
    fn upsert(&mut self, chunk_id: u64, vector: &[f32]) -> Result<(), String>;
    fn remove(&mut self, chunk_id: u64) -> Result<(), String>;
    fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<VectorHit>, String>;
    fn flush(&mut self) -> Result<(), String>;
}

/// Persistent TurboVec index implementing stable chunk-id keyed vector storage.
pub struct TurboVectIndex {
    index: IdMapIndex,
    index_path: PathBuf,
    dimensions: usize,
}

impl TurboVectIndex {
    pub fn open(index_path: impl AsRef<Path>, dimensions: usize) -> Result<Self, String> {
        if dimensions == 0 || dimensions % 8 != 0 {
            return Err(format!("Invalid TurboVec dimension: {dimensions}"));
        }

        let index_path = index_path.as_ref().to_path_buf();
        let index = if index_path.exists() {
            IdMapIndex::load(&index_path).map_err(|e| e.to_string())?
        } else {
            IdMapIndex::new(dimensions, 4).map_err(|e| format!("{e:?}"))?
        };

        Ok(Self {
            index,
            index_path,
            dimensions,
        })
    }
}

impl VectorIndex for TurboVectIndex {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn upsert(&mut self, chunk_id: u64, vector: &[f32]) -> Result<(), String> {
        self.remove(chunk_id)?;
        self.index
            .add_with_ids(vector, &[chunk_id])
            .map_err(|e| format!("{e:?}"))
    }

    fn remove(&mut self, chunk_id: u64) -> Result<(), String> {
        self.index.remove(chunk_id);
        Ok(())
    }

    fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<VectorHit>, String> {
        let (scores, ids) = self.index.search(query, top_k);
        Ok(scores
            .into_iter()
            .zip(ids)
            .map(|(distance, chunk_id)| VectorHit { chunk_id, distance })
            .collect())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.index
            .sync(&self.index_path)
            .map_err(|e| e.to_string())
    }
}

/// Drains `target_store = 'turbovect'` delete_vector operations idempotently.
pub fn drain_turbovect_outbox(
    writer_conn: &Connection,
    indexes: &mut HashMap<i64, Box<dyn VectorIndex>>,
    batch_limit: usize,
) -> Result<usize, String> {
    let mut stmt = writer_conn
        .prepare_cached(
            "SELECT id, entity_id, model_id, seq
             FROM pending_store_ops
             WHERE target_store = 'turbovect'
             ORDER BY id ASC
             LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;

    let ops: Vec<(i64, i64, i64, i64)> = stmt
        .query_map(params![batch_limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;

    if ops.is_empty() {
        return Ok(0);
    }

    let mut dirty_models = HashSet::new();
    for (_, chunk_id, model_id, _) in &ops {
        if let Some(idx) = indexes.get_mut(model_id) {
            idx.remove(*chunk_id as u64)?;
            dirty_models.insert(*model_id);
        }
    }

    // Flush TurboVect segments to disk BEFORE deleting SQLite outbox rows
    for model_id in dirty_models {
        if let Some(idx) = indexes.get_mut(&model_id) {
            idx.flush()?;
        }
    }

    let tx = writer_conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut del_stmt = tx
            .prepare_cached("DELETE FROM pending_store_ops WHERE id = ?1 AND seq = ?2")
            .map_err(|e| e.to_string())?;
        // seq guard: a row re-enqueued mid-drain survives.
        for (op_id, _, _, seq) in &ops {
            del_stmt.execute(params![op_id, seq]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(ops.len())
}

/// Embeds pending chunks for a model profile: writes & flushes TurboVect first, then commits SQLite.
pub fn commit_embedding_batch(
    writer_conn: &Connection,
    model_id: i64,
    index: &mut dyn VectorIndex,
    batch: &[(i64, Vec<f32>)],
    now_ms: i64,
) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }

    for (chunk_id, vec) in batch {
        if vec.len() != index.dimensions() {
            return Err(format!(
                "Dimension mismatch for model {model_id}: expected {}, got {}",
                index.dimensions(),
                vec.len()
            ));
        }
        // `upsert` already removes any prior vector for `chunk_id` before inserting.
        index.upsert(*chunk_id as u64, vec)?;
    }

    // Durable TurboVect flush precedes SQLite state transition
    index.flush()?;

    let tx = writer_conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut upd = tx
            .prepare_cached(
                "UPDATE chunk_embeddings
                 SET status = 'embedded', embedded_at_ms = ?1, error_message = NULL
                 WHERE model_id = ?2 AND chunk_id = ?3",
            )
            .map_err(|e| e.to_string())?;
        for (chunk_id, _) in batch {
            upd.execute(params![now_ms, model_id, chunk_id])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(())
}
