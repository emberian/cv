//! Exact top-session ranking with memory bounded by the requested limit per segment.
//!
//! Ranking a session means ranking its best matching chunk. A session outside a segment's
//! top k cannot enter the global top k: that segment already has k distinct better sessions.
//! The same holds when a session and its sub-agents are ranked as one ([`TopSessions::parent`]).
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::schema::document::{DeserializeError, DocumentDeserialize, DocumentDeserializer};
use tantivy::schema::{Field, OwnedValue};
use tantivy::store::StoreReader;
use tantivy::{DocAddress, DocId, Score, SegmentReader};

/// Every document of a current index leads with its id, then its kind (the writer's order; an
/// index of another format is rebuilt, never read). Demand only that stored prefix. Tantivy still
/// decompresses the same bounded store block.
pub(crate) struct StoredHead<const N: usize> {
    fields: [Option<(Field, OwnedValue)>; N],
}
impl<const N: usize> DocumentDeserialize for StoredHead<N> {
    fn deserialize<'de, D: DocumentDeserializer<'de>>(mut deserializer: D) -> Result<Self, DeserializeError> {
        let mut fields = std::array::from_fn(|_| None);
        for slot in &mut fields {
            *slot = deserializer.next_field()?;
            if slot.is_none() {
                break;
            }
        }
        Ok(Self { fields })
    }
}
impl<const N: usize> StoredHead<N> {
    pub(crate) fn value(&self, field: Field) -> Option<&OwnedValue> {
        self.fields
            .iter()
            .flatten()
            .find(|(f, _)| *f == field)
            .map(|(_, value)| value)
    }
}
/// A document's session id: its first stored field. A document that does not lead with one was
/// not written by this index's writer, so the index is unusable, not partly readable.
pub(crate) fn stored_id(store: &StoreReader, doc: DocId, id: Field) -> tantivy::Result<String> {
    leading_id(store.get::<StoredHead<1>>(doc)?, doc, id)
}
fn leading_id<const N: usize>(mut head: StoredHead<N>, doc: DocId, id: Field) -> tantivy::Result<String> {
    match head.fields[0].take() {
        Some((field, OwnedValue::Str(value))) if field == id => Ok(value),
        _ => Err(tantivy::TantivyError::InternalError(format!(
            "search index document {doc} does not lead with its session id; rebuild it with `cv index --rebuild`"
        ))),
    }
}

/// The writer's order again: a sub-agent's document names its session within this many fields.
const TO_PARENT: usize = 11;

/// A document's id and, when `parent` is asked for and the document is a sub-agent's, the session
/// it is ranked under, in the sub-agent's own profile.
fn stored_member(
    store: &StoreReader,
    doc: DocId,
    id: Field,
    parent: Option<Field>,
) -> tantivy::Result<(String, Option<String>)> {
    let Some(parent) = parent else {
        return Ok((stored_id(store, doc, id)?, None));
    };
    let head: StoredHead<TO_PARENT> = store.get(doc)?;
    let root = match head.value(parent) {
        Some(OwnedValue::Str(root)) => Some(root.clone()),
        _ => None,
    };
    let own = leading_id(head, doc, id)?;
    let root = root.map(|root| crate::in_profile_of(&own, &root));
    Ok((own, root))
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub score: Score,
    pub id: String,
    /// The session a sub-agent is ranked under, when the search ranks them as one.
    pub root: Option<String>,
    pub addr: DocAddress,
}
impl Candidate {
    /// What the candidate competes as: its session, or itself.
    pub(crate) fn entry(&self) -> &str {
        self.root.as_deref().unwrap_or(&self.id)
    }
}
impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Best first; document address only chooses between equally scoring chunks of one id.
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.id.cmp(&other.id))
            .then_with(|| self.addr.cmp(&other.addr))
    }
}

struct Winners {
    limit: usize,
    ranked: BTreeSet<Candidate>,
    by_entry: HashMap<String, Candidate>,
}
impl Winners {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            ranked: BTreeSet::new(),
            by_entry: HashMap::new(),
        }
    }
    fn competitive_score(&self, score: Score) -> bool {
        self.limit > 0
            && (self.ranked.len() < self.limit
                || self
                    .ranked
                    .last()
                    .is_some_and(|last| score.total_cmp(&last.score) != Ordering::Less))
    }
    fn insert(&mut self, candidate: Candidate) {
        if self.limit == 0 {
            return;
        }
        if let Some(previous) = self.by_entry.get(candidate.entry()) {
            if candidate >= *previous {
                return;
            }
            self.ranked.remove(previous);
        } else if self.ranked.len() == self.limit {
            if self.ranked.last().is_some_and(|last| candidate >= *last) {
                return;
            }
            let evicted = self.ranked.pop_last().unwrap();
            self.by_entry.remove(evicted.entry());
        }
        self.by_entry.insert(candidate.entry().to_owned(), candidate.clone());
        self.ranked.insert(candidate);
    }
    fn threshold(&self) -> Score {
        if self.ranked.len() < self.limit {
            Score::NEG_INFINITY
        } else {
            self.ranked
                .last()
                .map_or(Score::NEG_INFINITY, |last| last.score.next_down())
        }
    }
    fn finish(self) -> Vec<Candidate> {
        self.ranked.into_iter().collect()
    }
}

