//! Playback queue state machine (pure, UI-free, network-free).
//!
//! # Model
//!
//! * `items` is the canonical list of queued tracks: entries are only appended
//!   here and removed by index.
//! * `order` is always a permutation of `0..items.len()` describing playback
//!   order: `order[i]` is the canonical index of the entry played at order
//!   position `i`.
//! * `cursor` is an index into `order` (`None` = stopped, no current entry).
//!
//! Every mutating operation preserves those invariants, so `current()`,
//! `playback_order()` and `upcoming()` are always consistent.

use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::api::models::Track;
use crate::config::RepeatMode;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueTrack {
    pub id: u64,
    pub title: String,
    /// All artists joined for display.
    pub artists: String,
    /// Primary (first navigable) artist name, used when opening the artist page.
    #[serde(default)]
    pub artist: String,
    /// Numeric Tidal id of the primary artist when known.
    #[serde(default)]
    pub artist_id: Option<u64>,
    pub album: String,
    pub album_id: Option<u64>,
    pub cover: Option<String>,
    pub duration: u32,
    pub quality_badge: Option<String>,
    pub playlist_item_id: Option<String>,
}

// Explicit `Default` impl (rather than a derive) per the queue interface contract.
#[allow(clippy::derivable_impls)]
impl Default for QueueTrack {
    fn default() -> Self {
        Self {
            id: 0,
            title: String::new(),
            artists: String::new(),
            artist: String::new(),
            artist_id: None,
            album: String::new(),
            album_id: None,
            cover: None,
            duration: 0,
            quality_badge: None,
            playlist_item_id: None,
        }
    }
}

