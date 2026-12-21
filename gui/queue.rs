//! The list of crawls waiting to run one after another.
//!
//! Pure data and no UI, so the rules (no duplicates, order, what can be removed while
//! something is running) are covered by unit tests.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemState {
    Waiting,
    Running,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub url: String,
    pub state: ItemState,
}

#[derive(Debug, Default)]
pub struct Queue {
    items: Vec<Item>,
}

impl Queue {
    /// A queue restored from the URLs saved with the settings: all of them waiting.
    pub fn from_urls(urls: &[String]) -> Self {
        let mut queue = Queue::default();
        for url in urls {
            queue.add(url);
        }
        queue
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds a URL at the end. A URL that is already waiting or running is not added twice;
    /// one that already finished may be queued again (to refresh the copy).
    pub fn add(&mut self, url: &str) -> bool {
        let url = url.trim();
        if url.is_empty() {
            return false;
        }
        let queued = self
            .items
            .iter()
            .any(|i| i.url == url && matches!(i.state, ItemState::Waiting | ItemState::Running));
        if queued {
            return false;
        }
        self.items.push(Item {
            url: url.to_string(),
            state: ItemState::Waiting,
        });
        true
    }

    /// Removes an item, except the one that is running right now.
    pub fn remove(&mut self, index: usize) -> bool {
        match self.items.get(index) {
            Some(item) if item.state != ItemState::Running => {
                self.items.remove(index);
                true
            }
            _ => false,
        }
    }

    /// Moves a waiting item one place up. Items that are running or finished stay put.
    pub fn move_up(&mut self, index: usize) -> bool {
        if index == 0 || !self.is_waiting(index) || !self.is_waiting(index - 1) {
            return false;
        }
        self.items.swap(index, index - 1);
        true
    }

    pub fn move_down(&mut self, index: usize) -> bool {
        if !self.is_waiting(index) || !self.is_waiting(index + 1) {
            return false;
        }
        self.items.swap(index, index + 1);
        true
    }

    fn is_waiting(&self, index: usize) -> bool {
        self.items
            .get(index)
            .is_some_and(|i| i.state == ItemState::Waiting)
    }

    /// The first item that has not run yet.
    pub fn next_waiting(&self) -> Option<usize> {
        self.items
            .iter()
            .position(|i| i.state == ItemState::Waiting)
    }

    pub fn waiting_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.state == ItemState::Waiting)
            .count()
    }

    pub fn set_state(&mut self, index: usize, state: ItemState) {
        if let Some(item) = self.items.get_mut(index) {
            item.state = state;
        }
    }

    /// Forgets the items that finished, successfully or not.
    pub fn clear_finished(&mut self) {
        self.items
            .retain(|i| matches!(i.state, ItemState::Waiting | ItemState::Running));
    }

    pub fn has_finished(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.state, ItemState::Done | ItemState::Failed(_)))
    }

    /// What to keep between runs of the program: whatever has not finished.
    pub fn pending_urls(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| matches!(i.state, ItemState::Waiting | ItemState::Running))
            .map(|i| i.url.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(urls: &[&str]) -> Queue {
        let mut q = Queue::default();
        for u in urls {
            q.add(u);
        }
        q
    }

    #[test]
    fn add_trims_and_ignores_blank_and_duplicates() {
        let mut q = Queue::default();
        assert!(q.add("  http://a/  "));
        assert!(!q.add("http://a/"));
        assert!(!q.add("   "));
        assert_eq!(q.items().len(), 1);
        assert_eq!(q.items()[0].url, "http://a/");
    }

    #[test]
    fn a_finished_url_can_be_queued_again() {
        let mut q = queue(&["http://a/"]);
        q.set_state(0, ItemState::Done);
        assert!(q.add("http://a/"));
        assert_eq!(q.items().len(), 2);
    }

    #[test]
    fn next_waiting_follows_the_order_and_skips_the_rest() {
        let mut q = queue(&["http://a/", "http://b/", "http://c/"]);
        assert_eq!(q.next_waiting(), Some(0));
        q.set_state(0, ItemState::Done);
        q.set_state(1, ItemState::Failed("x".into()));
        assert_eq!(q.next_waiting(), Some(2));
        q.set_state(2, ItemState::Running);
        assert_eq!(q.next_waiting(), None);
        assert_eq!(q.waiting_count(), 0);
    }

    #[test]
    fn the_running_item_cannot_be_removed() {
        let mut q = queue(&["http://a/", "http://b/"]);
        q.set_state(0, ItemState::Running);
        assert!(!q.remove(0));
        assert!(q.remove(1));
        assert!(!q.remove(5));
        assert_eq!(q.items().len(), 1);
    }

    #[test]
    fn only_waiting_items_are_reordered() {
        let mut q = queue(&["http://a/", "http://b/", "http://c/"]);
        assert!(!q.move_up(0));
        assert!(q.move_up(2));
        let urls: Vec<_> = q.items().iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, ["http://a/", "http://c/", "http://b/"]);
        assert!(q.move_down(0));
        assert!(!q.move_down(2));
        q.set_state(0, ItemState::Running);
        assert!(!q.move_down(0));
        assert!(!q.move_up(1));
    }

    #[test]
    fn clear_finished_keeps_waiting_and_running() {
        let mut q = queue(&["http://a/", "http://b/", "http://c/", "http://d/"]);
        q.set_state(0, ItemState::Done);
        q.set_state(1, ItemState::Failed("boom".into()));
        q.set_state(2, ItemState::Running);
        assert!(q.has_finished());
        q.clear_finished();
        assert!(!q.has_finished());
        let urls: Vec<_> = q.items().iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, ["http://c/", "http://d/"]);
    }

    #[test]
    fn only_unfinished_urls_are_persisted_and_restored_as_waiting() {
        let mut q = queue(&["http://a/", "http://b/", "http://c/"]);
        q.set_state(0, ItemState::Done);
        q.set_state(1, ItemState::Running);
        let saved = q.pending_urls();
        assert_eq!(saved, ["http://b/", "http://c/"]);
        let restored = Queue::from_urls(&saved);
        assert_eq!(restored.waiting_count(), 2);
        assert!(!restored.is_empty());
    }
}
