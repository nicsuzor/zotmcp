//! Compact `int8` uniform scalar quantized vector store (`vectors.sq8`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{Result, ZotError};

/// 8-byte binary magic header for `vectors.sq8`.
pub const SQ8_MAGIC: &[u8; 8] = b"ZSQ8\x00\x01\x00\x00";
const HEADER_BYTES: usize = 8 + 4; // magic (8) + dim (u32 LE)

/// Quantized vector record persisted in `vectors.sq8`.
#[derive(Debug, Clone)]
pub struct Sq8Record {
    pub chunk_id: i64,
    pub min_val: f32,
    pub scale: f32,
    pub qbytes: Vec<i8>,
    sum_q_shifted: f32,
    dequant_norm: f32,
}

impl Sq8Record {
    /// Uniformly quantize an `f32` embedding vector into `int8` (`[-127, 127]`).
    pub fn quantize(chunk_id: i64, vec: &[f32]) -> Result<Self> {
        if vec.is_empty() {
            return Err(ZotError::VectorStore(
                "cannot quantize empty vector".to_string(),
            ));
        }
        let mut min_val = f32::INFINITY;
        let mut max_val = f32::NEG_INFINITY;
        for &v in vec {
            if !v.is_finite() {
                return Err(ZotError::VectorStore(
                    "vector contains non-finite value".to_string(),
                ));
            }
            if v < min_val {
                min_val = v;
            }
            if v > max_val {
                max_val = v;
            }
        }

        let span = max_val - min_val;
        let scale = if span <= 1e-12 { 0.0 } else { span / 254.0 };
        let mut qbytes = Vec::with_capacity(vec.len());
        if scale == 0.0 {
            qbytes.resize(vec.len(), 0i8);
        } else {
            let inv_scale = 1.0 / scale;
            for &v in vec {
                let q = ((v - min_val) * inv_scale - 127.0)
                    .round()
                    .clamp(-127.0, 127.0) as i8;
                qbytes.push(q);
            }
        }

        Ok(Self::from_parts(chunk_id, min_val, scale, qbytes))
    }

    fn from_parts(chunk_id: i64, min_val: f32, scale: f32, qbytes: Vec<i8>) -> Self {
        let mut sum_q_shifted = 0.0_f32;
        let mut norm_sq = 0.0_f32;
        for &q in &qbytes {
            let shifted = f32::from(q) + 127.0;
            sum_q_shifted += shifted;
            let x = min_val + shifted * scale;
            norm_sq += x * x;
        }
        let _ = sum_q_shifted;
        Self {
            chunk_id,
            min_val,
            scale,
            qbytes,
            sum_q_shifted,
            dequant_norm: norm_sq.sqrt(),
        }
    }

    /// Reconstruct approximate `f32` embedding vector.
    pub fn dequantize(&self) -> Vec<f32> {
        self.qbytes
            .iter()
            .map(|&q| self.min_val + (f32::from(q) + 127.0) * self.scale)
            .collect()
    }

    /// Compute cosine similarity against a query vector (with precomputed query sum & norm).
    #[inline]
    fn cosine_with_precomputed(&self, query: &[f32], query_sum: f32, query_norm: f32) -> f32 {
        if self.dequant_norm == 0.0 || query_norm == 0.0 {
            return 0.0;
        }
        let mut q_dot = 0.0_f32;
        for (&qb, &qv) in self.qbytes.iter().zip(query.iter()) {
            q_dot += f32::from(qb) * qv;
        }
        // dot(x_hat, query) = (min_val + 127 * scale) * sum(query) + scale * sum(qb * query)
        let dot = (self.min_val + 127.0 * self.scale) * query_sum + self.scale * q_dot;
        let _ = self.sum_q_shifted;
        (dot / (self.dequant_norm * query_norm)).clamp(-1.0, 1.0)
    }
}

