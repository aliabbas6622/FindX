use std::path::Path;
use tantivy::{
    collector::TopDocs,
    query::{AllQuery, BooleanQuery, Occur, Query, QueryParser, TermQuery},
    schema::{IndexRecordOption, Schema, Term, Value, FAST, INDEXED, STORED, STRING, TEXT},
    Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument,
};

pub const KIND_ENTRY: &str = "entry";
pub const KIND_CHUNK: &str = "chunk";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexicalHit {
    pub entry_id: Option<u64>,
    pub chunk_id: Option<u64>,
    pub full_path: String,
}

/// One idempotent mutation applied to the Tantivy index by the outbox worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TantivyOp {
    UpsertEntry {
        entry_id: u64,
        name: String,
        full_path: String,
        extension: Option<String>,
    },
    DeleteEntry {
        entry_id: u64,
    },
    UpsertChunk {
        chunk_id: u64,
        name: String,
        full_path: String,
        extension: Option<String>,
        content: String,
    },
    DeleteChunk {
        chunk_id: u64,
    },
}

pub struct LexicalIndex {
    index: Index,
    reader: IndexReader,
    writer: Option<IndexWriter>,
    query_parser: QueryParser,
    entry_id: tantivy::schema::Field,
    chunk_id: tantivy::schema::Field,
    kind: tantivy::schema::Field,
    name: tantivy::schema::Field,
    full_path: tantivy::schema::Field,
    extension: tantivy::schema::Field,
    content: tantivy::schema::Field,
}

impl LexicalIndex {
    pub fn open(path: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;

        let mut schema_builder = Schema::builder();
        schema_builder.add_u64_field("entry_id", INDEXED | STORED | FAST);
        schema_builder.add_u64_field("chunk_id", INDEXED | STORED | FAST);
        schema_builder.add_text_field("kind", STRING | STORED);
        schema_builder.add_text_field("name", TEXT | STORED);
        schema_builder.add_text_field("full_path", TEXT | STORED);
        schema_builder.add_text_field("extension", STRING | STORED);
        schema_builder.add_text_field("content", TEXT);

        let index = if path.join("meta.json").exists() {
            Index::open_in_dir(path).map_err(|e| e.to_string())?
        } else {
            Index::create_in_dir(path, schema_builder.build()).map_err(|e| e.to_string())?
        };

        let schema = index.schema();
        let field = |name: &str| schema.get_field(name).map_err(|e| e.to_string());
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()
            .map_err(|e: tantivy::TantivyError| e.to_string())?;

        let entry_id = field("entry_id")?;
        let chunk_id = field("chunk_id")?;
        let kind = field("kind")?;
        let name = field("name")?;
        let full_path = field("full_path")?;
        let extension = field("extension")?;
        let content = field("content")?;
        let query_parser = QueryParser::for_index(&index, vec![name, full_path, content]);

        Ok(Self {
            index,
            reader,
            writer: None,
            query_parser,
            entry_id,
            chunk_id,
            kind,
            name,
            full_path,
            extension,
            content,
        })
    }