impl From<&Track> for QueueTrack {
    fn from(track: &Track) -> Self {
        let target = track.artist_target();
        let artist_id = target.as_ref().map(|(id, _)| *id);
        let artist = target
            .map(|(_, name)| name)
            .unwrap_or_else(|| track.artist_name().to_owned());
        Self {
            id: track.id,
            title: track.title.clone(),
            artists: track.artist_names(),
            artist,
            artist_id,
            album: track.album_title().to_owned(),
            album_id: track.album_id(),
            cover: track.cover().map(str::to_owned),
            duration: track.duration,
            quality_badge: track.quality_badge().map(str::to_owned),
            playlist_item_id: track.playlist_item_id.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum NextAction {
    Play(QueueTrack),
    ReplayCurrent,
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PeekNext {
    Track(QueueTrack),
    ReplayCurrent,
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RemoveResult {
    Removed,
    CurrentAdvanced(QueueTrack),
    CurrentStopped,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueSnapshot {
    pub tracks: Vec<QueueTrack>,
    pub order: Vec<usize>,
    pub cursor: Option<usize>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

impl Default for QueueSnapshot {
    fn default() -> Self {
        Self {
            tracks: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Off,
        }
    }
}

/// Resolution of the next-entry rules shared by [`Queue::peek_next`] and
/// [`Queue::advance`] so the two can never disagree.
enum NextStep {
    PlayAt(usize),
    ReplayCurrent,
    Stop,
}

pub struct Queue {
    items: Vec<QueueTrack>,
    order: Vec<usize>,
    cursor: Option<usize>,
    shuffle: bool,
    repeat: RepeatMode,
    rng: StdRng,
}

/// Fixed seed used when seeding from OS entropy fails, so queue creation and
/// restoration never panic and shuffle keeps working.
const FALLBACK_RNG_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Seeds a [`StdRng`] from OS entropy through the fallible API.
fn os_entropy() -> Result<StdRng, rand::Error> {
    StdRng::from_rng(rand::rngs::OsRng)
}

/// Builds the queue RNG from a fallible seed source. If seeding fails (for
/// example when OS entropy is unavailable), falls back to a fixed seed instead
/// of panicking: shuffle order is not security-sensitive and playback keeps
/// working. A successful source is always used as-is.
fn seeded_rng_with<F>(source: F) -> StdRng
where
    F: FnOnce() -> Result<StdRng, rand::Error>,
{
    source().unwrap_or_else(|_| StdRng::seed_from_u64(FALLBACK_RNG_SEED))
}

impl Queue {
    /// Creates an empty queue with OS-seeded randomness.
    pub fn new(shuffle: bool, repeat: RepeatMode) -> Self {
        Self::new_with_rng_source(shuffle, repeat, os_entropy)
    }

    fn new_with_rng_source<F>(shuffle: bool, repeat: RepeatMode, source: F) -> Self
    where
        F: FnOnce() -> Result<StdRng, rand::Error>,
    {
        Self {
            items: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle,
            repeat,
            rng: seeded_rng_with(source),
        }
    }

    /// Creates an empty queue with an explicit RNG (deterministic tests).
    pub fn with_rng(shuffle: bool, repeat: RepeatMode, rng: StdRng) -> Self {
        Self {
            items: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle,
            repeat,
            rng,
        }
    }

    /// Replaces the queue with `tracks` and selects `start` as the current
    /// entry. Empty input or an out-of-range `start` clears the queue and
    /// returns `None`. With shuffle enabled `start` stays at `order[0]` and the
    /// remaining entries are shuffled after it.
    pub fn play_now(&mut self, tracks: &[QueueTrack], start: usize) -> Option<QueueTrack> {
        self.items.clear();
        self.order.clear();
        self.cursor = None;
        if tracks.is_empty() || start >= tracks.len() {
            return None;
        }
        self.items.extend_from_slice(tracks);
        if self.shuffle {
            let mut rest: Vec<usize> = (0..self.items.len()).filter(|&i| i != start).collect();
            rest.shuffle(&mut self.rng);
            self.order.push(start);
            self.order.extend(rest);
            self.cursor = Some(0);
        } else {
            self.order.extend(0..self.items.len());
            self.cursor = Some(start);
        }
        self.current().cloned()
    }

    /// Appends `tracks` to the queue without touching the cursor. With shuffle
    /// enabled the new indices are shuffled among themselves at the end.
    pub fn enqueue(&mut self, tracks: &[QueueTrack]) {
        if tracks.is_empty() {
            return;
        }
        let start = self.items.len();
        self.items.extend_from_slice(tracks);
        if self.shuffle {
            let mut new_order: Vec<usize> = (start..self.items.len()).collect();
            new_order.shuffle(&mut self.rng);
            self.order.extend(new_order);
        } else {
            self.order.extend(start..self.items.len());
        }
    }

    /// Appends `track` and inserts it right after the current entry
    /// (`order[0]` when stopped; the cursor does not change).
    pub fn play_next(&mut self, track: QueueTrack) {
        let index = self.items.len();
        self.items.push(track);
        let position = self.cursor.map_or(0, |cursor| cursor + 1);
        self.order.insert(position, index);
    }

    /// Off -> on keeps `order[..=cursor]` fixed and shuffles only the future
    /// (or the whole order when stopped). On -> off restores identity order and
    /// re-anchors the cursor to the canonical index of the current entry.
    pub fn toggle_shuffle(&mut self) {
        if !self.shuffle {
            self.shuffle = true;
            match self.cursor {
                Some(cursor) => {
                    let suffix_start = (cursor + 1).min(self.order.len());
                    self.order[suffix_start..].shuffle(&mut self.rng);
                }
                None => self.order.shuffle(&mut self.rng),
            }
        } else {
            let current = self
                .cursor
                .and_then(|cursor| self.order.get(cursor))
                .copied();
            self.shuffle = false;
            self.order = (0..self.items.len()).collect();
            self.cursor = current;
        }
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = mode;
    }

    /// Resolves what comes after the cursor.
    ///
    /// * `auto` (natural track end) with [`RepeatMode::Track`] and a current
    ///   entry replays the current track.
    /// * Otherwise a next entry in `order` is played.
    /// * At the end, [`RepeatMode::Queue`] wraps to `order[0]` while the queue
    ///   is non-empty (even if stopped).
    /// * Anything else stops.
    fn next_step(&self, auto: bool) -> NextStep {
        if auto && self.repeat == RepeatMode::Track && self.cursor.is_some() {
            return NextStep::ReplayCurrent;
        }
        if let Some(cursor) = self.cursor
            && cursor + 1 < self.order.len()
        {
            return NextStep::PlayAt(cursor + 1);
        }
        if self.repeat == RepeatMode::Queue && !self.order.is_empty() {
            return NextStep::PlayAt(0);
        }
        NextStep::Stop
    }

    /// Pure preview of [`Queue::advance`]; never mutates the queue.
    pub fn peek_next(&self, auto: bool) -> PeekNext {
        match self.next_step(auto) {
            NextStep::PlayAt(position) => {
                match self
                    .order
                    .get(position)
                    .and_then(|&canonical| self.items.get(canonical))
                {
                    Some(track) => PeekNext::Track(track.clone()),
                    None => PeekNext::Stop,
                }
            }
            NextStep::ReplayCurrent => PeekNext::ReplayCurrent,
            NextStep::Stop => PeekNext::Stop,
        }
    }

    /// Moves to the next entry (`auto` = natural end of the current track;
    /// `false` = manual next). See [`Queue::peek_next`] for the rules.
    pub fn advance(&mut self, auto: bool) -> NextAction {
        match self.next_step(auto) {
            NextStep::PlayAt(position) => {
                self.cursor = Some(position);
                match self.current() {
                    Some(track) => NextAction::Play(track.clone()),
                    None => {
                        self.cursor = None;
                        NextAction::Stop
                    }
                }
            }
            NextStep::ReplayCurrent => NextAction::ReplayCurrent,
            NextStep::Stop => {
                self.cursor = None;
                NextAction::Stop
            }
        }
    }

    /// "Previous" button behaviour: stops when there is no current entry.
    /// Otherwise, after 3 s of playback it restarts the current track; before
    /// that it goes back one entry in `order` (restarting the current one when
    /// already at `order[0]`).
    pub fn previous(&mut self, position_secs: f64) -> NextAction {
        match self.cursor {
            None => NextAction::Stop,
            Some(_) if position_secs > 3.0 => NextAction::ReplayCurrent,
            Some(cursor) if cursor > 0 => {
                self.cursor = Some(cursor - 1);
                match self.current() {
                    Some(track) => NextAction::Play(track.clone()),
                    None => NextAction::Stop,
                }
            }
            Some(_) => NextAction::ReplayCurrent,
        }
    }

    /// Makes the entry at `order_pos` current. Out-of-range positions return
    /// `None` and leave the cursor untouched.
    pub fn jump_to(&mut self, order_pos: usize) -> Option<QueueTrack> {
        if order_pos >= self.order.len() {
            return None;
        }
        self.cursor = Some(order_pos);
        self.current().cloned()
    }

    /// Removes the entry at `order_pos` from both `order` and `items`.
    ///
    /// Removing a non-current entry returns [`RemoveResult::Removed`] and
    /// shifts the cursor left when the removal happened before it. Removing
    /// the current entry advances to the next entry at the same position, or
    /// wraps to `order[0]` under [`RepeatMode::Queue`] when the removed entry
    /// was last; otherwise it stops. Out-of-range positions are a no-op.
    pub fn remove_at(&mut self, order_pos: usize) -> RemoveResult {
        if order_pos >= self.order.len() {
            return RemoveResult::Removed;
        }
        let removed_current = self.cursor == Some(order_pos);
        let canonical = self.order[order_pos];
        self.items.remove(canonical);
        for index in &mut self.order {
            if *index > canonical {
                *index -= 1;
            }
        }
        self.order.remove(order_pos);

        if removed_current {
            if order_pos < self.order.len() {
                self.cursor = Some(order_pos);
                match self.current() {
                    Some(track) => RemoveResult::CurrentAdvanced(track.clone()),
                    None => {
                        self.cursor = None;
                        RemoveResult::CurrentStopped
                    }
                }
            } else if self.repeat == RepeatMode::Queue && !self.order.is_empty() {
                self.cursor = Some(0);
                match self.current() {
                    Some(track) => RemoveResult::CurrentAdvanced(track.clone()),
                    None => {
                        self.cursor = None;
                        RemoveResult::CurrentStopped
                    }
                }
            } else {
                self.cursor = None;
                RemoveResult::CurrentStopped
            }
        } else {
            if let Some(cursor) = self.cursor
                && order_pos < cursor
            {
                self.cursor = Some(cursor - 1);
            }
            RemoveResult::Removed
        }
    }

    /// Drops every entry after the cursor from `order` and `items`, keeping
    /// history and the current entry. Canonical indices are compacted so the
    /// queue invariants still hold. No-op when stopped.
    pub fn clear_upcoming(&mut self) {
        let Some(cursor) = self.cursor else {
            return;
        };
        if cursor + 1 >= self.order.len() {
            return;
        }
        let kept_order: Vec<usize> = self.order[..=cursor].to_vec();
        // Rank of each kept canonical index among the kept indices, in
        // canonical order: old canonical index -> new canonical index.
        let mut kept_canonical = kept_order.clone();
        kept_canonical.sort_unstable();
        let mut new_index = vec![usize::MAX; self.items.len()];
        for (rank, &old_index) in kept_canonical.iter().enumerate() {
            new_index[old_index] = rank;
        }
        let old_items = std::mem::take(&mut self.items);
        self.items = old_items
            .into_iter()
            .enumerate()
            .filter(|(old_index, _)| new_index[*old_index] != usize::MAX)
            .map(|(_, item)| item)
            .collect();
        self.order = kept_order
            .into_iter()
            .map(|old_index| new_index[old_index])
            .collect();
        self.cursor = Some(cursor);
    }

    /// Moves the entry at `from` to `to` in `order`; the cursor follows the
    /// same canonical track it pointed at. Out-of-range indices are a no-op.
    pub fn move_order(&mut self, from: usize, to: usize) {
        if from >= self.order.len() || to >= self.order.len() || from == to {
            return;
        }
        let current = self
            .cursor
            .and_then(|cursor| self.order.get(cursor))
            .copied();
        let moved = self.order.remove(from);
        self.order.insert(to, moved);
        self.cursor =
            current.and_then(|canonical| self.order.iter().position(|&index| index == canonical));
    }

    /// Advances past a track that failed to play. Unlike [`Queue::advance`],
    /// [`RepeatMode::Track`] is treated as off and [`RepeatMode::Queue`] never
    /// wraps: if a next entry exists it is played, otherwise the queue stops.
    /// Never returns [`NextAction::ReplayCurrent`].
    pub fn on_playback_failure(&mut self) -> NextAction {
        if let Some(cursor) = self.cursor
            && cursor + 1 < self.order.len()
        {
            self.cursor = Some(cursor + 1);
            if let Some(track) = self.current() {
                return NextAction::Play(track.clone());
            }
        }
        self.cursor = None;
        NextAction::Stop
    }

    pub fn snapshot(&self) -> QueueSnapshot {
        QueueSnapshot {
            tracks: self.items.clone(),
            order: self.order.clone(),
            cursor: self.cursor,
            shuffle: self.shuffle,
            repeat: self.repeat,
        }
    }

    /// Rebuilds a queue from a snapshot. If `order` is not a valid permutation
    /// of `0..tracks.len()` or `cursor` is out of range (including `Some` for
    /// an empty order), returns an empty queue with `shuffle`/`repeat` still
    /// taken from the snapshot. Never panics, even if OS entropy is unavailable.
    pub fn restore(snap: QueueSnapshot) -> Self {
        Self::restore_with_rng_source(snap, os_entropy)
    }

    fn restore_with_rng_source<F>(snap: QueueSnapshot, source: F) -> Self
    where
        F: FnOnce() -> Result<StdRng, rand::Error>,
    {
        let valid_order = is_permutation(&snap.order, snap.tracks.len());
        let valid_cursor = match snap.cursor {
            Some(cursor) => cursor < snap.order.len(),
            None => true,
        };
        let rng = seeded_rng_with(source);
        if valid_order && valid_cursor {
            Self {
                items: snap.tracks,
                order: snap.order,
                cursor: snap.cursor,
                shuffle: snap.shuffle,
                repeat: snap.repeat,
                rng,
            }
        } else {
            Self {
                items: Vec::new(),
                order: Vec::new(),
                cursor: None,
                shuffle: snap.shuffle,
                repeat: snap.repeat,
                rng,
            }
        }
    }

    pub fn current(&self) -> Option<&QueueTrack> {
        let cursor = self.cursor?;
        let canonical = *self.order.get(cursor)?;
        self.items.get(canonical)
    }

    pub fn current_order_index(&self) -> Option<usize> {
        self.cursor.filter(|&cursor| cursor < self.order.len())
    }

    /// Tracks in current playback order (all entries, including history).
    pub fn playback_order(&self) -> Vec<&QueueTrack> {
        self.order
            .iter()
            .filter_map(|&canonical| self.items.get(canonical))
            .collect()
    }

    /// Entries after the cursor in playback order; empty when stopped.
    pub fn upcoming(&self) -> Vec<&QueueTrack> {
        let Some(cursor) = self.cursor else {
            return Vec::new();
        };
        let start = (cursor + 1).min(self.order.len());
        self.order[start..]
            .iter()
            .filter_map(|&canonical| self.items.get(canonical))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat
    }
}

fn is_permutation(order: &[usize], len: usize) -> bool {
    if order.len() != len {
        return false;
    }
    let mut seen = vec![false; len];
    for &index in order {
        match seen.get_mut(index) {
            Some(flag) if !*flag => *flag = true,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{Album, ArtistRef, MediaMetadata, Track};
    use rand::RngCore;
    use rand::seq::SliceRandom;

    const SEED: u64 = 0x5EED_2026;

    fn seeded_rng(seed: u64) -> StdRng {
        use rand::SeedableRng as _;
        StdRng::seed_from_u64(seed)
    }

    fn seeded(shuffle: bool, repeat: RepeatMode) -> Queue {
        Queue::with_rng(shuffle, repeat, seeded_rng(SEED))
    }

    fn track(id: u64) -> QueueTrack {
        QueueTrack {
            id,
            title: format!("Track {id}"),
            artists: format!("Artist {id}"),
            artist: format!("Artist {id}"),
            artist_id: Some(id),
            album: format!("Album {id}"),
            album_id: Some(1_000 + id),
            cover: Some(format!("cover-{id}")),
            duration: 120 + id as u32,
            quality_badge: Some("MAX".to_owned()),
            playlist_item_id: Some(format!("item-{id}")),
        }
    }

    fn tracks(ids: &[u64]) -> Vec<QueueTrack> {
        ids.iter().copied().map(track).collect()
    }

    fn order_ids(queue: &Queue) -> Vec<u64> {
        queue.playback_order().into_iter().map(|t| t.id).collect()
    }

    fn upcoming_ids(queue: &Queue) -> Vec<u64> {
        queue.upcoming().into_iter().map(|t| t.id).collect()
    }

    fn current_id(queue: &Queue) -> Option<u64> {
        queue.current().map(|t| t.id)
    }

    fn state(queue: &Queue) -> (Vec<u64>, Option<u64>, Option<usize>, Vec<u64>) {
        (
            order_ids(queue),
            current_id(queue),
            queue.current_order_index(),
            upcoming_ids(queue),
        )
    }

    /// Deterministic helper: shuffles `indices` with `rng` (reference mirror of
    /// the queue's shuffle calls, independent from the queue's own RNG).
    fn shuffle_reference(indices: &mut [usize], rng: &mut StdRng) {
        indices.shuffle(rng);
    }

    /// RNG source that always fails, simulating an unavailable OS entropy source.
    struct FailingRng;

    impl RngCore for FailingRng {
        fn next_u32(&mut self) -> u32 {
            unreachable!("a failing entropy source must not produce random data")
        }

        fn next_u64(&mut self) -> u64 {
            unreachable!("a failing entropy source must not produce random data")
        }

        fn fill_bytes(&mut self, _dest: &mut [u8]) {
            unreachable!("a failing entropy source must not fill bytes")
        }

        fn try_fill_bytes(&mut self, _dest: &mut [u8]) -> Result<(), rand::Error> {
            Err(rand::Error::new("entropy unavailable"))
        }
    }

    fn failing_entropy() -> Result<StdRng, rand::Error> {
        StdRng::from_rng(FailingRng)
    }

    #[test]
    fn play_now_replaces_and_selects_start() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_order_index(), None);
        assert!(queue.playback_order().is_empty());
        assert!(queue.upcoming().is_empty());

        let first = tracks(&[1, 2, 3, 4]);
        assert_eq!(queue.play_now(&first, 2), Some(track(3)));
        assert_eq!(queue.len(), 4);
        assert!(!queue.is_empty());
        assert_eq!(current_id(&queue), Some(3));
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(order_ids(&queue), vec![1, 2, 3, 4]);
        assert_eq!(upcoming_ids(&queue), vec![4]);

        let second = tracks(&[9, 8]);
        assert_eq!(queue.play_now(&second, 0), Some(track(9)));
        assert_eq!(queue.len(), 2);
        assert_eq!(order_ids(&queue), vec![9, 8]);
        assert_eq!(current_id(&queue), Some(9));
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(upcoming_ids(&queue), vec![8]);

        // Empty input clears the queue.
        assert_eq!(queue.play_now(&[], 0), None);
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_order_index(), None);
        assert!(queue.playback_order().is_empty());
        assert!(queue.upcoming().is_empty());

        assert_eq!(queue.play_now(&tracks(&[5, 6]), 0), Some(track(5)));
        // Out-of-range start clears the queue too.
        assert_eq!(queue.play_now(&tracks(&[5, 6]), 2), None);
        assert!(queue.is_empty());
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_order_index(), None);
        assert!(queue.playback_order().is_empty());
        assert!(queue.upcoming().is_empty());
        assert!(!queue.shuffle_enabled());
        assert_eq!(queue.repeat_mode(), RepeatMode::Off);
    }

    #[test]
    fn play_now_with_shuffle_keeps_start_first() {
        let input = tracks(&[11, 12, 13, 14, 15]);
        let mut expected_ids: Vec<u64> = input.iter().map(|t| t.id).collect();
        expected_ids.sort_unstable();
        let mut saw_non_reverse = false;

        for start in 0..input.len() {
            let mut queue = Queue::with_rng(true, RepeatMode::Queue, seeded_rng(SEED));
            assert_eq!(queue.play_now(&input, start), Some(input[start].clone()));
            assert_eq!(queue.current_order_index(), Some(0));
            assert_eq!(current_id(&queue), Some(input[start].id));
            let order = order_ids(&queue);
            assert_eq!(order.len(), input.len());
            assert_eq!(order[0], input[start].id);
            let mut sorted = order.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, expected_ids);
            assert_eq!(upcoming_ids(&queue), order[1..].to_vec());

            // Independent reference: `order[0] = start`, remaining canonical
            // indices shuffled by a separate RNG seeded with the same seed.
            let mut reference_rng = seeded_rng(SEED);
            let mut reference_rest: Vec<usize> = (0..input.len()).filter(|&i| i != start).collect();
            shuffle_reference(&mut reference_rest, &mut reference_rng);
            let mut reference_ids = vec![input[start].id];
            reference_ids.extend(reference_rest.iter().map(|&i| input[i].id));
            assert_eq!(
                order, reference_ids,
                "play_now shuffle must follow the injected RNG (start={start})"
            );
            let mut reversed_rest: Vec<u64> = (0..input.len())
                .filter(|&i| i != start)
                .map(|i| input[i].id)
                .collect();
            reversed_rest.reverse();
            if reference_ids[1..] != reversed_rest[..] {
                saw_non_reverse = true;
            }
        }
        // At least one fixture must distinguish an RNG shuffle from reversing.
        assert!(
            saw_non_reverse,
            "reference shuffle should not be a plain reversal for every start"
        );

        // Out-of-range start clears even when shuffle is enabled.
        let mut queue = seeded(true, RepeatMode::Queue);
        assert_eq!(queue.play_now(&tracks(&[1, 2, 3]), 3), None);
        assert!(queue.is_empty());
        assert_eq!(queue.current(), None);
        assert!(queue.playback_order().is_empty());
    }

    #[test]
    fn advance_walks_order_and_stops_at_end_without_repeat() {
        let mut queue = seeded(true, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3, 4]), 1);
        // Independent reference for the shuffled order: start 1 first, rest
        // (canonical indices 0, 2, 3) shuffled by a separate identically seeded RNG.
        let mut reference_rng = seeded_rng(SEED);
        let mut reference_rest = vec![0usize, 2, 3];
        shuffle_reference(&mut reference_rest, &mut reference_rng);
        let mut reference_ids = vec![2u64];
        reference_ids.extend(reference_rest.iter().map(|&i| i as u64 + 1));
        let expected = order_ids(&queue);
        assert_eq!(expected, reference_ids);
        assert_eq!(expected[0], 2);
        assert_eq!(current_id(&queue), Some(2));

        assert_eq!(queue.advance(true), NextAction::Play(track(expected[1])));
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(expected[1]));
        assert_eq!(queue.advance(false), NextAction::Play(track(expected[2])));
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(queue.advance(true), NextAction::Play(track(expected[3])));
        assert_eq!(queue.current_order_index(), Some(3));
        assert!(queue.upcoming().is_empty());

        // End of queue without repeat stops and clears the cursor.
        assert_eq!(queue.advance(true), NextAction::Stop);
        assert_eq!(queue.current_order_index(), None);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.len(), 4);
        assert_eq!(order_ids(&queue), expected);
        // Calling advance again while stopped keeps returning Stop.
        assert_eq!(queue.advance(false), NextAction::Stop);
        assert_eq!(queue.current(), None);
    }

