const DEFAULT_MEMTABLE_LIMIT: usize = 4 * 1024 * 1024; // 4 MIB

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Options {
    pub memtable_limit: usize,
    /// A flush that leaves at least this many tables is followed by a compaction.
    pub compact_at: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memtable_limit: DEFAULT_MEMTABLE_LIMIT,
            compact_at: 4,
        }
    }
}
