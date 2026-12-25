use super::{contains_credential, is_cjk, EventStore};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::new_id;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::Path,
    time::Duration,
};

const MAX_DOCUMENTS: usize = 2048;
const MAX_CHARS: usize = 500_000;
const MAX_TOTAL_CHARS: usize = 12_000_000;
const MAX_INDEX_BYTES: u64 = 128 * 1024 * 1024;
const CHUNK_CHARS: usize = 800;
const OVERLAP: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryDocument {
    pub id: String,
    pub source: String,
    pub source_sha256: String,
    pub imported_at: DateTime<Utc>,
    pub model_access: bool,
    pub chunk_count: usize,
    pub extracted_chars: usize,
    pub dense_indexed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryEmbeddingConfig {
    pub endpoint: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryHit {
    pub document_id: String,
    pub chunk_id: String,
    pub citation: String,
    pub source: String,
    pub source_sha256: String,
    pub imported_at: DateTime<Utc>,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct LibrarySearchResult {
    pub hits: Vec<LibraryHit>,
    pub dense_used: bool,
    pub embedding_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LibraryImportResult {
    pub document: LibraryDocument,
    pub changed: bool,
    pub embedding_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DocumentChunk {
    id: String,
    start_line: usize,
    end_line: usize,
    text: String,
    /// Local term-frequency sparse vector, with Chinese bigrams and words.
    terms: BTreeMap<String, u32>,
    #[serde(default)]
    dense: Option<Vec<f32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexedDocument {
    meta: LibraryDocument,
    chunks: Vec<DocumentChunk>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DocumentIndex {
    #[serde(default)]
    embedding: Option<LibraryEmbeddingConfig>,
    documents: Vec<IndexedDocument>,
}

pub fn library_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn safe_local_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() {
        bail!("知识库目录或索引不能使用链接");
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            bail!("知识库目录或索引不能使用重解析点");
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_file() && meta.nlink() > 1 {
            bail!("知识库索引不能使用硬链接");
        }
    }
    Ok(Some(meta))
}

pub(super) fn knowledge_file(store: &EventStore, name: &str) -> Result<std::path::PathBuf> {
    if !safe_local_metadata(&store.root_dir)?.is_some_and(|meta| meta.is_dir()) {
        bail!("知识库存储目录不可用");
    }
    let path = store.root_dir.join(name);
    if safe_local_metadata(&path)?.is_some_and(|meta| !meta.is_file()) {
        bail!("知识库索引不是普通文件");
    }
    Ok(path)
}

pub(super) fn knowledge_writer(store: &EventStore, name: &str) -> Result<File> {
    let path = knowledge_file(store, name)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

impl EventStore {
    fn read_library_index(&self) -> Result<DocumentIndex> {
        let path = knowledge_file(self, "document-library.json")?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(DocumentIndex::default()),
            Err(err) => return Err(err.into()),
        };
        if file.metadata()?.len() > MAX_INDEX_BYTES {
            bail!("知识库索引超过容量限制");
        }
        let mut bytes = Vec::new();
        file.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            bail!("知识库索引超过容量限制");
        }
        serde_json::from_slice(&bytes).context("知识库索引无法解析，原文件已保留")
    }

    fn write_library_index(&self, index: &DocumentIndex) -> Result<()> {
        let path = knowledge_file(self, "document-library.json")?;
        let bytes = serde_json::to_vec(index)?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            bail!("知识库索引超过容量限制");
        }
        crate::trace_recovery::replace_bytes(&path, &bytes)
    }

    pub fn library_documents(&self) -> Result<Vec<LibraryDocument>> {
        let mut entries = self
            .read_library_index()?
            .documents
            .into_iter()
            .map(|document| document.meta)
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.source.cmp(&right.source));
        Ok(entries)
    }

    pub fn library_embedding_config(&self) -> Result<Option<LibraryEmbeddingConfig>> {
        Ok(self.read_library_index()?.embedding)
    }

    /// Check the original byte digest before doing an expensive document extraction.
    pub fn current_library_import(
        &self,
        source: &str,
        sha256: &str,
        model_access: bool,
    ) -> Result<Option<LibraryDocument>> {
        validate_source(source)?;
        let index = self.read_library_index()?;
        Ok(index
            .documents
            .iter()
            .find(|doc| {
                source_key(&doc.meta.source) == source_key(source)
                    && doc.meta.source_sha256 == sha256
                    && doc.meta.model_access == model_access
                    && (index.embedding.is_none() || doc.meta.dense_indexed)
            })
            .map(|doc| doc.meta.clone()))
    }

    pub fn library_citation(
        &self,
        document_id: &str,
        chunk_id: &str,
    ) -> Result<Option<LibraryHit>> {
        let index = self.read_library_index()?;
        Ok(index
            .documents
            .iter()
            .find(|doc| doc.meta.id == document_id)
            .and_then(|doc| {
                doc.chunks
                    .iter()
                    .find(|chunk| chunk.id == chunk_id)
                    .map(|chunk| library_hit(&doc.meta, chunk, 0.0))
            }))
    }

    /// Explicit configuration of a loopback-only embedding service. A changed
    /// model invalidates old vectors; re-importing files refreshes them.
    pub fn set_library_embedding_config(
        &self,
        config: Option<LibraryEmbeddingConfig>,
    ) -> Result<()> {
        if let Some(config) = &config {
            validate_embedding_config(config)?;
        }
        let _lock = knowledge_writer(self, "document-library.lock")?;
        let mut index = self.read_library_index()?;
        if index.embedding != config {
            index.embedding = config;
            for document in &mut index.documents {
                document.meta.dense_indexed = false;
                for chunk in &mut document.chunks {
                    chunk.dense = None;
                }
            }
            self.write_library_index(&index)?;
        }
        Ok(())
    }

    pub fn delete_library_document(&self, id: &str, expected_sha256: &str) -> Result<bool> {
        let _lock = knowledge_writer(self, "document-library.lock")?;
        let mut index = self.read_library_index()?;
        let Some(position) = index.documents.iter().position(|doc| doc.meta.id == id) else {
            return Ok(false);
        };
        if index.documents[position].meta.source_sha256 != expected_sha256 {
            bail!("该文档索引已变化，请刷新后再删除");
        }
        index.documents.remove(position);
        self.write_library_index(&index)?;
        Ok(true)
    }

    pub fn set_library_model_access(
        &self,
        id: &str,
        expected_sha256: &str,
        model_access: bool,
    ) -> Result<LibraryDocument> {
        let _lock = knowledge_writer(self, "document-library.lock")?;
        let mut index = self.read_library_index()?;
        let doc = index
            .documents
            .iter_mut()
            .find(|doc| doc.meta.id == id)
            .context("未找到知识库文档")?;
        if doc.meta.source_sha256 != expected_sha256 {
            bail!("该文档索引已变化，请刷新后再授权");
        }
        doc.meta.model_access = model_access;
        let result = doc.meta.clone();
        self.write_library_index(&index)?;
        Ok(result)
    }

    /// Source bytes and extraction must be validated by the workspace importer.
    /// Only a normalized relative source path and a digest are persisted.
    pub async fn import_library_document(
        &self,
        source: &str,
        sha256: &str,
        text: &str,
        model_access: bool,
    ) -> Result<LibraryImportResult> {
        validate_source(source)?;
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("文档指纹无效");
        }
        let text = text.trim_start_matches('\u{feff}');
        let chars = text.chars().count();
        if text.trim().is_empty() || chars > MAX_CHARS {
            bail!("提取内容为空或超过 {MAX_CHARS} 字符限制");
        }
        if contains_credential(text) {
            bail!("文档可能含有凭据，知识库未保存该文档");
        }
        let index = self.read_library_index()?;
        let config = index.embedding.clone();
        let initial = index
            .documents
            .iter()
            .find(|doc| source_key(&doc.meta.source) == source_key(source));
        if let Some(existing) = initial {
            if existing.meta.source_sha256 == sha256
                && existing.meta.model_access == model_access
                && (config.is_none() || existing.meta.dense_indexed)
            {
                return Ok(LibraryImportResult {
                    document: existing.meta.clone(),
                    changed: false,
                    embedding_warning: None,
                });
            }
        }
        let mut chunks = split_document(text, sha256);
        let mut embedding_warning = None;
        if let Some(config) = &config {
            let inputs = chunks
                .iter()
                .map(|chunk| chunk.text.clone())
                .collect::<Vec<_>>();
            match embed_documents(config, &inputs).await {
                Ok(vectors) => {
                    for (chunk, vector) in chunks.iter_mut().zip(vectors) {
                        chunk.dense = Some(vector);
                    }
                }
                Err(_) => {
                    embedding_warning =
                        Some("本地向量服务不可用，已保存关键词与稀疏向量索引".into());
                }
            }
        }
        let dense_indexed = chunks.iter().all(|chunk| chunk.dense.is_some());
        let _lock = knowledge_writer(self, "document-library.lock")?;
        let mut index = self.read_library_index()?;
        if index.embedding != config {
            bail!("向量服务配置已变化，请重试导入");
        }
        let position = index
            .documents
            .iter()
            .position(|doc| source_key(&doc.meta.source) == source_key(source));
        if position.is_none() && index.documents.len() >= MAX_DOCUMENTS {
            bail!("知识库文档数量超过限制");
        }
        let other_chars: usize = index
            .documents
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != position)
            .map(|(_, doc)| doc.meta.extracted_chars)
            .sum();
        if chars + other_chars > MAX_TOTAL_CHARS {
            bail!("知识库文本总容量超过限制");
        }
        let id = position
            .map(|i| index.documents[i].meta.id.clone())
            .unwrap_or_else(|| new_id("doc"));
        let meta = LibraryDocument {
            id,
            source: source.to_owned(),
            source_sha256: sha256.to_owned(),
            imported_at: Utc::now(),
            model_access,
            chunk_count: chunks.len(),
            extracted_chars: chars,
            dense_indexed,
        };
        let document = IndexedDocument {
            meta: meta.clone(),
            chunks,
        };
        if let Some(position) = position {
            index.documents[position] = document;
        } else {
            index.documents.push(document);
        }
        self.write_library_index(&index)?;
        Ok(LibraryImportResult {
            document: meta,
            changed: true,
            embedding_warning,
        })
    }

    pub async fn search_library(
        &self,
        query: &str,
        limit: usize,
        only_model_access: bool,
    ) -> Result<LibrarySearchResult> {
        if query.trim().is_empty() || query.chars().count() > 500 {
            bail!("查询须为 1 至 500 字符");
        }
        let index = self.read_library_index()?;
        let mut warning = None;
        let mut vector = None;
        let dense_available = index
            .documents
            .iter()
            .any(|doc| doc.meta.dense_indexed && (!only_model_access || doc.meta.model_access));
        if dense_available {
            if let Some(config) = &index.embedding {
                match embed_documents(config, &[query.trim().to_owned()]).await {
                    Ok(mut vectors) => vector = vectors.pop(),
                    Err(_) => warning = Some("本地向量服务不可用，已使用关键词与稀疏向量".into()),
                }
            }
        }
        // Re-read after the optional I/O. Model permission and deletion take
        // effect immediately for any search whose result has not yet been read.
        let latest = self.read_library_index()?;
        if latest.embedding != index.embedding {
            vector = None;
            warning = Some("本地向量服务配置已变化，已使用关键词与稀疏向量".into());
        }
        Ok(rank_documents(
            &latest,
            query,
            limit.clamp(1, 20),
            only_model_access,
            vector,
            warning,
        ))
    }
}

fn validate_source(source: &str) -> Result<()> {
    if source.is_empty()
        || source.len() > 4096
        || source.contains(['\\', '\0', ':'])
        || source.split('/').any(|name| {
            name.is_empty()
                || name.starts_with('.')
                || name.ends_with(['.', ' '])
                || name.chars().any(|ch| ch.is_control())
        })
    {
        bail!("文档来源必须是工作区内的可见相对路径");
    }
    Ok(())
}

fn source_key(source: &str) -> String {
    #[cfg(windows)]
    {
        source.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        source.to_owned()
    }
}

fn frequencies(text: &str) -> BTreeMap<String, u32> {
    let mut terms = BTreeMap::new();
    let mut word = String::new();
    let mut previous = None;
    let flush = |word: &mut String, terms: &mut BTreeMap<String, u32>| {
        if !word.is_empty() && word.len() <= 120 {
            *terms.entry(std::mem::take(word)).or_default() += 1;
        } else {
            word.clear();
        }
    };
    for ch in text.to_lowercase().chars() {
        if is_cjk(ch) {
            flush(&mut word, &mut terms);
            *terms.entry(ch.to_string()).or_default() += 1;
            if let Some(prev) = previous {
                *terms.entry(format!("{prev}{ch}")).or_default() += 1;
            }
            previous = Some(ch);
        } else {
            previous = None;
            if ch.is_alphanumeric() {
                word.push(ch);
            } else {
                flush(&mut word, &mut terms);
            }
        }
    }
    flush(&mut word, &mut terms);
    terms
}

fn split_document(text: &str, hash: &str) -> Vec<DocumentChunk> {
    let chars = text.chars().collect::<Vec<_>>();
    let mut lines = Vec::with_capacity(chars.len());
    let mut line = 1;
    for ch in &chars {
        lines.push(line);
        if *ch == '\n' {
            line += 1;
        }
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = (start + CHUNK_CHARS).min(chars.len());
        if end < chars.len() {
            if let Some(offset) = chars[start + CHUNK_CHARS / 2..end]
                .iter()
                .rposition(|ch| *ch == '\n')
            {
                end = start + CHUNK_CHARS / 2 + offset + 1;
            }
        }
        let chunk_text: String = chars[start..end].iter().collect();
        if !chunk_text.trim().is_empty() {
            chunks.push(DocumentChunk {
                id: format!(
                    "{}-{}-{start}-{end}",
                    &hash[..16],
                    &library_digest(chunk_text.as_bytes())[..12]
                ),
                start_line: lines[start],
                end_line: lines[end - 1],
                terms: frequencies(&chunk_text),
                text: chunk_text,
                dense: None,
            });
        }
        if end == chars.len() {
            break;
        }
        start = end - OVERLAP;
    }
    chunks
}

fn rank_documents(
    index: &DocumentIndex,
    query: &str,
    limit: usize,
    only_model: bool,
    vector: Option<Vec<f32>>,
    warning: Option<String>,
) -> LibrarySearchResult {
    let query = query.trim().to_lowercase();
    let mut q_terms = frequencies(&query);
    if query.chars().count() > 1 {
        q_terms.retain(|term, _| term.chars().count() > 1 || !term.chars().all(is_cjk));
    }
    let corpus = index
        .documents
        .iter()
        .filter(|doc| !only_model || doc.meta.model_access)
        .flat_map(|doc| doc.chunks.iter().map(move |chunk| (&doc.meta, chunk)))
        .collect::<Vec<_>>();
    let n = corpus.len() as f32;
    if n == 0.0 {
        return LibrarySearchResult {
            hits: vec![],
            dense_used: false,
            embedding_warning: warning,
        };
    }
    let avg_len = (corpus
        .iter()
        .map(|(_, ch)| ch.terms.values().sum::<u32>() as f32)
        .sum::<f32>()
        / n)
        .max(1.0);
    let mut idfs = HashMap::new();
    for term in q_terms.keys() {
        let df = corpus
            .iter()
            .filter(|(_, chunk)| chunk.terms.contains_key(term))
            .count() as f32;
        idfs.insert(term.clone(), ((n - df + 0.5) / (df + 0.5) + 1.0).ln());
    }
    let q_norm = q_terms
        .values()
        .map(|tf| (1.0 + (*tf as f32).ln()).powi(2))
        .sum::<f32>()
        .sqrt()
        .max(1.0);
    let mut dense_used = false;
    let mut hits = Vec::new();
    for (doc, chunk) in corpus {
        let len = chunk.terms.values().sum::<u32>() as f32;
        let mut bm25 = 0.0;
        let mut dot = 0.0;
        let chunk_norm = chunk
            .terms
            .values()
            .map(|tf| (1.0 + (*tf as f32).ln()).powi(2))
            .sum::<f32>()
            .sqrt()
            .max(1.0);
        for (term, qtf) in &q_terms {
            let tf = chunk.terms.get(term).copied().unwrap_or(0) as f32;
            if tf > 0.0 {
                bm25 += idfs[term] * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * len / avg_len));
                dot += (1.0 + tf.ln()) * (1.0 + (*qtf as f32).ln());
            }
        }
        let sparse = dot / (q_norm * chunk_norm);
        let exact = chunk.text.to_lowercase().contains(&query)
            || doc.source.to_lowercase().contains(&query);
        let dense = match (&vector, &chunk.dense) {
            (Some(q), Some(v)) if q.len() == v.len() => {
                dense_used = true;
                q.iter().zip(v).map(|(a, b)| a * b).sum::<f32>().max(0.0)
            }
            _ => 0.0,
        };
        if bm25 == 0.0 && !exact && dense < 0.25 {
            continue;
        }
        let score = 0.40 * (bm25 / (bm25 + 1.0))
            + 0.25 * sparse
            + 0.15 * if exact { 1.0 } else { 0.0 }
            + 0.20 * dense;
        hits.push(library_hit(doc, chunk, score));
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(a.source.cmp(&b.source))
            .then(a.start_line.cmp(&b.start_line))
    });
    hits.truncate(limit);
    LibrarySearchResult {
        hits,
        dense_used,
        embedding_warning: warning,
    }
}