    #[test]
    fn repeat_track_replays_on_auto_only_manual_advances() {
        let mut queue = Queue::new(false, RepeatMode::Track);
        queue.play_now(&tracks(&[1, 2, 3]), 0);

        assert_eq!(queue.peek_next(true), PeekNext::ReplayCurrent);
        assert_eq!(queue.advance(true), NextAction::ReplayCurrent);
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        // Replay does not consume the queue.
        assert_eq!(upcoming_ids(&queue), vec![2, 3]);

        // Manual next still moves forward with repeat-one.
        assert_eq!(queue.advance(false), NextAction::Play(track(2)));
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.advance(true), NextAction::ReplayCurrent);
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(2));

        assert_eq!(queue.jump_to(2), Some(track(3)));
        assert_eq!(queue.peek_next(true), PeekNext::ReplayCurrent);
        assert_eq!(queue.advance(true), NextAction::ReplayCurrent);
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(3));

        // Manual next at the end stops even with repeat-one.
        assert_eq!(queue.advance(false), NextAction::Stop);
        assert_eq!(queue.current_order_index(), None);
        assert_eq!(queue.current(), None);

        // Repeat-one needs a current track: a stopped queue does not "replay".
        assert_eq!(queue.advance(true), NextAction::Stop);
        assert_eq!(queue.peek_next(true), PeekNext::Stop);

        // Shuffled queue still replays the current shuffled entry on auto.
        let mut shuffled = seeded(true, RepeatMode::Track);
        shuffled.play_now(&tracks(&[1, 2, 3, 4]), 1);
        let order = order_ids(&shuffled);
        assert_eq!(order[0], 2);
        assert_eq!(shuffled.advance(true), NextAction::ReplayCurrent);
        assert_eq!(current_id(&shuffled), Some(2));
        assert_eq!(shuffled.advance(false), NextAction::Play(track(order[1])));
        assert_eq!(shuffled.advance(true), NextAction::ReplayCurrent);
        assert_eq!(current_id(&shuffled), Some(order[1]));
        assert_eq!(shuffled.current_order_index(), Some(1));
    }

    #[test]
    fn repeat_queue_wraps_at_end() {
        let mut queue = Queue::new(false, RepeatMode::Queue);
        queue.play_now(&tracks(&[1, 2, 3]), 0);
        assert_eq!(queue.advance(true), NextAction::Play(track(2)));
        assert_eq!(queue.advance(false), NextAction::Play(track(3)));
        assert!(queue.upcoming().is_empty());
        assert_eq!(queue.peek_next(true), PeekNext::Track(track(1)));
        assert_eq!(queue.peek_next(false), PeekNext::Track(track(1)));
        assert_eq!(queue.advance(true), NextAction::Play(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![2, 3]);

        // Manual next wraps too.
        assert_eq!(queue.jump_to(2), Some(track(3)));
        assert_eq!(queue.advance(false), NextAction::Play(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));

        // Wrap follows playback order (shuffle) and never canonical order.
        let mut shuffled = seeded(true, RepeatMode::Queue);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 3);
        let order = order_ids(&shuffled);
        assert_eq!(order[0], 4);
        let mut walked = vec![current_id(&shuffled).unwrap()];
        for _ in 0..order.len() {
            match shuffled.advance(true) {
                NextAction::Play(t) => walked.push(t.id),
                other => panic!("unexpected action {other:?}"),
            }
        }
        let mut cycle = order[1..].to_vec();
        cycle.push(order[0]);
        assert_eq!(walked[0], order[0]);
        assert_eq!(walked[1..], cycle[..]);
        assert_eq!(shuffled.current_order_index(), Some(0));
        assert_eq!(current_id(&shuffled), Some(order[0]));

        // A single-track queue wraps onto itself.
        let mut single = Queue::new(false, RepeatMode::Queue);
        single.play_now(&tracks(&[7]), 0);
        assert_eq!(single.peek_next(true), PeekNext::Track(track(7)));
        assert_eq!(single.advance(true), NextAction::Play(track(7)));
        assert_eq!(single.current_order_index(), Some(0));
        assert_eq!(single.advance(false), NextAction::Play(track(7)));

        // A stopped non-empty queue starts at order[0] under repeat-queue.
        let mut stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![2, 0, 1],
            cursor: None,
            shuffle: true,
            repeat: RepeatMode::Queue,
        });
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.peek_next(true), PeekNext::Track(track(3)));
        assert_eq!(stopped.advance(true), NextAction::Play(track(3)));
        assert_eq!(stopped.current_order_index(), Some(0));
        assert_eq!(current_id(&stopped), Some(3));
        assert_eq!(order_ids(&stopped), vec![3, 1, 2]);
    }

    #[test]
    fn previous_restarts_after_three_seconds_and_goes_back_before() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(current_id(&queue), Some(3));

        for pos in [3.001, 4.0, 60.0, f64::INFINITY] {
            assert_eq!(queue.previous(pos), NextAction::ReplayCurrent);
            assert_eq!(queue.current_order_index(), Some(2));
            assert_eq!(current_id(&queue), Some(3));
        }

        // 3.0 is not "after three seconds": it goes back.
        assert_eq!(queue.previous(3.0), NextAction::Play(track(2)));
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.previous(0.0), NextAction::Play(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));

        // At the first entry (before three seconds) the current track restarts.
        assert_eq!(queue.previous(2.5), NextAction::ReplayCurrent);
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![2, 3]);

        // No current track: Stop regardless of position, never ReplayCurrent.
        let mut empty = Queue::new(false, RepeatMode::Off);
        assert_eq!(empty.previous(0.5), NextAction::Stop);
        assert_eq!(empty.previous(3.0), NextAction::Stop);
        assert_eq!(empty.previous(3.001), NextAction::Stop);
        assert_eq!(empty.previous(60.0), NextAction::Stop);
        assert_eq!(empty.previous(f64::INFINITY), NextAction::Stop);
        assert_eq!(empty.current(), None);
        assert_eq!(empty.current_order_index(), None);

        let mut ended = Queue::new(false, RepeatMode::Off);
        ended.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(ended.advance(true), NextAction::Stop);
        assert_eq!(ended.current(), None);
        assert_eq!(ended.previous(0.5), NextAction::Stop);
        assert_eq!(ended.previous(3.001), NextAction::Stop);
        assert_eq!(ended.previous(60.0), NextAction::Stop);
        assert_eq!(ended.previous(f64::INFINITY), NextAction::Stop);
        assert_eq!(ended.current_order_index(), None);
        assert_eq!(ended.len(), 3);

        // A non-empty stopped queue under repeat-queue also stops on previous > 3 s.
        let mut stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![0, 1, 2],
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Queue,
        });
        assert_eq!(stopped.previous(4.0), NextAction::Stop);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);
        assert_eq!(order_ids(&stopped), vec![1, 2, 3]);

        // Goes back along the shuffled order.
        let mut shuffled = seeded(true, RepeatMode::Off);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 2);
        let order = order_ids(&shuffled);
        assert_eq!(current_id(&shuffled), Some(order[0]));
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[1])));
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[2])));
        assert_eq!(shuffled.previous(1.0), NextAction::Play(track(order[1])));
        assert_eq!(shuffled.current_order_index(), Some(1));
        assert_eq!(shuffled.previous(2.9), NextAction::Play(track(order[0])));
        assert_eq!(shuffled.current_order_index(), Some(0));
        assert_eq!(shuffled.previous(0.1), NextAction::ReplayCurrent);
        assert_eq!(shuffled.current_order_index(), Some(0));
        assert_eq!(current_id(&shuffled), Some(order[0]));
    }

    #[test]
    fn play_next_inserts_right_after_current() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 0);
        queue.play_next(track(99));
        assert_eq!(queue.len(), 4);
        assert_eq!(order_ids(&queue), vec![1, 99, 2, 3]);
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![99, 2, 3]);

        assert_eq!(queue.advance(true), NextAction::Play(track(99)));
        queue.play_next(track(88));
        assert_eq!(order_ids(&queue), vec![1, 99, 88, 2, 3]);
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(99));
        assert_eq!(upcoming_ids(&queue), vec![88, 2, 3]);

        // At the end of the queue the new track is simply appended.
        assert_eq!(queue.jump_to(4), Some(track(3)));
        queue.play_next(track(77));
        assert_eq!(order_ids(&queue), vec![1, 99, 88, 2, 3, 77]);
        assert_eq!(queue.current_order_index(), Some(4));
        assert_eq!(current_id(&queue), Some(3));

        // With no current entry the new track goes to order[0] and playback stays stopped.
        let mut stopped = Queue::new(false, RepeatMode::Off);
        stopped.play_next(track(5));
        assert_eq!(stopped.len(), 1);
        assert_eq!(order_ids(&stopped), vec![5]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);
        assert!(stopped.upcoming().is_empty());
        stopped.play_next(track(6));
        assert_eq!(order_ids(&stopped), vec![6, 5]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);

        // Shuffle on: play-next still inserts right after the current entry.
        let mut shuffled = seeded(true, RepeatMode::Off);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 1);
        let before = order_ids(&shuffled);
        assert_eq!(before[0], 2);
        shuffled.play_next(track(99));
        let mut expected = before.clone();
        expected.insert(1, 99);
        assert_eq!(order_ids(&shuffled), expected);
        assert_eq!(shuffled.current_order_index(), Some(0));
        assert_eq!(current_id(&shuffled), Some(2));
        assert_eq!(upcoming_ids(&shuffled)[0], 99);
    }

    #[test]
    fn enqueue_appends_without_changing_current() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2]), 0);
        queue.enqueue(&[track(3), track(4)]);
        assert_eq!(queue.len(), 4);
        assert_eq!(order_ids(&queue), vec![1, 2, 3, 4]);
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![2, 3, 4]);

        queue.enqueue(&[]);
        assert_eq!(queue.len(), 4);
        assert_eq!(order_ids(&queue), vec![1, 2, 3, 4]);

        // Enqueue on an empty queue leaves it stopped.
        let mut stopped = Queue::new(false, RepeatMode::Off);
        stopped.enqueue(&tracks(&[1, 2, 3]));
        assert_eq!(order_ids(&stopped), vec![1, 2, 3]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);
        assert!(stopped.upcoming().is_empty());

        // Shuffle on: new indices are shuffled among themselves and appended at the end.
        let mut shuffled = Queue::with_rng(true, RepeatMode::Off, seeded_rng(SEED));
        shuffled.enqueue(&tracks(&[1, 2, 3, 4, 5, 6]));
        assert_eq!(shuffled.len(), 6);
        assert_eq!(shuffled.current(), None);
        assert_eq!(shuffled.current_order_index(), None);
        let first_order = order_ids(&shuffled);
        let mut first_sorted = first_order.clone();
        first_sorted.sort_unstable();
        assert_eq!(first_sorted, vec![1, 2, 3, 4, 5, 6]);

        // Independent reference: shuffle the six new canonical indices with a
        // separate RNG seeded identically.
        let mut reference_rng = seeded_rng(SEED);
        let mut reference_new: Vec<usize> = (0..6).collect();
        shuffle_reference(&mut reference_new, &mut reference_rng);
        let reference_first: Vec<u64> = reference_new.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(
            first_order, reference_first,
            "enqueue shuffle must follow the injected RNG"
        );
        assert_ne!(
            reference_first,
            vec![6, 5, 4, 3, 2, 1],
            "fixture must distinguish an RNG shuffle from reversing"
        );

        // Existing order is untouched; only the newly enqueued tail is shuffled
        // by the same RNG stream advanced through play_now's shuffle first.
        let mut mixed = Queue::with_rng(true, RepeatMode::Off, seeded_rng(SEED + 1));
        mixed.play_now(&tracks(&[1, 2, 3, 4]), 1);
        let before = order_ids(&mixed);
        let cursor_before = mixed.current_order_index();
        let current_before = current_id(&mixed);
        mixed.enqueue(&tracks(&[5, 6, 7, 8, 9]));
        let after = order_ids(&mixed);
        assert_eq!(mixed.len(), 9);
        assert_eq!(mixed.current_order_index(), cursor_before);
        assert_eq!(current_id(&mixed), current_before);
        assert_eq!(cursor_before, Some(0));
        assert_eq!(current_before, Some(2));
        let mut tail = after[before.len()..].to_vec();
        tail.sort_unstable();
        assert_eq!(tail, vec![5, 6, 7, 8, 9]);

        // Reference mirrors both shuffle calls on one independent RNG stream.
        let mut mixed_rng = seeded_rng(SEED + 1);
        let mut reference_rest: Vec<usize> = (0..4).filter(|&i| i != 1).collect();
        shuffle_reference(&mut reference_rest, &mut mixed_rng);
        let mut reference_before = vec![1usize];
        reference_before.extend(reference_rest);
        let mut reference_before_ids: Vec<u64> =
            reference_before.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(before, reference_before_ids);
        let mut reference_tail: Vec<usize> = (4..9).collect();
        shuffle_reference(&mut reference_tail, &mut mixed_rng);
        reference_before_ids.extend(reference_tail.iter().map(|&i| (i + 1) as u64));
        assert_eq!(
            after, reference_before_ids,
            "enqueue must continue the RNG stream started by play_now shuffle"
        );
        assert_ne!(
            after[before.len()..],
            [9, 8, 7, 6, 5],
            "new tail fixture must distinguish an RNG shuffle from reversing"
        );
    }

    #[test]
    fn shuffle_keeps_current_shuffles_future_and_toggle_off_restores_order() {
        // Off -> on keeps the played prefix (through the cursor) fixed and shuffles only the future.
        let mut queue = Queue::with_rng(false, RepeatMode::Off, seeded_rng(SEED));
        queue.play_now(&tracks(&[1, 2, 3, 4, 5, 6, 7, 8]), 1);
        assert_eq!(queue.advance(true), NextAction::Play(track(3)));
        assert_eq!(queue.advance(true), NextAction::Play(track(4)));
        assert_eq!(queue.current_order_index(), Some(3));
        assert_eq!(current_id(&queue), Some(4));
        let prefix = [1, 2, 3, 4];

        queue.toggle_shuffle();
        assert!(queue.shuffle_enabled());
        assert_eq!(queue.current_order_index(), Some(3));
        assert_eq!(current_id(&queue), Some(4));
        let shuffled_order = order_ids(&queue);
        assert_eq!(shuffled_order[..4], prefix[..]);
        assert_eq!(shuffled_order.len(), 8);
        let mut sorted = shuffled_order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        // Independent reference: identity order with only order[4..] shuffled
        // by a separate RNG seeded identically.
        let mut reference_rng = seeded_rng(SEED);
        let mut reference_order: Vec<usize> = (0..8).collect();
        shuffle_reference(&mut reference_order[4..], &mut reference_rng);
        let reference_ids: Vec<u64> = reference_order.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(
            shuffled_order, reference_ids,
            "off -> on must shuffle the future with the injected RNG"
        );
        // The fixture must distinguish an RNG shuffle from reversing the suffix.
        assert_ne!(
            shuffled_order[4..],
            [8, 7, 6, 5],
            "future fixture must not be a plain reverse"
        );
        assert_eq!(upcoming_ids(&queue).len(), 4);

        // On -> off restores identity order and keeps the cursor on the same canonical track.
        queue.toggle_shuffle();
        assert!(!queue.shuffle_enabled());
        assert_eq!(order_ids(&queue), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(queue.current_order_index(), Some(3));
        assert_eq!(current_id(&queue), Some(4));
        assert_eq!(upcoming_ids(&queue), vec![5, 6, 7, 8]);

        // Toggling on again continues the same RNG stream for the suffix shuffle.
        queue.toggle_shuffle();
        assert!(queue.shuffle_enabled());
        let mut again_order: Vec<usize> = (0..8).collect();
        shuffle_reference(&mut again_order[4..], &mut reference_rng);
        let again_ids: Vec<u64> = again_order.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(
            order_ids(&queue),
            again_ids,
            "second off -> on must continue the injected RNG stream"
        );
        queue.toggle_shuffle();
        assert!(!queue.shuffle_enabled());
        assert_eq!(order_ids(&queue), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(queue.current_order_index(), Some(3));
        assert_eq!(current_id(&queue), Some(4));

        // On -> off after play_now in shuffle mode re-anchors the cursor to the canonical index.
        let mut replayed = Queue::with_rng(true, RepeatMode::Off, seeded_rng(SEED));
        replayed.play_now(&tracks(&[1, 2, 3, 4, 5, 6, 7, 8]), 5);
        assert_eq!(replayed.current_order_index(), Some(0));
        assert_eq!(current_id(&replayed), Some(6));
        let shuffled = order_ids(&replayed);
        assert_eq!(shuffled[0], 6);

        // Independent reference for play_now shuffle: start 5 first, rest shuffled.
        let mut play_rng = seeded_rng(SEED);
        let mut reference_rest: Vec<usize> = (0..8).filter(|&i| i != 5).collect();
        shuffle_reference(&mut reference_rest, &mut play_rng);
        let mut reference_play_order = vec![5usize];
        reference_play_order.extend(reference_rest);
        let reference_play: Vec<u64> = reference_play_order
            .iter()
            .map(|&i| (i + 1) as u64)
            .collect();
        assert_eq!(
            shuffled, reference_play,
            "play_now shuffle must follow the injected RNG"
        );
        assert_ne!(
            shuffled[1..],
            [8, 7, 5, 4, 3, 2, 1],
            "replayed fixture must not be a plain reverse"
        );
        replayed.toggle_shuffle();
        assert!(!replayed.shuffle_enabled());
        assert_eq!(order_ids(&replayed), vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(replayed.current_order_index(), Some(5));
        assert_eq!(current_id(&replayed), Some(6));
        assert_eq!(upcoming_ids(&replayed), vec![7, 8]);

        // Off -> on with no current entry shuffles the whole order; on -> off restores identity.
        let mut stopped = Queue::with_rng(false, RepeatMode::Off, seeded_rng(SEED + 2));
        stopped.enqueue(&tracks(&[1, 2, 3, 4, 5, 6, 7]));
        stopped.toggle_shuffle();
        assert!(stopped.shuffle_enabled());
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);
        let whole = order_ids(&stopped);
        let mut whole_sorted = whole.clone();
        whole_sorted.sort_unstable();
        assert_eq!(whole_sorted, vec![1, 2, 3, 4, 5, 6, 7]);

        // Independent reference: enqueue with shuffle off consumes no RNG, so the
        // whole-order shuffle starts from a fresh stream with the same seed.
        let mut whole_rng = seeded_rng(SEED + 2);
        let mut reference_whole: Vec<usize> = (0..7).collect();
        shuffle_reference(&mut reference_whole, &mut whole_rng);
        let reference_whole_ids: Vec<u64> =
            reference_whole.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(
            whole, reference_whole_ids,
            "off -> on with no current entry must shuffle the whole order with the injected RNG"
        );
        assert_ne!(
            whole,
            vec![7, 6, 5, 4, 3, 2, 1],
            "whole-order fixture must not be a plain reverse"
        );
        stopped.toggle_shuffle();
        assert!(!stopped.shuffle_enabled());
        assert_eq!(order_ids(&stopped), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);

        // Off -> on with the cursor on the last entry has no future to shuffle.
        let mut last = Queue::with_rng(false, RepeatMode::Off, seeded_rng(SEED));
        last.play_now(&tracks(&[1, 2, 3]), 2);
        last.toggle_shuffle();
        assert!(last.shuffle_enabled());
        assert_eq!(order_ids(&last), vec![1, 2, 3]);
        assert_eq!(last.current_order_index(), Some(2));
        assert_eq!(current_id(&last), Some(3));
        last.toggle_shuffle();
        assert!(!last.shuffle_enabled());
        assert_eq!(order_ids(&last), vec![1, 2, 3]);
        assert_eq!(last.current_order_index(), Some(2));
    }

    #[test]
    fn move_order_keeps_current_attached() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3, 4, 5]), 1);
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.current_order_index(), Some(1));

        // Move an entry from after the cursor to the front: cursor shifts with the current track.
        queue.move_order(4, 0);
        assert_eq!(order_ids(&queue), vec![5, 1, 2, 3, 4]);
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(upcoming_ids(&queue), vec![3, 4]);

        // Move the current entry itself to the end: cursor follows it.
        queue.move_order(2, 4);
        assert_eq!(order_ids(&queue), vec![5, 1, 3, 4, 2]);
        assert_eq!(queue.current_order_index(), Some(4));
        assert_eq!(current_id(&queue), Some(2));
        assert!(queue.upcoming().is_empty());

        // Move an entry from before the cursor; current stays attached.
        queue.move_order(3, 1);
        assert_eq!(order_ids(&queue), vec![5, 4, 1, 3, 2]);
        assert_eq!(queue.current_order_index(), Some(4));
        assert_eq!(current_id(&queue), Some(2));

        // Same-index and out-of-range moves are no-ops.
        let before = queue.snapshot();
        queue.move_order(0, 0);
        queue.move_order(0, 5);
        queue.move_order(5, 0);
        queue.move_order(9, 9);
        assert_eq!(order_ids(&queue), vec![5, 4, 1, 3, 2]);
        assert_eq!(queue.current_order_index(), Some(4));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.snapshot().order, before.order);
        assert_eq!(queue.snapshot().cursor, before.cursor);

        // Moving an entry to another slot behind the cursor shifts the cursor index.
        queue.move_order(0, 2);
        assert_eq!(order_ids(&queue), vec![4, 1, 5, 3, 2]);
        assert_eq!(queue.current_order_index(), Some(4));
        assert_eq!(current_id(&queue), Some(2));

        // Moving an entry from before the cursor to after it shifts the cursor left.
        let mut shift = Queue::new(false, RepeatMode::Off);
        shift.play_now(&tracks(&[1, 2, 3, 4, 5]), 3);
        assert_eq!(current_id(&shift), Some(4));
        assert_eq!(shift.current_order_index(), Some(3));
        shift.move_order(0, 4);
        assert_eq!(order_ids(&shift), vec![2, 3, 4, 5, 1]);
        assert_eq!(shift.current_order_index(), Some(2));
        assert_eq!(current_id(&shift), Some(4));

        // Stopped queue: order permutes, cursor stays None.
        let mut stopped = Queue::new(false, RepeatMode::Off);
        stopped.enqueue(&tracks(&[1, 2, 3]));
        stopped.move_order(0, 2);
        assert_eq!(order_ids(&stopped), vec![2, 3, 1]);
        assert_eq!(stopped.current_order_index(), None);
        assert_eq!(stopped.current(), None);
    }

    #[test]
    fn remove_at_before_after_current_and_wrap_cases() {
        // Removing a non-current entry after the cursor leaves the cursor alone.
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3, 4]), 0);
        assert_eq!(queue.remove_at(2), RemoveResult::Removed);
        assert_eq!(order_ids(&queue), vec![1, 2, 4]);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![2, 4]);

        // Removing a non-current entry before the cursor shifts the cursor left.
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3, 4, 5]), 3);
        assert_eq!(queue.remove_at(1), RemoveResult::Removed);
        assert_eq!(order_ids(&queue), vec![1, 3, 4, 5]);
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(4));
        assert_eq!(upcoming_ids(&queue), vec![5]);

        // Removing the current entry advances to the next entry at the same position.
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 1);
        assert_eq!(queue.remove_at(1), RemoveResult::CurrentAdvanced(track(3)));
        assert_eq!(order_ids(&queue), vec![1, 3]);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(3));
        assert!(queue.upcoming().is_empty());

        // Shuffled order: removing the current entry advances to the next in playback order.
        let mut shuffled = seeded(true, RepeatMode::Off);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 3);
        let before = order_ids(&shuffled);
        let mut expected = before.clone();
        expected.remove(0);
        match shuffled.remove_at(0) {
            RemoveResult::CurrentAdvanced(next) => assert_eq!(next.id, expected[0]),
            other => panic!("unexpected result {other:?}"),
        }
        assert_eq!(order_ids(&shuffled), expected);
        assert_eq!(shuffled.current_order_index(), Some(0));
        assert_eq!(current_id(&shuffled), Some(expected[0]));
        assert_eq!(shuffled.len(), 4);

        // Removing the current last entry with repeat off stops the queue.
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(queue.remove_at(2), RemoveResult::CurrentStopped);
        assert_eq!(order_ids(&queue), vec![1, 2]);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_order_index(), None);

        // Repeat-one does not wrap when removing the current last entry.
        let mut one = Queue::new(false, RepeatMode::Track);
        one.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(one.remove_at(2), RemoveResult::CurrentStopped);
        assert_eq!(one.current(), None);
        assert_eq!(order_ids(&one), vec![1, 2]);

        // Removing the current last entry with repeat-queue wraps to the first entry.
        let mut wrapping = Queue::new(false, RepeatMode::Queue);
        wrapping.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(
            wrapping.remove_at(2),
            RemoveResult::CurrentAdvanced(track(1))
        );
        assert_eq!(order_ids(&wrapping), vec![1, 2]);
        assert_eq!(wrapping.current_order_index(), Some(0));
        assert_eq!(current_id(&wrapping), Some(1));
        assert_eq!(upcoming_ids(&wrapping), vec![2]);

        // Shuffled + repeat-queue: wrap goes to order[0], not canonical index 0.
        let mut shuffled_wrap = seeded(true, RepeatMode::Queue);
        shuffled_wrap.play_now(&tracks(&[1, 2, 3, 4, 5]), 2);
        let before = order_ids(&shuffled_wrap);
        assert_eq!(shuffled_wrap.jump_to(4), Some(track(before[4])));
        assert_eq!(
            shuffled_wrap.remove_at(4),
            RemoveResult::CurrentAdvanced(track(before[0]))
        );
        assert_eq!(shuffled_wrap.current_order_index(), Some(0));
        assert_eq!(current_id(&shuffled_wrap), Some(before[0]));
        assert_eq!(order_ids(&shuffled_wrap), before[..4].to_vec());
        assert_eq!(upcoming_ids(&shuffled_wrap), before[1..4].to_vec());

        // Removing the only entry under repeat-queue stops (nothing left to wrap to).
        let mut single = Queue::new(false, RepeatMode::Queue);
        single.play_now(&tracks(&[7]), 0);
        assert_eq!(single.remove_at(0), RemoveResult::CurrentStopped);
        assert!(single.is_empty());
        assert_eq!(single.current(), None);

        // Shuffled: removing a non-current entry before/after the cursor keeps the current track.
        for pos in [0usize, 3usize, 5usize] {
            let mut q = seeded(true, RepeatMode::Off);
            q.play_now(&tracks(&[1, 2, 3, 4, 5, 6, 7]), 4);
            assert_eq!(q.advance(true), NextAction::Play(track(order_ids(&q)[1])));
            let before = order_ids(&q);
            let cursor_before = q.current_order_index().unwrap();
            let current_before = current_id(&q).unwrap();
            let removed_id = before[pos];
            assert_eq!(q.remove_at(pos), RemoveResult::Removed);
            let mut expected = before.clone();
            expected.remove(pos);
            assert_eq!(order_ids(&q), expected);
            assert_eq!(current_id(&q), Some(current_before));
            let expected_cursor = if pos < cursor_before {
                cursor_before - 1
            } else {
                cursor_before
            };
            assert_eq!(q.current_order_index(), Some(expected_cursor));
            assert_eq!(q.current().unwrap().id, current_before);
            assert_ne!(current_before, removed_id);
            assert_eq!(q.len(), 6);
        }

        // Out-of-range indices are a no-op.
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 1);
        let before = queue.snapshot();
        assert_eq!(queue.remove_at(3), RemoveResult::Removed);
        assert_eq!(queue.remove_at(usize::MAX), RemoveResult::Removed);
        assert_eq!(order_ids(&queue), vec![1, 2, 3]);
        assert_eq!(queue.current_order_index(), Some(1));
        assert_eq!(current_id(&queue), Some(2));
        assert_eq!(queue.snapshot().order, before.order);
        assert_eq!(queue.snapshot().cursor, before.cursor);
    }

    #[test]
    fn clear_upcoming_drops_only_future() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3, 4, 5]), 2);
        queue.clear_upcoming();
        assert_eq!(queue.len(), 3);
        assert_eq!(order_ids(&queue), vec![1, 2, 3]);
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(3));
        assert!(queue.upcoming().is_empty());
        assert_eq!(queue.advance(true), NextAction::Stop);

        // Repeat-queue wraps inside the retained prefix after clearing.
        let mut wrapping = Queue::new(false, RepeatMode::Queue);
        wrapping.play_now(&tracks(&[1, 2, 3, 4]), 2);
        wrapping.clear_upcoming();
        assert_eq!(order_ids(&wrapping), vec![1, 2, 3]);
        assert_eq!(wrapping.advance(true), NextAction::Play(track(1)));
        assert_eq!(wrapping.current_order_index(), Some(0));

        // Shuffled order: prefix history + current remain in playback order.
        let mut shuffled = seeded(true, RepeatMode::Off);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5, 6, 7, 8]), 5);
        let order = order_ids(&shuffled);
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[1])));
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[2])));
        let prefix = order[..3].to_vec();
        let current = prefix[2];
        shuffled.clear_upcoming();
        assert_eq!(shuffled.len(), 3);
        assert_eq!(order_ids(&shuffled), prefix);
        assert_eq!(shuffled.current_order_index(), Some(2));
        assert_eq!(current_id(&shuffled), Some(current));
        assert!(shuffled.upcoming().is_empty());

        // Canonical indices were compacted consistently: turning shuffle off yields
        // the canonical order of the remaining tracks with the cursor on `current`,
        // and the queue keeps working for further enqueues/advances.
        shuffled.toggle_shuffle();
        let mut expected_canonical = prefix.clone();
        expected_canonical.sort_unstable();
        assert_eq!(order_ids(&shuffled), expected_canonical);
        let expected_cursor = expected_canonical
            .iter()
            .position(|&id| id == current)
            .unwrap();
        assert_eq!(shuffled.current_order_index(), Some(expected_cursor));
        assert_eq!(current_id(&shuffled), Some(current));
        shuffled.enqueue(&tracks(&[101, 102]));
        let full = order_ids(&shuffled);
        assert_eq!(full.len(), 5);
        assert_eq!(full[..3], expected_canonical[..]);
        assert_eq!(full[3..], [101, 102]);
        let mut walked = vec![current];
        while let NextAction::Play(t) = shuffled.advance(false) {
            walked.push(t.id);
        }
        assert_eq!(walked, full[expected_cursor..]);

        // Shuffled + repeat-queue across the boundary of the retained prefix.
        let mut shuffled_wrap = Queue::with_rng(true, RepeatMode::Queue, seeded_rng(SEED + 3));
        shuffled_wrap.play_now(&tracks(&[1, 2, 3, 4, 5, 6]), 1);
        let order = order_ids(&shuffled_wrap);
        assert_eq!(
            shuffled_wrap.advance(true),
            NextAction::Play(track(order[1]))
        );
        shuffled_wrap.clear_upcoming();
        let prefix = order[..2].to_vec();
        assert_eq!(order_ids(&shuffled_wrap), prefix);
        assert_eq!(shuffled_wrap.current_order_index(), Some(1));
        assert_eq!(
            shuffled_wrap.advance(true),
            NextAction::Play(track(prefix[0]))
        );
        assert_eq!(shuffled_wrap.current_order_index(), Some(0));

        // No-op when stopped (no cursor).
        let mut stopped = Queue::new(false, RepeatMode::Off);
        stopped.enqueue(&tracks(&[1, 2, 3]));
        stopped.clear_upcoming();
        assert_eq!(order_ids(&stopped), vec![1, 2, 3]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);

        // No-op when the cursor is already on the last entry.
        let mut last = seeded(true, RepeatMode::Off);
        last.play_now(&tracks(&[1, 2, 3, 4]), 2);
        let before = order_ids(&last);
        assert_eq!(last.jump_to(3), Some(track(before[3])));
        last.clear_upcoming();
        assert_eq!(order_ids(&last), before);
        assert_eq!(last.current_order_index(), Some(3));
        assert_eq!(current_id(&last), Some(before[3]));

        // After a natural Stop (cursor None) clear_upcoming leaves the queue untouched.
        let mut ended = Queue::new(false, RepeatMode::Off);
        ended.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(ended.advance(true), NextAction::Stop);
        ended.clear_upcoming();
        assert_eq!(ended.len(), 3);
        assert_eq!(order_ids(&ended), vec![1, 2, 3]);
        assert_eq!(ended.current(), None);
    }

    #[test]
    fn peek_next_matches_advance_for_all_modes() {
        fn action_matches(peek: &PeekNext, action: &NextAction) -> bool {
            matches!(
                (peek, action),
                (PeekNext::Track(a), NextAction::Play(b)) if a == b
            ) || matches!(
                (peek, action),
                (PeekNext::ReplayCurrent, NextAction::ReplayCurrent)
                    | (PeekNext::Stop, NextAction::Stop)
            )
        }

        for repeat in [RepeatMode::Off, RepeatMode::Queue, RepeatMode::Track] {
            for shuffle in [false, true] {
                for auto in [false, true] {
                    let mut peeked = Queue::with_rng(shuffle, repeat, seeded_rng(SEED));
                    let mut advanced = Queue::with_rng(shuffle, repeat, seeded_rng(SEED));
                    peeked.play_now(&tracks(&[1, 2, 3, 4, 5]), 1);
                    advanced.play_now(&tracks(&[1, 2, 3, 4, 5]), 1);
                    assert_eq!(order_ids(&peeked), order_ids(&advanced));

                    for step in 0..10 {
                        let before = state(&peeked);
                        let peek = peeked.peek_next(auto);
                        let peek_again = peeked.peek_next(auto);
                        assert_eq!(peek, peek_again);
                        assert_eq!(
                            state(&peeked),
                            before,
                            "peek must not mutate (repeat={repeat:?}, shuffle={shuffle}, auto={auto}, step={step})"
                        );

                        let action = advanced.advance(auto);
                        assert!(
                            action_matches(&peek, &action),
                            "peek {peek:?} != action {action:?} (repeat={repeat:?}, shuffle={shuffle}, auto={auto}, step={step})"
                        );
                        if let NextAction::Play(track) = &action {
                            assert_eq!(Some(track), advanced.current());
                            assert_eq!(peek, PeekNext::Track(track.clone()));
                        }
                        // Advancing the peeked queue produces the same action and state.
                        assert_eq!(peeked.advance(auto), action);
                        assert_eq!(
                            state(&peeked),
                            state(&advanced),
                            "advance must match peek (repeat={repeat:?}, shuffle={shuffle}, auto={auto}, step={step})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn failure_advances_without_replay_or_wrap() {
        // Repeat-one: a failed track is never replayed; failure moves to the next track.
        let mut one = Queue::new(false, RepeatMode::Track);
        one.play_now(&tracks(&[1, 2, 3]), 0);
        assert_eq!(one.on_playback_failure(), NextAction::Play(track(2)));
        assert_eq!(one.current_order_index(), Some(1));
        assert_eq!(current_id(&one), Some(2));
        assert_eq!(one.on_playback_failure(), NextAction::Play(track(3)));
        assert_eq!(one.current_order_index(), Some(2));
        assert_eq!(one.on_playback_failure(), NextAction::Stop);
        assert_eq!(one.current_order_index(), None);
        assert_eq!(one.current(), None);

        // Repeat-queue: failure at the end stops instead of wrapping to the first track.
        let mut queue = Queue::new(false, RepeatMode::Queue);
        queue.play_now(&tracks(&[1, 2, 3]), 1);
        assert_eq!(queue.on_playback_failure(), NextAction::Play(track(3)));
        assert_eq!(queue.on_playback_failure(), NextAction::Stop);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.advance(true), NextAction::Play(track(1)));

        // Stopped queue (even non-empty, even repeat-queue): failure stays stopped.
        let mut stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![0, 1, 2],
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Queue,
        });
        assert_eq!(stopped.on_playback_failure(), NextAction::Stop);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.len(), 3);

        // Repeat-off behaves the same way.
        let mut off = Queue::new(false, RepeatMode::Off);
        off.play_now(&tracks(&[1, 2]), 0);
        assert_eq!(off.on_playback_failure(), NextAction::Play(track(2)));
        assert_eq!(off.on_playback_failure(), NextAction::Stop);

        // Every repeat mode on a one-track queue stops without replaying.
        for repeat in [RepeatMode::Off, RepeatMode::Queue, RepeatMode::Track] {
            let mut single = Queue::new(false, repeat);
            single.play_now(&tracks(&[7]), 0);
            assert_eq!(
                single.on_playback_failure(),
                NextAction::Stop,
                "repeat={repeat:?}"
            );
            assert_eq!(single.current(), None);
            assert_eq!(single.current_order_index(), None);
        }

        // Shuffled: failure walks the shuffled order and stops at its end, never wrapping/replaying.
        for repeat in [RepeatMode::Queue, RepeatMode::Track] {
            let mut shuffled = seeded(true, repeat);
            shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 2);
            let order = order_ids(&shuffled);
            for expected in &order[1..] {
                match shuffled.on_playback_failure() {
                    NextAction::Play(track) => assert_eq!(track.id, *expected),
                    other => panic!("unexpected action {other:?} (repeat={repeat:?})"),
                }
            }
            assert_eq!(current_id(&shuffled), Some(order[4]));
            assert_eq!(shuffled.on_playback_failure(), NextAction::Stop);
            assert_eq!(shuffled.current(), None);
            assert_eq!(order_ids(&shuffled), order);
        }

        // Empty queue: Stop.
        let mut empty = Queue::new(false, RepeatMode::Queue);
        assert_eq!(empty.on_playback_failure(), NextAction::Stop);
        assert_eq!(empty.current(), None);
    }

    #[test]
    fn on_playback_failure_at_last_track_stops() {
        // Repeat-one on the last track stops instead of replaying the failed track.
        let mut one = Queue::new(false, RepeatMode::Track);
        one.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(one.current_order_index(), Some(2));
        assert_eq!(one.on_playback_failure(), NextAction::Stop);
        assert_eq!(one.current_order_index(), None);
        assert_eq!(one.current(), None);
        assert_eq!(one.len(), 3);
        assert_eq!(order_ids(&one), vec![1, 2, 3]);

        // Repeat-queue on the last track also stops (no wrap) and leaves items intact.
        let mut queue = Queue::new(false, RepeatMode::Queue);
        queue.play_now(&tracks(&[1, 2, 3]), 2);
        assert_eq!(queue.on_playback_failure(), NextAction::Stop);
        assert_eq!(queue.current_order_index(), None);
        assert_eq!(queue.current(), None);
        assert!(queue.upcoming().is_empty());
        assert_eq!(order_ids(&queue), vec![1, 2, 3]);

        // A later normal advance still honours repeat-queue.
        assert_eq!(queue.advance(true), NextAction::Play(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));

        // Shuffled last position under repeat-queue: stops, then normal advance wraps to order[0].
        let mut shuffled = seeded(true, RepeatMode::Queue);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 3);
        let order = order_ids(&shuffled);
        assert_eq!(shuffled.jump_to(4), Some(track(order[4])));
        assert_eq!(shuffled.on_playback_failure(), NextAction::Stop);
        assert_eq!(shuffled.current(), None);
        assert_eq!(shuffled.current_order_index(), None);
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[0])));
        assert_eq!(shuffled.current_order_index(), Some(0));

        // Stopped queue: failure stays stopped (never ReplayCurrent, never wraps).
        assert_eq!(shuffled.advance(true), NextAction::Play(track(order[1])));
        let mut stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2]),
            order: vec![1, 0],
            cursor: None,
            shuffle: true,
            repeat: RepeatMode::Track,
        });
        assert_eq!(stopped.on_playback_failure(), NextAction::Stop);
        assert_eq!(stopped.current(), None);
        assert_eq!(order_ids(&stopped), vec![2, 1]);
    }

    #[test]
    fn snapshot_roundtrip_and_invalid_snapshot_is_empty() {
        // Roundtrip through JSON of a complex shuffled state.
        let mut queue = Queue::with_rng(true, RepeatMode::Queue, seeded_rng(SEED));
        queue.play_now(&tracks(&[1, 2, 3, 4, 5, 6]), 4);
        let first_next = track(order_ids(&queue)[1]);
        assert_eq!(queue.advance(true), NextAction::Play(first_next));
        queue.enqueue(&tracks(&[7, 8]));
        queue.play_next(track(99));
        let snapshot = queue.snapshot();
        let json = serde_json::to_string(&snapshot).expect("snapshot serializes");
        let decoded: QueueSnapshot = serde_json::from_str(&json).expect("snapshot deserializes");
        assert_eq!(decoded.tracks, snapshot.tracks);
        assert_eq!(decoded.order, snapshot.order);
        assert_eq!(decoded.cursor, snapshot.cursor);
        assert_eq!(decoded.shuffle, snapshot.shuffle);
        assert_eq!(decoded.repeat, snapshot.repeat);
        assert_eq!(snapshot.tracks.len(), 9);
        assert_eq!(snapshot.order.len(), 9);
        assert!(snapshot.shuffle);
        assert_eq!(snapshot.repeat, RepeatMode::Queue);
        assert!(snapshot.cursor.is_some());

        let mut restored = Queue::restore(decoded);
        assert_eq!(restored.len(), queue.len());
        assert_eq!(order_ids(&restored), order_ids(&queue));
        assert_eq!(current_id(&restored), current_id(&queue));
        assert_eq!(restored.current_order_index(), queue.current_order_index());
        assert_eq!(upcoming_ids(&restored), upcoming_ids(&queue));
        assert_eq!(restored.shuffle_enabled(), queue.shuffle_enabled());
        assert_eq!(restored.repeat_mode(), queue.repeat_mode());
        let restored_snapshot = restored.snapshot();
        assert_eq!(restored_snapshot.tracks, snapshot.tracks);
        assert_eq!(restored_snapshot.order, snapshot.order);
        assert_eq!(restored_snapshot.cursor, snapshot.cursor);
        assert_eq!(restored_snapshot.shuffle, snapshot.shuffle);
        assert_eq!(restored_snapshot.repeat, snapshot.repeat);
        // The restored queue is still consistent: the play-next entry sits right after the cursor.
        assert_eq!(restored.advance(true), NextAction::Play(track(99)));

        // Valid non-identity snapshot with a cursor roundtrips even with shuffle off.
        let restored = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![2, 0, 1],
            cursor: Some(1),
            shuffle: false,
            repeat: RepeatMode::Track,
        });
        assert_eq!(order_ids(&restored), vec![3, 1, 2]);
        assert_eq!(restored.current_order_index(), Some(1));
        assert_eq!(current_id(&restored), Some(1));
        assert_eq!(upcoming_ids(&restored), vec![2]);
        assert!(!restored.shuffle_enabled());
        assert_eq!(restored.repeat_mode(), RepeatMode::Track);

        // Stopped queue (valid cursor None) roundtrips.
        let stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2]),
            order: vec![1, 0],
            cursor: None,
            shuffle: true,
            repeat: RepeatMode::Off,
        });
        assert_eq!(stopped.len(), 2);
        assert_eq!(order_ids(&stopped), vec![2, 1]);
        assert_eq!(stopped.current(), None);
        assert_eq!(stopped.current_order_index(), None);
        assert!(stopped.shuffle_enabled());

        // Default snapshot and serde defaults.
        let default = QueueSnapshot::default();
        assert!(default.tracks.is_empty());
        assert!(default.order.is_empty());
        assert_eq!(default.cursor, None);
        assert!(!default.shuffle);
        assert_eq!(default.repeat, RepeatMode::Off);
        let from_json: QueueSnapshot = serde_json::from_str("{}").expect("defaults via serde");
        assert!(from_json.tracks.is_empty());
        assert!(from_json.order.is_empty());
        assert_eq!(from_json.cursor, None);
        assert!(!from_json.shuffle);
        assert_eq!(from_json.repeat, RepeatMode::Off);
        let empty = Queue::restore(QueueSnapshot {
            tracks: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle: true,
            repeat: RepeatMode::Queue,
        });
        assert!(empty.is_empty());
        assert!(empty.shuffle_enabled());
        assert_eq!(empty.repeat_mode(), RepeatMode::Queue);
        assert_eq!(empty.current(), None);

        // Invalid snapshots fall back to an empty queue (never panic), preserving shuffle/repeat.
        let cases: Vec<QueueSnapshot> = vec![
            // duplicates (not a permutation)
            QueueSnapshot {
                tracks: tracks(&[1, 2, 3]),
                order: vec![0, 0, 1],
                cursor: Some(0),
                shuffle: true,
                repeat: RepeatMode::Track,
            },
            // wrong length (shorter)
            QueueSnapshot {
                tracks: tracks(&[1, 2, 3]),
                order: vec![0, 1],
                cursor: Some(0),
                shuffle: false,
                repeat: RepeatMode::Queue,
            },
            // wrong length (longer)
            QueueSnapshot {
                tracks: tracks(&[1, 2]),
                order: vec![0, 1, 2],
                cursor: Some(1),
                shuffle: true,
                repeat: RepeatMode::Off,
            },
            // index out of range
            QueueSnapshot {
                tracks: tracks(&[1, 2]),
                order: vec![0, 2],
                cursor: Some(0),
                shuffle: true,
                repeat: RepeatMode::Track,
            },
            // huge index
            QueueSnapshot {
                tracks: tracks(&[1, 2]),
                order: vec![usize::MAX, 0],
                cursor: None,
                shuffle: false,
                repeat: RepeatMode::Track,
            },
            // cursor out of range
            QueueSnapshot {
                tracks: tracks(&[1, 2]),
                order: vec![0, 1],
                cursor: Some(2),
                shuffle: true,
                repeat: RepeatMode::Queue,
            },
            // cursor on an empty queue
            QueueSnapshot {
                tracks: Vec::new(),
                order: Vec::new(),
                cursor: Some(0),
                shuffle: true,
                repeat: RepeatMode::Track,
            },
            // order entries without tracks
            QueueSnapshot {
                tracks: Vec::new(),
                order: vec![0],
                cursor: None,
                shuffle: true,
                repeat: RepeatMode::Off,
            },
        ];
        for (index, snapshot) in cases.into_iter().enumerate() {
            let expected_shuffle = snapshot.shuffle;
            let expected_repeat = snapshot.repeat;
            let queue = Queue::restore(snapshot);
            assert!(queue.is_empty(), "case {index} should restore empty");
            assert_eq!(queue.len(), 0, "case {index}");
            assert_eq!(queue.current(), None, "case {index}");
            assert_eq!(queue.current_order_index(), None, "case {index}");
            assert!(queue.playback_order().is_empty(), "case {index}");
            assert!(queue.upcoming().is_empty(), "case {index}");
            assert_eq!(queue.shuffle_enabled(), expected_shuffle, "case {index}");
            assert_eq!(queue.repeat_mode(), expected_repeat, "case {index}");
        }

        // The fallback empty queue is still usable afterwards.
        let mut fallback = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![0, 1, 1],
            cursor: Some(0),
            shuffle: true,
            repeat: RepeatMode::Off,
        });
        assert!(fallback.is_empty());
        fallback.enqueue(&tracks(&[5, 6]));
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback.current(), None);
        fallback.toggle_shuffle();
        let mut ids = order_ids(&fallback);
        ids.sort_unstable();
        assert_eq!(ids, vec![5, 6]);
        assert_eq!(fallback.current(), None);
        assert_eq!(fallback.current_order_index(), None);
    }

    #[test]
    fn jump_to_out_of_range_is_none() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2, 3]), 0);

        assert_eq!(queue.jump_to(2), Some(track(3)));
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(3));
        assert!(queue.upcoming().is_empty());

        // Out-of-range leaves the cursor untouched.
        assert_eq!(queue.jump_to(3), None);
        assert_eq!(queue.current_order_index(), Some(2));
        assert_eq!(current_id(&queue), Some(3));
        assert_eq!(queue.jump_to(usize::MAX), None);
        assert_eq!(queue.current_order_index(), Some(2));

        assert_eq!(queue.jump_to(0), Some(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));
        assert_eq!(current_id(&queue), Some(1));
        assert_eq!(upcoming_ids(&queue), vec![2, 3]);

        // Empty queue: always None.
        let mut empty = Queue::new(false, RepeatMode::Off);
        assert_eq!(empty.jump_to(0), None);
        assert_eq!(empty.current(), None);
        assert_eq!(empty.current_order_index(), None);

        // Shuffled: jumps by order position, not canonical id.
        let mut shuffled = seeded(true, RepeatMode::Off);
        shuffled.play_now(&tracks(&[1, 2, 3, 4, 5]), 2);
        let order = order_ids(&shuffled);
        for (pos, id) in order.iter().enumerate() {
            assert_eq!(shuffled.jump_to(pos), Some(track(*id)));
            assert_eq!(shuffled.current_order_index(), Some(pos));
            assert_eq!(current_id(&shuffled), Some(*id));
        }
        assert_eq!(shuffled.jump_to(order.len()), None);
        assert_eq!(shuffled.current_order_index(), Some(order.len() - 1));
        assert_eq!(current_id(&shuffled), Some(order[order.len() - 1]));

        // Stopped non-empty queue can be started with jump_to.
        let mut stopped = Queue::restore(QueueSnapshot {
            tracks: tracks(&[1, 2, 3]),
            order: vec![1, 0, 2],
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Off,
        });
        assert_eq!(stopped.jump_to(2), Some(track(3)));
        assert_eq!(stopped.current_order_index(), Some(2));
        assert!(stopped.upcoming().is_empty());
        assert_eq!(stopped.jump_to(1), Some(track(1)));
        assert_eq!(current_id(&stopped), Some(1));
    }

    #[test]
    fn queue_track_from_track_copies_display_fields() {
        let source = Track {
            id: 42,
            title: "Ocean Drive".to_owned(),
            duration: 245,
            artist: Some(ArtistRef {
                id: None,
                name: "Fallback".to_owned(),
            }),
            artists: vec![
                ArtistRef {
                    id: None,
                    name: "Duke Dumont".to_owned(),
                },
                ArtistRef {
                    id: None,
                    name: "Feature".to_owned(),
                },
            ],
            album: Some(Album {
                id: 7,
                title: "Deluxe".to_owned(),
                cover: Some("a-b-c".to_owned()),
                ..Default::default()
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec!["HIRES_LOSSLESS".to_owned()],
            }),
            playlist_item_id: Some("pl-item-9".to_owned()),
            ..Default::default()
        };
        let converted = QueueTrack::from(&source);
        assert_eq!(
            converted,
            QueueTrack {
                id: 42,
                title: "Ocean Drive".to_owned(),
                artists: "Duke Dumont, Feature".to_owned(),
                artist: "Duke Dumont".to_owned(),
                artist_id: None,
                album: "Deluxe".to_owned(),
                album_id: Some(7),
                cover: Some("a-b-c".to_owned()),
                duration: 245,
                quality_badge: Some("MAX".to_owned()),
                playlist_item_id: Some("pl-item-9".to_owned()),
            }
        );
        assert_eq!(converted.artists, source.artist_names());
        assert_eq!(converted.album, source.album_title());
        assert_eq!(converted.album_id, source.album_id());
        assert_eq!(converted.cover.as_deref(), source.cover());
        assert_eq!(converted.quality_badge.as_deref(), source.quality_badge());

        // Primary artist target: name and id always come from the same credit.
        let partial_credit = Track {
            id: 43,
            title: "Partial".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Fallback".to_owned(),
            }),
            artists: vec![
                ArtistRef {
                    id: None,
                    name: "First".to_owned(),
                },
                ArtistRef {
                    id: Some(88),
                    name: "Second".to_owned(),
                },
            ],
            ..Default::default()
        };
        let picked = QueueTrack::from(&partial_credit);
        assert_eq!(picked.artists, "First, Second");
        assert_eq!(picked.artist, "Second");
        assert_eq!(picked.artist_id, Some(88));

        // Bare track: empty strings and None options.
        let bare = Track {
            id: 5,
            title: "Bare".to_owned(),
            duration: 10,
            ..Default::default()
        };
        assert_eq!(
            QueueTrack::from(&bare),
            QueueTrack {
                id: 5,
                title: "Bare".to_owned(),
                artists: String::new(),
                artist: String::new(),
                artist_id: None,
                album: String::new(),
                album_id: None,
                cover: None,
                duration: 10,
                quality_badge: None,
                playlist_item_id: None,
            }
        );

        // Single artist fallback and LOSSLESS badge.
        let single = Track {
            id: 6,
            title: "Single".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Solo".to_owned(),
            }),
            album: Some(Album {
                id: 3,
                title: "EP".to_owned(),
                ..Default::default()
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec!["LOSSLESS".to_owned()],
            }),
            ..Default::default()
        };
        let converted_single = QueueTrack::from(&single);
        assert_eq!(converted_single.artists, "Solo");
        assert_eq!(converted_single.album, "EP");
        assert_eq!(converted_single.album_id, Some(3));
        assert_eq!(converted_single.cover, None);
        assert_eq!(converted_single.quality_badge.as_deref(), Some("HI-FI"));
        assert_eq!(converted_single.playlist_item_id, None);

        // Default is all-zero/empty and `#[serde(default)]` fills missing fields.
        let default = QueueTrack::default();
        assert_eq!(default.id, 0);
        assert_eq!(default.title, "");
        assert_eq!(default.artists, "");
        assert_eq!(default.album, "");
        assert_eq!(default.album_id, None);
        assert_eq!(default.cover, None);
        assert_eq!(default.duration, 0);
        assert_eq!(default.quality_badge, None);
        assert_eq!(default.playlist_item_id, None);
        let from_empty_json: QueueTrack = serde_json::from_str("{}").expect("QueueTrack defaults");
        assert_eq!(from_empty_json, QueueTrack::default());
        let partial: QueueTrack =
            serde_json::from_str(r#"{"id": 9, "title": "Partial"}"#).expect("partial QueueTrack");
        assert_eq!(partial.id, 9);
        assert_eq!(partial.title, "Partial");
        assert_eq!(partial.artists, "");
        assert_eq!(partial.duration, 0);
        let roundtrip: QueueTrack =
            serde_json::from_str(&serde_json::to_string(&converted).expect("serialize"))
                .expect("deserialize");
        assert_eq!(roundtrip, converted);
    }

    #[test]
    fn new_queue_is_empty_and_keeps_modes() {
        let queue = Queue::new(false, RepeatMode::Off);
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_order_index(), None);
        assert!(queue.playback_order().is_empty());
        assert!(queue.upcoming().is_empty());
        assert!(!queue.shuffle_enabled());
        assert_eq!(queue.repeat_mode(), RepeatMode::Off);

        let queue = Queue::with_rng(true, RepeatMode::Track, seeded_rng(SEED));
        assert!(queue.is_empty());
        assert!(queue.shuffle_enabled());
        assert_eq!(queue.repeat_mode(), RepeatMode::Track);
    }

    #[test]
    fn set_repeat_controls_subsequent_advances() {
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(&tracks(&[1, 2]), 0);
        assert_eq!(queue.advance(true), NextAction::Play(track(2)));
        assert_eq!(queue.advance(true), NextAction::Stop);
        assert_eq!(queue.current(), None);

        // set_repeat changes the mode and is reported by repeat_mode().
        queue.set_repeat(RepeatMode::Queue);
        assert_eq!(queue.repeat_mode(), RepeatMode::Queue);
        assert_eq!(queue.advance(true), NextAction::Play(track(1)));
        assert_eq!(queue.current_order_index(), Some(0));

        // Repeat queue wraps at the end without touching the queue.
        assert_eq!(queue.peek_next(true), PeekNext::Track(track(2)));
        assert_eq!(queue.advance(true), NextAction::Play(track(2)));
        assert_eq!(queue.peek_next(true), PeekNext::Track(track(1)));
        assert_eq!(queue.advance(true), NextAction::Play(track(1)));

        queue.set_repeat(RepeatMode::Track);
        assert_eq!(queue.repeat_mode(), RepeatMode::Track);
        assert_eq!(queue.advance(true), NextAction::ReplayCurrent);
        assert_eq!(current_id(&queue), Some(1));

        queue.set_repeat(RepeatMode::Off);
        assert_eq!(queue.advance(false), NextAction::Play(track(2)));
        assert_eq!(queue.advance(false), NextAction::Stop);
    }

    #[test]
    fn entropy_failure_falls_back_to_deterministic_seed() {
        // The failing source really does fail through the fallible seeding API.
        let error = StdRng::from_rng(FailingRng).expect_err("failing source must error");
        assert!(error.to_string().contains("entropy unavailable"));
        assert!(failing_entropy().is_err());

        // `seeded_rng_with` falls back to the fixed seed and yields a working RNG.
        let mut fallback = seeded_rng_with(failing_entropy);
        let mut expected = StdRng::seed_from_u64(FALLBACK_RNG_SEED);
        for _ in 0..8 {
            assert_eq!(fallback.next_u32(), expected.next_u32());
            assert_eq!(fallback.next_u64(), expected.next_u64());
        }

        // On success the supplied seed source is used as-is (no fallback).
        let mut seeded = seeded_rng_with(|| StdRng::from_rng(StdRng::seed_from_u64(7)));
        let mut seeded_expected =
            StdRng::from_rng(StdRng::seed_from_u64(7)).expect("seeded source");
        for _ in 0..4 {
            assert_eq!(seeded.next_u64(), seeded_expected.next_u64());
        }

        // Queue::new works with a failing entropy source and shuffles with the fallback RNG.
        let mut queue = Queue::new_with_rng_source(true, RepeatMode::Off, failing_entropy);
        assert!(queue.is_empty());
        queue.enqueue(&tracks(&[1, 2, 3, 4, 5, 6]));
        let mut reference_rng = StdRng::seed_from_u64(FALLBACK_RNG_SEED);
        let mut reference_order: Vec<usize> = (0..6).collect();
        shuffle_reference(&mut reference_order, &mut reference_rng);
        let reference_ids: Vec<u64> = reference_order.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(order_ids(&queue), reference_ids);

        // Queue::restore still returns the valid restored state when entropy fails.
        let mut seed_rng = seeded_rng(SEED);
        let mut rest: Vec<usize> = (0..5).filter(|&i| i != 2).collect();
        shuffle_reference(&mut rest, &mut seed_rng);
        let mut order = vec![2usize];
        order.extend(rest);
        let snapshot = QueueSnapshot {
            tracks: tracks(&[1, 2, 3, 4, 5]),
            order: order.clone(),
            cursor: Some(1),
            shuffle: true,
            repeat: RepeatMode::Queue,
        };
        let mut restored = Queue::restore_with_rng_source(snapshot, failing_entropy);
        let restored_ids: Vec<u64> = order.iter().map(|&i| (i + 1) as u64).collect();
        assert_eq!(order_ids(&restored), restored_ids);
        assert_eq!(restored.current_order_index(), Some(1));
        assert_eq!(current_id(&restored), Some(restored_ids[1]));
        assert_eq!(upcoming_ids(&restored), restored_ids[2..].to_vec());
        assert!(restored.shuffle_enabled());
        assert_eq!(restored.repeat_mode(), RepeatMode::Queue);
        assert_eq!(
            restored.advance(true),
            NextAction::Play(track(restored_ids[2]))
        );
        // The fallback RNG is live: shuffle operations continue from its state.
        restored.toggle_shuffle();
        restored.toggle_shuffle();
        assert!(restored.shuffle_enabled());
        assert_eq!(restored.len(), 5);

        // Invalid snapshot + failing entropy: empty queue that keeps snapshot modes.
        let invalid = QueueSnapshot {
            tracks: tracks(&[1, 2]),
            order: vec![0, 0],
            cursor: Some(0),
            shuffle: true,
            repeat: RepeatMode::Track,
        };
        let mut fallback_empty = Queue::restore_with_rng_source(invalid, failing_entropy);
        assert!(fallback_empty.is_empty());
        assert_eq!(fallback_empty.current(), None);
        assert_eq!(fallback_empty.current_order_index(), None);
        assert!(fallback_empty.playback_order().is_empty());
        assert!(fallback_empty.shuffle_enabled());
        assert_eq!(fallback_empty.repeat_mode(), RepeatMode::Track);
        fallback_empty.enqueue(&tracks(&[7, 8, 9, 10]));
        assert_eq!(fallback_empty.len(), 4);
        assert_eq!(fallback_empty.current(), None);

        // Default/empty snapshot + failing entropy: empty queue, snapshot modes preserved.
        let empty = Queue::restore_with_rng_source(
            QueueSnapshot {
                tracks: Vec::new(),
                order: Vec::new(),
                cursor: None,
                shuffle: false,
                repeat: RepeatMode::Off,
            },
            failing_entropy,
        );
        assert!(empty.is_empty());
        assert!(!empty.shuffle_enabled());
        assert_eq!(empty.repeat_mode(), RepeatMode::Off);
    }
}