/// In-memory + on-disk `vectors.sq8` store with atomic append/compact and cosine search.
#[derive(Debug)]
pub struct VectorStore {
    path: Option<PathBuf>,
    dim: usize,
    records: Vec<Option<Sq8Record>>,
    index_by_chunk: HashMap<i64, usize>,
    dead_slots: usize,
}

impl VectorStore {
    /// Create an empty in-memory-only vector store (for tests).
    pub fn in_memory(dim: usize) -> Result<Self> {
        if dim == 0 {
            return Err(ZotError::VectorStore("vector dim must be > 0".to_string()));
        }
        Ok(Self {
            path: None,
            dim,
            records: Vec::new(),
            index_by_chunk: HashMap::new(),
            dead_slots: 0,
        })
    }

    /// Open an existing `vectors.sq8` file or initialize a new one with dimension `dim`.
    pub fn open_or_create(path: impl AsRef<Path>, dim: usize) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if path.exists() {
            let meta = fs::metadata(&path)?;
            if meta.len() > 0 {
                let store = Self::load(&path)?;
                if dim > 0 && store.dim != dim {
                    return Err(ZotError::VectorStore(format!(
                        "vector store dimension mismatch: file has {}, config specifies {}",
                        store.dim, dim
                    )));
                }
                return Ok(store);
            }
        }
        if dim == 0 {
            return Err(ZotError::VectorStore("vector dim must be > 0".to_string()));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let store = Self {
            path: Some(path),
            dim,
            records: Vec::new(),
            index_by_chunk: HashMap::new(),
            dead_slots: 0,
        };
        store.write_atomic(&[])?;
        Ok(store)
    }

    /// Load a `vectors.sq8` file from disk, validating magic, dimension, and record framing.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        let file_len = file.metadata()?.len() as usize;
        if file_len < HEADER_BYTES {
            return Err(ZotError::VectorStore(format!(
                "corrupt vectors.sq8 file (too short: {file_len} bytes)"
            )));
        }

        let mut reader = BufReader::new(file);
        let mut header = [0u8; HEADER_BYTES];
        reader.read_exact(&mut header)?;
        if &header[..8] != SQ8_MAGIC {
            return Err(ZotError::VectorStore(
                "invalid vectors.sq8 magic header".to_string(),
            ));
        }
        let dim = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        if dim == 0 {
            return Err(ZotError::VectorStore(
                "invalid vectors.sq8 dim=0".to_string(),
            ));
        }

        let record_len = 8 + 4 + 4 + dim;
        let payload_len = file_len - HEADER_BYTES;
        if !payload_len.is_multiple_of(record_len) {
            return Err(ZotError::VectorStore(format!(
                "corrupt vectors.sq8 payload size {payload_len} is not a multiple of record size {record_len}"
            )));
        }
        let count = payload_len / record_len;
        let mut records = Vec::with_capacity(count);
        let mut index_by_chunk = HashMap::with_capacity(count);
        let mut dead_slots = 0usize;

        let mut fixed = [0u8; 16];
        let mut raw_q = vec![0u8; dim];
        for _ in 0..count {
            reader.read_exact(&mut fixed)?;
            reader.read_exact(&mut raw_q)?;
            let chunk_id = i64::from_le_bytes(fixed[0..8].try_into().unwrap());
            let min_val = f32::from_le_bytes(fixed[8..12].try_into().unwrap());
            let scale = f32::from_le_bytes(fixed[12..16].try_into().unwrap());
            if !min_val.is_finite() || !scale.is_finite() {
                return Err(ZotError::VectorStore(format!(
                    "non-finite quantization metadata for chunk_id {chunk_id}"
                )));
            }
            let qbytes: Vec<i8> = raw_q.iter().map(|&b| b as i8).collect();
            let rec = Sq8Record::from_parts(chunk_id, min_val, scale, qbytes);
            if let Some(prev_idx) = index_by_chunk.insert(chunk_id, records.len()) {
                records[prev_idx] = None;
                dead_slots += 1;
            }
            records.push(Some(rec));
        }

