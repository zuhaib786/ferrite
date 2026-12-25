use std::collections::BTreeMap;

use crate::record::{Op, Record};

/// What the memtable knows about one key: its newest value, or that it was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Value { sequence: u64, value: Vec<u8> },
    Tombstone { sequence: u64 },
}
impl Entry {
    pub fn size(&self) -> usize {
        match self {
            Entry::Tombstone { .. } => 0,
            Entry::Value { value, .. } => value.len(),
        }
    }
    pub fn sequence(&self) -> u64 {
        match self {
            Entry::Tombstone { sequence } => *sequence,
            Entry::Value { sequence, .. } => *sequence,
        }
    }
}

/// The newest entry for each key the log has touched, in key order: a cache of the log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Memtable {
    table: BTreeMap<Vec<u8>, Entry>,
    size: usize,
}

impl Memtable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the key's entry with the record's. The caller applies records in sequence
    /// order.
    pub fn apply(&mut self, record: Record) {
        let sequence = record.sequence;
        let (key, entry) = match record.op {
            Op::Put { key, value } => (key, Entry::Value { sequence, value }),
            Op::Delete { key } => (key, Entry::Tombstone { sequence }),
        };
        let key_len = key.len();
        self.size += entry.size() + key_len;
        if let Some(old) = self.table.insert(key, entry) {
            self.size -= key_len + old.size();
        }
    }

    pub fn get(&self, key: &[u8]) -> Option<&Entry> {
        self.table.get(key)
    }

    /// A memtable with `records` applied in log order.
    pub fn from_records(records: Vec<Record>) -> Self {
        let mut table = Self::new();
        for record in records {
            table.apply(record);
        }
        table
    }
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Entry)> {
        self.table
            .iter()
            .map(|(key, entry)| (key.as_slice(), entry))
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }
}