fn library_hit(doc: &LibraryDocument, chunk: &DocumentChunk, score: f32) -> LibraryHit {
    LibraryHit {
        document_id: doc.id.clone(),
        chunk_id: chunk.id.clone(),
        citation: format!("[KB:{}:{}]", doc.id, chunk.id),
        source: doc.source.clone(),
        source_sha256: doc.source_sha256.clone(),
        imported_at: doc.imported_at,
        start_line: chunk.start_line,
        end_line: chunk.end_line,
        text: chunk.text.clone(),
        score,
    }
}

fn validate_embedding_config(config: &LibraryEmbeddingConfig) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(&config.endpoint).context("本地向量服务 URL 无效")?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/v1/embeddings"
    {
        bail!("仅支持回环 IP 的 HTTP /v1/embeddings 地址");
    }
    if config.model.trim().is_empty()
        || config.model.len() > 160
        || config.model.chars().any(char::is_control)
    {
        bail!("请输入本地向量模型名称");
    }
    Ok(url)
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingRecord>,
}

#[derive(Deserialize)]
struct EmbeddingRecord {
    index: usize,
    embedding: Vec<f32>,
}

async fn embed_documents(
    config: &LibraryEmbeddingConfig,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>> {
    let url = validate_embedding_config(config)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let mut all = Vec::new();
    let mut dimension = None;
    for batch in inputs.chunks(32) {
        let response = client
            .post(url.clone())
            .json(&serde_json::json!({"model": config.model, "input": batch}))
            .send()
            .await?
            .error_for_status()?;
        if response
            .content_length()
            .is_some_and(|size| size > 4 * 1024 * 1024)
        {
            bail!("向量响应过大");
        }
        let mut bytes = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
                bail!("向量响应过大");
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut response: EmbeddingResponse = serde_json::from_slice(&bytes)?;
        response.data.sort_by_key(|entry| entry.index);
        if response.data.len() != batch.len() {
            bail!("本地向量服务返回的向量数量不正确");
        }
        for (index, entry) in response.data.into_iter().enumerate() {
            if entry.index != index
                || entry.embedding.is_empty()
                || entry.embedding.len() > 2048
                || entry.embedding.iter().any(|value| !value.is_finite())
                || dimension.is_some_and(|size| size != entry.embedding.len())
            {
                bail!("本地向量服务返回无效向量");
            }
            dimension = Some(entry.embedding.len());
            let norm = entry
                .embedding
                .iter()
                .map(|value| (*value as f64).powi(2))
                .sum::<f64>()
                .sqrt();
            if norm <= 0.0 || !norm.is_finite() {
                return Err(anyhow!("本地向量服务返回空向量"));
            }
            all.push(
                entry
                    .embedding
                    .into_iter()
                    .map(|value| (value as f64 / norm) as f32)
                    .collect(),
            );
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_search_uses_stable_citation_and_access_filter() {
        let text = "订单退货后必须核对退款。\n补充规则：审批结果应及时登记。";
        let hash = library_digest(text.as_bytes());
        let meta = LibraryDocument {
            id: "doc_fixture".into(),
            source: "orders.md".into(),
            source_sha256: hash.clone(),
            imported_at: Utc::now(),
            model_access: false,
            chunk_count: 1,
            extracted_chars: text.chars().count(),
            dense_indexed: false,
        };
        let mut index = DocumentIndex {
            embedding: None,
            documents: vec![IndexedDocument {
                meta,
                chunks: split_document(text, &hash),
            }],
        };
        let hits = rank_documents(&index, "订单退款", 5, false, None, None).hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].start_line, 1);
        assert_eq!(hits[0].end_line, 2);
        assert!(hits[0].citation.starts_with("[KB:doc_fixture:"));
        assert!(rank_documents(&index, "订单退款", 5, true, None, None)
            .hits
            .is_empty());
        index.documents[0].meta.model_access = true;
        assert_eq!(
            rank_documents(&index, "订单退款", 5, true, None, None).hits[0].citation,
            hits[0].citation
        );
        assert!(rank_documents(&index, "万有引力", 5, false, None, None)
            .hits
            .is_empty());
    }

    #[test]
    fn embedding_requires_explicit_loopback_ip() {
        let config = |endpoint: &str| LibraryEmbeddingConfig {
            endpoint: endpoint.into(),
            model: "fixture".into(),
        };
        assert!(validate_embedding_config(&config("http://127.0.0.1:2345/v1/embeddings")).is_ok());
        assert!(validate_embedding_config(&config("http://[::1]:2345/v1/embeddings")).is_ok());
        assert!(validate_embedding_config(&config("https://example.com/v1/embeddings")).is_err());
        assert!(
            validate_embedding_config(&config("http://127.0.0.1@example.com/v1/embeddings"))
                .is_err()
        );
        assert!(validate_embedding_config(&config("http://localhost/v1/embeddings")).is_err());
        assert!(validate_source("../secret.txt").is_err());
        assert!(validate_source("docs/.secret/readme.md").is_err());
    }
}