        Ok(Self {
            path: Some(path),
            dim,
            records,
            index_by_chunk,
            dead_slots,
        })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.index_by_chunk.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index_by_chunk.is_empty()
    }

    pub fn dead_slots(&self) -> usize {
        self.dead_slots
    }

    /// Retrieve the dequantized vector for a `chunk_id` if present.
    pub fn get_vector(&self, chunk_id: i64) -> Option<Vec<f32>> {
        self.index_by_chunk
            .get(&chunk_id)
            .and_then(|&idx| self.records[idx].as_ref())
            .map(Sq8Record::dequantize)
    }

    /// Quantize and append a batch of `(chunk_id, embedding)` records durably.
    pub fn append_batch(&mut self, entries: &[(i64, Vec<f32>)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut quantized = Vec::with_capacity(entries.len());
        for (chunk_id, vec) in entries {
            if vec.len() != self.dim {
                return Err(ZotError::VectorStore(format!(
                    "embedding dimension mismatch for chunk {chunk_id}: expected {}, got {}",
                    self.dim,
                    vec.len()
                )));
            }
            quantized.push(Sq8Record::quantize(*chunk_id, vec)?);
        }

        if let Some(path) = &self.path {
            if !path.exists() || fs::metadata(path)?.len() == 0 {
                self.write_atomic(&quantized)?;
            } else {
                let mut file = OpenOptions::new().append(true).open(path)?;
                let mut buf = Vec::with_capacity(quantized.len() * (16 + self.dim));
                for rec in &quantized {
                    encode_record(rec, &mut buf);
                }
                file.write_all(&buf)?;
                file.sync_all()?;
            }
        }

        for rec in quantized {
            let chunk_id = rec.chunk_id;
            if let Some(prev_idx) = self.index_by_chunk.insert(chunk_id, self.records.len()) {
                self.records[prev_idx] = None;
                self.dead_slots += 1;
            }
            self.records.push(Some(rec));
        }

        Ok(())
    }

    /// Remove `chunk_id`s from the active index and compact disk storage when backed by a file.
    pub fn remove_chunk_ids(&mut self, chunk_ids: &[i64]) -> Result<usize> {
        let mut removed = 0usize;
        for &cid in chunk_ids {
            if let Some(idx) = self.index_by_chunk.remove(&cid) {
                self.records[idx] = None;
                self.dead_slots += 1;
                removed += 1;
            }
        }
        if removed > 0 && self.path.is_some() {
            self.compact()?;
        }
        Ok(removed)
    }

    /// Rewrite `vectors.sq8` atomically containing only live deduplicated records.
    pub fn compact(&mut self) -> Result<()> {
        let active: Vec<Sq8Record> = self.records.iter().filter_map(|opt| opt.clone()).collect();

        if self.path.is_some() {
            self.write_atomic(&active)?;
        }

        let mut new_index = HashMap::with_capacity(active.len());
        let mut new_records = Vec::with_capacity(active.len());
        for (idx, rec) in active.into_iter().enumerate() {
            new_index.insert(rec.chunk_id, idx);
            new_records.push(Some(rec));
        }
        self.records = new_records;
        self.index_by_chunk = new_index;
        self.dead_slots = 0;
        Ok(())
    }

    fn write_atomic(&self, records: &[Sq8Record]) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("vectors.sq8");
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

        {
            let tmp_file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(tmp_file);
            writer.write_all(SQ8_MAGIC)?;
            writer.write_all(&(self.dim as u32).to_le_bytes())?;
            let mut rec_buf = Vec::with_capacity(16 + self.dim);
            for rec in records {
                rec_buf.clear();
                encode_record(rec, &mut rec_buf);
                writer.write_all(&rec_buf)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Fast cosine similarity search across active quantized vectors.
    pub fn search(
        &self,
        query: &[f32],
        top_k: usize,
        allowed_chunk_ids: Option<&HashSet<i64>>,
    ) -> Result<Vec<(i64, f32)>> {
        if query.len() != self.dim {
            return Err(ZotError::VectorStore(format!(
                "query vector dimension mismatch: expected {}, got {}",
                self.dim,
                query.len()
            )));
        }
        if top_k == 0 || self.is_empty() {
            return Ok(Vec::new());
        }

        let mut query_sum = 0.0_f32;
        let mut query_norm_sq = 0.0_f32;
        for &v in query {
            if !v.is_finite() {
                return Err(ZotError::VectorStore(
                    "query vector contains non-finite value".to_string(),
                ));
            }
            query_sum += v;
            query_norm_sq += v * v;
        }
        let query_norm = query_norm_sq.sqrt();
        if query_norm == 0.0 {
            return Ok(Vec::new());
        }

        let mut scored: Vec<(i64, f32)> = if let Some(allowed) = allowed_chunk_ids {
            allowed
                .iter()
                .filter_map(|cid| self.index_by_chunk.get(cid))
                .filter_map(|&idx| self.records[idx].as_ref())
                .map(|rec| {
                    (
                        rec.chunk_id,
                        rec.cosine_with_precomputed(query, query_sum, query_norm),
                    )
                })
                .collect()
        } else {
            self.records
                .iter()
                .filter_map(|opt| opt.as_ref())
                .map(|rec| {
                    (
                        rec.chunk_id,
                        rec.cosine_with_precomputed(query, query_sum, query_norm),
                    )
                })
                .collect()
        };

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(top_k);
        Ok(scored)
    }
}

fn encode_record(rec: &Sq8Record, out: &mut Vec<u8>) {
    out.extend_from_slice(&rec.chunk_id.to_le_bytes());
    out.extend_from_slice(&rec.min_val.to_le_bytes());
    out.extend_from_slice(&rec.scale.to_le_bytes());
    for &b in &rec.qbytes {
        out.push(b as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sq8_roundtrip_append_compact_and_cosine_search() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vectors.sq8");
        let mut store = VectorStore::open_or_create(&path, 4).unwrap();

        let v1 = vec![1.0, 0.0, 0.0, 0.0];
        let v2 = vec![0.0, 1.0, 0.0, 0.0];
        let v3 = vec![0.9, 0.1, 0.0, 0.0];
        store
            .append_batch(&[(10, v1.clone()), (20, v2.clone()), (10, v3.clone())])
            .unwrap();

        assert_eq!(store.len(), 2);
        assert_eq!(store.dead_slots(), 1);

        let hits = store.search(&[1.0, 0.0, 0.0, 0.0], 2, None).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 10);
        assert!(hits[0].1 > 0.98);
        assert_eq!(hits[1].0, 20);
        assert!(hits[1].1 < 0.05);

        store.compact().unwrap();
        assert_eq!(store.dead_slots(), 0);
        assert_eq!(store.len(), 2);

        let reloaded = VectorStore::load(&path).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.dead_slots(), 0);
        let hits2 = reloaded.search(&[0.0, 1.0, 0.0, 0.0], 1, None).unwrap();
        assert_eq!(hits2[0].0, 20);
        assert!(hits2[0].1 > 0.99);

        let mut header = [0u8; 8];
        File::open(&path).unwrap().read_exact(&mut header).unwrap();
        assert_eq!(&header, SQ8_MAGIC);
    }

    #[test]
    fn sq8_delete_and_allowed_subset() {
        let mut store = VectorStore::in_memory(3).unwrap();
        store
            .append_batch(&[
                (1, vec![1.0, 0.0, 0.0]),
                (2, vec![0.8, 0.2, 0.0]),
                (3, vec![0.0, 0.0, 1.0]),
            ])
            .unwrap();

        let allowed: HashSet<i64> = [2, 3].into_iter().collect();
        let filtered = store.search(&[1.0, 0.0, 0.0], 5, Some(&allowed)).unwrap();
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].0, 2);

        store.remove_chunk_ids(&[2]).unwrap();
        assert_eq!(store.len(), 2);
        let hits = store.search(&[1.0, 0.0, 0.0], 5, None).unwrap();
        assert_eq!(hits[0].0, 1);
    }
}