    /// Applies a batch of ops with `delete_term` before `add_document`, then a
    /// single durable `commit()` and explicit reader reload. The outbox rows must
    /// only be cleared after this returns `Ok`.
    pub fn apply_ops(&mut self, ops: &[TantivyOp]) -> Result<(), String> {
        if ops.is_empty() {
            return Ok(());
        }

        if self.writer.is_none() {
            self.writer = Some(self.index.writer(15_000_000).map_err(|e| e.to_string())?);
        }
        let writer = self.writer.as_mut().expect("writer initialized above");

        for op in ops {
            match op {
                TantivyOp::UpsertEntry {
                    entry_id,
                    name,
                    full_path,
                    extension,
                } => {
                    writer.delete_term(Term::from_field_u64(self.entry_id, *entry_id));
                    let mut doc = TantivyDocument::default();
                    doc.add_u64(self.entry_id, *entry_id);
                    doc.add_text(self.kind, KIND_ENTRY);
                    doc.add_text(self.name, name);
                    doc.add_text(self.full_path, full_path);
                    if let Some(extension) = extension {
                        doc.add_text(self.extension, extension);
                    }
                    writer.add_document(doc).map_err(|e| e.to_string())?;
                }
                TantivyOp::DeleteEntry { entry_id } => {
                    writer.delete_term(Term::from_field_u64(self.entry_id, *entry_id));
                }
                TantivyOp::UpsertChunk {
                    chunk_id,
                    name,
                    full_path,
                    extension,
                    content,
                } => {
                    writer.delete_term(Term::from_field_u64(self.chunk_id, *chunk_id));
                    let mut doc = TantivyDocument::default();
                    doc.add_u64(self.chunk_id, *chunk_id);
                    doc.add_text(self.kind, KIND_CHUNK);
                    doc.add_text(self.name, name);
                    doc.add_text(self.full_path, full_path);
                    doc.add_text(self.content, content);
                    if let Some(extension) = extension {
                        doc.add_text(self.extension, extension);
                    }
                    writer.add_document(doc).map_err(|e| e.to_string())?;
                }
                TantivyOp::DeleteChunk { chunk_id } => {
                    writer.delete_term(Term::from_field_u64(self.chunk_id, *chunk_id));
                }
            }
        }

        writer.commit().map_err(|e| e.to_string())?;
        self.reader.reload().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn upsert_entry(
        &mut self,
        entry_id: u64,
        name: &str,
        full_path: &Path,
        extension: Option<&str>,
    ) -> Result<(), String> {
        self.apply_ops(&[TantivyOp::UpsertEntry {
            entry_id,
            name: name.to_string(),
            full_path: full_path.to_string_lossy().into_owned(),
            extension: extension.map(str::to_string),
        }])
    }

    pub fn search(&self, query_text: &str, limit: usize) -> Result<Vec<LexicalHit>, String> {
        self.search_parsed(&parse_query(query_text), limit)
    }

    pub fn search_parsed(
        &self,
        parsed: &ParsedQuery,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, String> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

        if !parsed.text.trim().is_empty() {
            let text_query = self
                .query_parser
                .parse_query(parsed.text.trim())
                .map_err(|e| e.to_string())?;
            clauses.push((Occur::Must, text_query));
        }

        if let Some(extension) = &parsed.extension {
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(self.extension, &extension.to_ascii_lowercase()),
                    IndexRecordOption::Basic,
                )),
            ));
        }

        if let Some(path) = &parsed.path {
            for token in path_filter_tokens(path) {
                clauses.push((
                    Occur::Must,
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.full_path, &token),
                        IndexRecordOption::WithFreqs,
                    )),
                ));
            }
        }

        let query: Box<dyn Query> = if clauses.is_empty() {
            Box::new(AllQuery)
        } else {
            Box::new(BooleanQuery::new(clauses))
        };

        let searcher = self.reader.searcher();
        let docs = searcher
            .search(&query, &TopDocs::with_limit(limit))
            .map_err(|e| e.to_string())?;

        let mut hits = Vec::with_capacity(docs.len());
        for (_, doc_address) in docs {
            let doc: TantivyDocument = searcher.doc(doc_address).map_err(|e| e.to_string())?;
            let entry_id = doc
                .get_first(self.entry_id)
                .and_then(|value| value.as_u64())
                .filter(|id| *id != 0);
            let chunk_id = doc
                .get_first(self.chunk_id)
                .and_then(|value| value.as_u64())
                .filter(|id| *id != 0);
            let full_path = doc
                .get_first(self.full_path)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string();
            hits.push(LexicalHit {
                entry_id,
                chunk_id,
                full_path,
            });
        }
        Ok(hits)
    }
}

/// Splits a `path:` filter into lowercase alphanumeric terms so component
/// names like `my-app` match the default text tokenizer.
fn path_filter_tokens(path: &str) -> Vec<String> {
    path.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub text: String,
    pub extension: Option<String>,
    pub path: Option<String>,
}

pub fn parse_query(input: &str) -> ParsedQuery {
    let mut text = Vec::new();
    let mut extension = None;
    let mut path = None;

    for token in input.split_whitespace() {
        if let Some(value) = token.strip_prefix("ext:") {
            extension = Some(value.trim_start_matches('.').to_ascii_lowercase());
        } else if let Some(value) = token.strip_prefix("path:") {
            path = Some(value.to_string());
        } else {
            text.push(token);
        }
    }

    ParsedQuery {
        text: text.join(" "),
        extension,
        path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_filters() {
        let parsed = parse_query("quarterly ext:pdf path:Projects");
        assert_eq!(parsed.text, "quarterly");
        assert_eq!(parsed.extension.as_deref(), Some("pdf"));
        assert_eq!(parsed.path.as_deref(), Some("Projects"));
    }

    #[test]
    fn indexes_and_finds_entry() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        index
            .upsert_entry(
                42,
                "architecture.rs",
                Path::new(r"C:\Projects\architecture.rs"),
                Some("rs"),
            )
            .unwrap();
        let hits = index.search("architecture", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry_id, Some(42));
    }

    #[test]
    fn applies_extension_and_path_filters() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        index
            .apply_ops(&[
                TantivyOp::UpsertEntry {
                    entry_id: 1,
                    name: "quarterly.pdf".into(),
                    full_path: r"C:\Projects\Finance\quarterly.pdf".into(),
                    extension: Some("pdf".into()),
                },
                TantivyOp::UpsertEntry {
                    entry_id: 2,
                    name: "quarterly.md".into(),
                    full_path: r"C:\Notes\quarterly.md".into(),
                    extension: Some("md".into()),
                },
            ])
            .unwrap();

        let hits = index.search("quarterly ext:pdf path:Projects", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry_id, Some(1));

        let hits = index.search("quarterly ext:.md", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry_id, Some(2));
    }

    #[test]
    fn deletes_and_upserts_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        index
            .apply_ops(&[TantivyOp::UpsertChunk {
                chunk_id: 7,
                name: "notes.md".into(),
                full_path: r"C:\Notes\notes.md".into(),
                extension: Some("md".into()),
                content: "reciprocal rank fusion".into(),
            }])
            .unwrap();

        let hits = index.search("fusion", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, Some(7));
        assert_eq!(hits[0].entry_id, None);

        index
            .apply_ops(&[TantivyOp::DeleteChunk { chunk_id: 7 }])
            .unwrap();
        assert!(index.search("fusion", 10).unwrap().is_empty());
    }
}
