//! What a session read whole again leaves in place: the body documents the index holds already.
//!
//! A session that cannot be resumed (a database whose old rows still change) is read whole after
//! every write, and nearly all of its text is what it was. Its meta document lists its body
//! documents, each as its first message and a digest of all its fields; the next whole read
//! replaces the documents from the first message on where the two lists differ. The list commits
//! with the documents it names, and a read that resumes writes a meta document without one.
use super::*;
use tantivy::schema::Document as _;

/// Under this many body documents no list is kept: rewriting them all costs little.
const KEEP_FROM: usize = 4;

/// The body documents of one session, by first message and digest.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Bodies(Vec<(i64, String)>);

impl Bodies {
    /// Take note of `doc`, the next one of a whole read; the meta document, which comes last, gets
    /// the list.
    pub(super) fn note(&mut self, f: &Fields, doc: &mut TantivyDocument) {
        if let Some(first) = first_msg(f, doc) {
            self.0.push((first, digest(doc)));
        } else if self.0.len() >= KEEP_FROM {
            self.0.sort_unstable();
            doc.add_text(f.marks, self.encode());
        }
    }

    /// The list names the version its documents were written under, as a record does.
    fn encode(&self) -> String {
        use std::fmt::Write;
        let mut out = format!("bodies {}", cv_core::source::VERSION);
        for (first, digest) in &self.0 {
            let _ = write!(out, ";{first} {digest}");
        }
        out
    }

    fn decode(text: &str) -> Option<Self> {
        let mut parts = text.split(';');
        let version = parts.next()?.strip_prefix("bodies ")?;
        if version.parse() != Ok(cv_core::source::VERSION) {
            return None;
        }
        parts
            .map(|part| {
                let (first, digest) = part.split_once(' ')?;
                Some((first.parse().ok()?, digest.to_owned()))
            })
            .collect::<Option<_>>()
            .map(Self)
    }

    /// The first message at which the documents of `self` and `old`, both in order, differ.
    fn differ_at(&self, old: &Self) -> i64 {
        let at = |list: &Self, n: usize| list.0.get(n).map_or(i64::MAX, |(first, _)| *first);
        let same = self.0.iter().zip(&old.0).take_while(|(new, old)| new == old).count();
        at(self, same).min(at(old, same))
    }
}

/// The message a body document starts at; `None` for a meta document.
pub(super) fn first_msg(f: &Fields, doc: &TantivyDocument) -> Option<i64> {
    doc.get_first(f.first_msg)?.as_i64()
}

fn digest(doc: &TantivyDocument) -> String {
    let mut digest = cv_core::digest::Sha256::new();
    for (field, value) in doc.iter_fields_and_values() {
        digest.update(&field.field_id().to_le_bytes());
        if let Some(text) = value.as_str() {
            digest.update(&(text.len() as u64).to_le_bytes());
            digest.update(text.as_bytes());
        } else if let Some(number) = value.as_i64() {
            digest.update(&number.to_le_bytes());
        }
    }
    let mut hex = digest.finish_hex();
    hex.truncate(32);
    hex
}

/// The index as last committed, for the sessions the writer has not touched since.
#[derive(Default)]
pub(super) struct Committed {
    searcher: Option<tantivy::Searcher>,
    touched: HashSet<String>,
}

impl Committed {
    /// The message from which session `id` must be replaced by its new documents `bodies`. `None`:
    /// replace all of it.
    pub(super) fn replace_from(&mut self, writer: &Writer, f: &Fields, id: &str, bodies: &Bodies) -> Option<i64> {
        if bodies.0.len() < KEEP_FROM || self.touched.contains(id) {
            return None;
        }
        if self.searcher.is_none() {
            self.searcher = Some(writer.index().reader().ok()?.searcher());
        }
        let meta = meta_doc(self.searcher.as_ref()?, f, id).ok()??;
        let old = Bodies::decode(meta.get_first(f.marks)?.as_str()?)?;
        Some(bodies.differ_at(&old)).filter(|&from| from > 0)
    }

    /// Session `id` was written: until the next commit the committed index is not what it holds.
    pub(super) fn touched(&mut self, id: String) {
        self.touched.insert(id);
    }

    pub(super) fn moved(&mut self) {
        *self = Self::default();
    }
}