/// Whether a session is admitted, decided by its metadata: one answer per session id.
pub(crate) type SessionFilter = std::sync::Arc<dyn Fn(&str) -> tantivy::Result<bool> + Send + Sync>;

pub(crate) struct TopSessions {
    pub(crate) filter: Option<SessionFilter>,
    pub(crate) examined: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    pub(crate) full_documents: bool,
    #[cfg(test)]
    /// Competitive stored identity requests; excludes filter and metadata lookups.
    pub(crate) stored_reads: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    /// Rank a session and its sub-agents, whose documents name it in this field, as one.
    pub(crate) parent: Option<Field>,
    id: Field,
    limit: usize,
}
impl TopSessions {
    pub(crate) fn new(id: Field, limit: usize) -> Self {
        Self {
            id,
            limit,
            parent: None,
            filter: None,
            examined: None,
            #[cfg(test)]
            full_documents: false,
            #[cfg(test)]
            stored_reads: None,
        }
    }
}
impl Collector for TopSessions {
    type Fruit = Vec<Candidate>;
    type Child = SessionSegment;
    fn for_segment(&self, ordinal: u32, segment: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(SessionSegment {
            filter: self.filter.clone(),
            #[cfg(test)]
            full_documents: self.full_documents,
            #[cfg(test)]
            stored_reads: self.stored_reads.clone(),
            filter_cache: HashMap::new(),
            id: self.id,
            parent: self.parent,
            ordinal,
            store: segment.get_store_reader(1)?,
            winners: Winners::new(self.limit),
            error: None,
        })
    }
    fn requires_scoring(&self) -> bool {
        true
    }
    fn collect_segment(
        &self,
        weight: &dyn tantivy::query::Weight,
        ordinal: u32,
        reader: &SegmentReader,
    ) -> tantivy::Result<<Self::Child as SegmentCollector>::Fruit> {
        let mut child = self.for_segment(ordinal, reader)?;
        if self.limit == 0 {
            return Ok(child.harvest());
        }
        // Tantivy's pruning threshold is strict. Include equal scores so lexical id ties are
        // resolved independently of segment/document order, while retaining Block-WAND pruning.
        let examined = self.examined.as_ref();
        weight.for_each_pruning(Score::NEG_INFINITY, reader, &mut |doc, score| {
            if reader.alive_bitset().is_none_or(|alive| alive.is_alive(doc)) {
                if let Some(examined) = examined {
                    examined.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                child.collect(doc, score);
            }
            child.winners.threshold()
        })?;
        Ok(child.harvest())
    }

    fn merge_fruits(&self, fruits: Vec<<Self::Child as SegmentCollector>::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut winners = Winners::new(self.limit);
        for fruit in fruits {
            for candidate in fruit? {
                winners.insert(candidate);
            }
        }
        Ok(winners.finish())
    }
}

pub(crate) struct SessionSegment {
    #[cfg(test)]
    full_documents: bool,
    #[cfg(test)]
    stored_reads: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    filter: Option<SessionFilter>,
    filter_cache: HashMap<String, bool>,
    id: Field,
    parent: Option<Field>,
    ordinal: u32,
    store: StoreReader,
    winners: Winners,
    error: Option<tantivy::TantivyError>,
}
#[cfg(not(test))]
impl SessionSegment {
    fn identity(&self, doc: DocId) -> tantivy::Result<(String, Option<String>)> {
        stored_member(&self.store, doc, self.id, self.parent)
    }
}
#[cfg(test)]
impl SessionSegment {
    fn identity(&self, doc: DocId) -> tantivy::Result<(String, Option<String>)> {
        if let Some(reads) = &self.stored_reads {
            reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if self.full_documents {
            use tantivy::schema::Value;
            let stored = self.store.get::<tantivy::TantivyDocument>(doc)?;
            let id = stored.get_first(self.id).and_then(|v| v.as_str()).unwrap_or_default();
            Ok((id.to_owned(), None))
        } else {
            stored_member(&self.store, doc, self.id, self.parent)
        }
    }
}
impl SegmentCollector for SessionSegment {
    type Fruit = tantivy::Result<Vec<Candidate>>;
    fn collect(&mut self, doc: DocId, score: Score) {
        if self.error.is_some() || !self.winners.competitive_score(score) {
            return;
        }
        let identity = self.identity(doc);
        match identity {
            Ok((id, root)) => {
                if let Some(filter) = &self.filter {
                    let accepted = if let Some(accepted) = self.filter_cache.get(&id) {
                        *accepted
                    } else {
                        let accepted = match filter(&id) {
                            Ok(accepted) => accepted,
                            Err(error) => {
                                self.error = Some(error);
                                return;
                            }
                        };
                        // Bound per-segment decision memory. Clear-all avoids recency
                        // bookkeeping for this opportunistic cache; misses recompute.
                        if self.filter_cache.len() == 64 {
                            self.filter_cache.clear();
                        }
                        self.filter_cache.insert(id.clone(), accepted);
                        accepted
                    };
                    if !accepted {
                        return;
                    }
                }
                self.winners.insert(Candidate {
                    score,
                    id,
                    root,
                    addr: DocAddress::new(self.ordinal, doc),
                });
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn harvest(self) -> Self::Fruit {
        if let Some(error) = self.error {
            Err(error)
        } else {
            Ok(self.winners.finish())
        }
    }
}

/// Membership needs the unique ID set, never a retained address for every matching chunk. With
/// `parent`, each sub-agent's id comes with the session it is ranked under.
pub(crate) struct SessionIds {
    pub(crate) id: Field,
    pub(crate) parent: Option<Field>,
    pub(crate) examined: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}
impl SessionIds {
    pub(crate) fn new(id: Field) -> Self {
        Self {
            id,
            parent: None,
            examined: None,
        }
    }
    pub(crate) fn counted(
        id: Field,
        parent: Option<Field>,
        examined: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            id,
            parent,
            examined: Some(examined),
        }
    }
}
impl Collector for SessionIds {
    type Fruit = HashMap<String, Option<String>>;
    type Child = IdSegment;
    fn for_segment(&self, _: u32, segment: &SegmentReader) -> tantivy::Result<Self::Child> {
        Ok(IdSegment {
            id: self.id,
            parent: self.parent,
            examined: self.examined.clone(),
            store: segment.get_store_reader(1)?,
            ids: Default::default(),
            error: None,
        })
    }
    fn requires_scoring(&self) -> bool {
        false
    }
    fn merge_fruits(&self, fruits: Vec<<Self::Child as SegmentCollector>::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut ids = HashMap::new();
        for fruit in fruits {
            ids.extend(fruit?);
        }
        Ok(ids)
    }
}

pub(crate) struct IdSegment {
    id: Field,
    parent: Option<Field>,
    examined: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    store: StoreReader,
    ids: HashMap<String, Option<String>>,
    error: Option<tantivy::TantivyError>,
}
impl SegmentCollector for IdSegment {
    type Fruit = tantivy::Result<HashMap<String, Option<String>>>;
    fn collect(&mut self, doc: DocId, _: Score) {
        if self.error.is_some() {
            return;
        }
        if let Some(examined) = &self.examined {
            examined.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        match stored_member(&self.store, doc, self.id, self.parent) {
            Ok((id, root)) => {
                self.ids.insert(id, root);
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn harvest(self) -> Self::Fruit {
        if let Some(error) = self.error {
            Err(error)
        } else {
            Ok(self.ids)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id is the first stored field or the document is refused: no reordered or id-less
    /// document is read through a fallback.
    #[test]
    fn identity_projection_requires_the_leading_id() {
        let mut schema = tantivy::schema::Schema::builder();
        let id = schema.add_text_field("id", tantivy::schema::STRING | tantivy::schema::STORED);
        let title = schema.add_text_field("title", tantivy::schema::STORED);
        let number = schema.add_i64_field("number", tantivy::schema::STORED);
        let index = tantivy::Index::create_in_ram(schema.build());
        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for document in [
            tantivy::doc!(id => "first", title => "title"),
            tantivy::doc!(title => "title", id => "later"),
            tantivy::doc!(number => 23i64, id => "numeric-head"),
            tantivy::doc!(title => "missing"),
            tantivy::TantivyDocument::default(),
        ] {
            writer.add_document(document).unwrap();
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        let store = searcher.segment_reader(0).get_store_reader(1).unwrap();
        assert_eq!(stored_id(&store, 0, id).unwrap(), "first");
        for doc in 1..5 {
            let error = stored_id(&store, doc, id).unwrap_err().to_string();
            assert!(error.contains("cv index --rebuild"), "{doc}: {error}");
        }
        let hits = searcher.search(&tantivy::query::AllQuery, &TopSessions::new(id, 10));
        assert!(hits.is_err(), "a ranked search over an unusable document fails");
    }

    #[test]
    fn bounded_winners_match_exhaustive_sessions_in_every_order() {
        // Re-entry after eviction, duplicate improvements and ties all occur in these streams.
        let candidates: Vec<_> = (0..10_000)
            .map(|doc| Candidate {
                score: ((doc * 31) % 23) as f32,
                id: format!("agent-{doc}"),
                root: Some(format!("session-{:03}", (doc * 17) % 137)),
                addr: DocAddress::new(doc % 3, doc),
            })
            .collect();
        let mut oracle = candidates.clone();
        oracle.sort();
        let mut seen = std::collections::HashSet::new();
        oracle.retain(|candidate| seen.insert(candidate.entry().to_owned()));
        for limit in [0, 1, 2, 10, 136, 137, 200] {
            for reverse in [false, true] {
                let mut winners = Winners::new(limit);
                for i in 0..candidates.len() {
                    let i = if reverse { candidates.len() - 1 - i } else { i };
                    winners.insert(candidates[i].clone());
                    assert!(winners.ranked.len() <= limit);
                    assert_eq!(winners.ranked.len(), winners.by_entry.len());
                }
                assert_eq!(winners.finish(), oracle.iter().take(limit).cloned().collect::<Vec<_>>());
            }
        }
    }
}
