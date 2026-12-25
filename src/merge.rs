use crate::error::Error;
use crate::memtable::Entry;
use std::iter::Peekable;
pub type Item = Result<(Vec<u8>, Entry), Error>;

pub fn merge<I: Iterator<Item = Item>>(sources: Vec<I>) -> impl Iterator<Item = Item> {
    IteratorMerger {
        sources: sources.into_iter().map(|it| it.peekable()).collect(),
        failed: false,
    }
}

struct IteratorMerger<I: Iterator<Item = Item>> {
    sources: Vec<Peekable<I>>,
    failed: bool,
}
impl<I: Iterator<Item = Item>> Iterator for IteratorMerger<I> {
    type Item = Item;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        for source in &mut self.sources {
            if let Some(error) = source.next_if(|item| item.is_err()) {
                self.failed = true;
                return Some(error);
            }
        }
        let fronts = self.sources.iter_mut().filter_map(|source| source.peek());
        let key = fronts.flatten().map(|(key, _)| key).min()?.clone();
        self.sources
            .iter_mut()
            .filter_map(|source| source.next_if(|item| matches!(item, Ok((k, _)) if *k == key)))
            .flatten()
            .max_by_key(|(_, entry)| entry.sequence())
            .map(Ok)
    }
}
