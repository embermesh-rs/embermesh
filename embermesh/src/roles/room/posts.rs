//! The room's post ring (`PostInfo` and `posts[MAX_UNSYNCED_POSTS]` of `RoomServerMesh`).
//!
//! RAM only, by decision (P5-DESIGN user decision (b)): posts are lost on reboot, as in both
//! references. Post text is untrusted and is never logged (decision 30), so `Debug` hides it.

use core::fmt;

/// Posts kept for clients that have not synced them yet (`MAX_UNSYNCED_POSTS`).
pub const MAX_UNSYNCED_POSTS: usize = 32;
/// The longest post text kept, in bytes (`MAX_POST_TEXT_LEN`, 160 - 9).
pub const MAX_POST_TEXT_LEN: usize = 151;

/// One post. All-zero is an empty slot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PostInfo {
    /// The author's public key (the room's own for a system post).
    pub author: [u8; 32],
    /// When the post was stored, by this node's clock (`getCurrentTimeUnique`); 0 = empty.
    pub post_timestamp: u32,
    /// The text, NUL-terminated.
    pub text: [u8; MAX_POST_TEXT_LEN + 1],
}

impl PostInfo {
    /// An empty slot.
    pub const EMPTY: Self = Self {
        author: [0; 32],
        post_timestamp: 0,
        text: [0; MAX_POST_TEXT_LEN + 1],
    };

    /// The text up to its NUL.
    pub fn text_bytes(&self) -> &[u8] {
        let n = self
            .text
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.text.len());
        &self.text[..n]
    }

    /// Whether this post is new to a client that has synced up to `sync_since` and is not the
    /// author (`getUnsyncedCount`'s test).
    fn is_new_for(&self, client: &[u8; 32], sync_since: u32) -> bool {
        self.post_timestamp > sync_since && self.author != *client
    }
}

impl fmt::Debug for PostInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostInfo")
            .field("post_timestamp", &self.post_timestamp)
            .finish_non_exhaustive()
    }
}

/// The cyclic queue of posts. The slot at `next` is the oldest (or empty).
#[derive(Clone, Debug)]
pub(crate) struct Posts {
    slots: [PostInfo; MAX_UNSYNCED_POSTS],
    next: usize,
}

impl Posts {
    /// All-zero, so a blank role can live in `.bss`.
    pub(crate) const fn new() -> Self {
        Self {
            slots: [PostInfo::EMPTY; MAX_UNSYNCED_POSTS],
            next: 0,
        }
    }

    /// Stores a post over the oldest slot (`storePost`). The text is cut at its first NUL and at
    /// [`MAX_POST_TEXT_LEN`] bytes.
    pub(crate) fn store(&mut self, author: &[u8; 32], text: &[u8], timestamp: u32) {
        let slot = &mut self.slots[self.next];
        slot.author = *author;
        slot.text = [0; MAX_POST_TEXT_LEN + 1];
        let n = text
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(text.len())
            .min(MAX_POST_TEXT_LEN);
        slot.text[..n].copy_from_slice(&text[..n]);
        slot.post_timestamp = timestamp;
        self.next = (self.next + 1) % MAX_UNSYNCED_POSTS;
    }

    /// Posts a client that synced up to `sync_since` has not seen (`getUnsyncedCount`).
    pub(crate) fn unsynced_count(&self, client: &[u8; 32], sync_since: u32) -> u8 {
        let n = self
            .slots
            .iter()
            .filter(|p| p.is_new_for(client, sync_since))
            .count();
        // At most MAX_UNSYNCED_POSTS (32).
        u8::try_from(n).unwrap_or(u8::MAX)
    }

    /// The first post, from the oldest slot on, that the push engine may send to this client now
    /// (`loop()`): stored at least `delay_secs` ago by the wall clock, newer than `sync_since`
    /// and not by the client itself.
    pub(crate) fn next_for(
        &self,
        client: &[u8; 32],
        sync_since: u32,
        rtc_now: u32,
        delay_secs: u32,
    ) -> Option<&PostInfo> {
        (0..MAX_UNSYNCED_POSTS)
            .map(|k| &self.slots[(self.next + k) % MAX_UNSYNCED_POSTS])
            .find(|p| {
                p.post_timestamp != 0
                    && rtc_now >= p.post_timestamp.saturating_add(delay_secs)
                    && p.is_new_for(client, sync_since)
            })
    }

    /// The slots, oldest not guaranteed first.
    pub(crate) fn iter(&self) -> core::slice::Iter<'_, PostInfo> {
        self.slots.iter()
    }

    /// Number of non-empty slots.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.slots.iter().filter(|p| p.post_timestamp != 0).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 32] = [1; 32];
    const B: [u8; 32] = [2; 32];

    #[test]
    fn store_cuts_text_at_nul_and_capacity() {
        let mut p = Posts::new();
        p.store(&A, b"hi\0junk", 5);
        assert_eq!(p.slots[0].text_bytes(), b"hi");
        let long = [b'x'; 400];
        p.store(&A, &long, 6);
        assert_eq!(p.slots[1].text_bytes().len(), MAX_POST_TEXT_LEN);
        // The terminator is kept.
        assert_eq!(p.slots[1].text[MAX_POST_TEXT_LEN], 0);
    }

    #[test]
    fn full_ring_overwrites_the_oldest() {
        let mut p = Posts::new();
        for i in 0..MAX_UNSYNCED_POSTS as u32 + 3 {
            p.store(&A, b"m", 100 + i);
        }
        assert_eq!(p.len(), MAX_UNSYNCED_POSTS);
        let oldest = p.iter().map(|s| s.post_timestamp).min().unwrap();
        assert_eq!(oldest, 103, "posts 100..=102 were overwritten");
        // The scan starts at the oldest slot, so delivery is in order.
        let first = p.next_for(&B, 0, 10_000, 2).unwrap();
        assert_eq!(first.post_timestamp, 103);
    }

    #[test]
    fn next_for_applies_the_gates() {
        let mut p = Posts::new();
        p.store(&A, b"one", 100);
        p.store(&B, b"two", 101);
        // Too fresh: needs rtc >= ts + 2.
        assert!(p.next_for(&B, 0, 101, 2).is_none());
        assert_eq!(p.next_for(&B, 0, 102, 2).unwrap().text_bytes(), b"one");
        // The author never gets its own post.
        assert_eq!(p.next_for(&A, 0, 200, 2).unwrap().text_bytes(), b"two");
        // Already synced.
        assert!(p.next_for(&B, 100, 200, 2).is_none());
        assert!(p.next_for(&A, 101, 200, 2).is_none());
    }

    #[test]
    fn unsynced_count_skips_own_and_synced() {
        let mut p = Posts::new();
        p.store(&A, b"1", 10);
        p.store(&A, b"2", 11);
        p.store(&B, b"3", 12);
        assert_eq!(p.unsynced_count(&B, 0), 2);
        assert_eq!(p.unsynced_count(&A, 0), 1);
        assert_eq!(p.unsynced_count(&B, 10), 1);
        assert_eq!(p.unsynced_count(&B, 11), 0);
    }

    #[test]
    fn debug_hides_the_text() {
        let mut p = Posts::new();
        p.store(&A, b"secret text", 1);
        let s = std::format!("{:?}", p.slots[0]);
        assert!(!s.contains("secret"), "{s}");
    }
}
