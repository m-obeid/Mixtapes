//! The play queue: order, position, shuffle, repeat, and what follows the
//! current track.
//!
//! Pure data. No GTK, no GStreamer, no network, so every rule about ordering
//! and about what plays next can be exercised directly. `Player` owns one of
//! these, asks it what to do, and carries the answer out to the audio thread
//! and the store.

use crate::model::{LikeStatus, RepeatMode, Track, VideoId};

/// How far into a track Previous stops stepping back and restarts it instead.
pub const PREVIOUS_RESTART_THRESHOLD: f64 = 5.0;

/// What the caller must do after asking the queue something. Every method that
/// can change what plays answers with one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Load and play this index.
    Load(usize),
    /// Play the current track again from the beginning.
    Restart,
    /// Nothing follows. Stop and clear the current track.
    Stop,
    /// Nothing follows, but the source is a radio: fetch more, then keep playing.
    Extend,
    /// The queue changed; what plays does not.
    Stay,
}

/// What the shell and the transport bar may offer right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bounds {
    pub can_next: bool,
    pub can_previous: bool,
}

/// A queue as it is written to disk between runs.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QueueSnapshot {
    pub tracks: Vec<Track>,
    /// The order before shuffling. Left out when it is the order of `tracks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Vec<Track>>,
    #[serde(default)]
    pub current: Option<usize>,
    #[serde(default)]
    pub shuffle: bool,
    /// "off", "track" or "all".
    #[serde(default)]
    pub repeat: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub source_title: String,
    #[serde(default)]
    pub infinite: bool,
}

/// Where a queue came from: the id a page compares itself to and the name the queue header shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSource {
    pub id: String,
    /// Empty when the source has no name worth showing.
    pub title: String,
}

impl QueueSource {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self { id: id.into(), title: title.into() }
    }

    /// A queue started from a shelf, a search or a card: named after where the
    /// listener clicked, under an id no page answers to. None without a name.
    pub fn shelf(title: &str) -> Option<Self> {
        let title = title.trim();
        (!title.is_empty()).then(|| Self::new(format!("shelf:{title}"), title))
    }
}

impl From<String> for QueueSource {
    fn from(id: String) -> Self {
        Self::new(id, "")
    }
}

impl From<&str> for QueueSource {
    fn from(id: &str) -> Self {
        Self::new(id, "")
    }
}

#[derive(Default)]
pub struct Queue {
    tracks: Vec<Track>,
    /// The order before shuffling, so turning shuffle off restores it.
    original: Vec<Track>,
    current: Option<usize>,
    shuffle: bool,
    repeat: RepeatMode,
    /// The playlist, album or radio the queue came from, or None for a loose set.
    source_id: Option<String>,
    /// The name of that source for the queue header, or empty.
    source_title: String,
    infinite: bool,
}

impl Queue {
    // -- reading ----------------------------------------------------------

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn track_at(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }

    pub fn current(&self) -> Option<usize> {
        self.current
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current.and_then(|i| self.tracks.get(i))
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn source_id(&self) -> Option<&str> {
        self.source_id.as_deref()
    }

    pub fn source_title(&self) -> &str {
        &self.source_title
    }

    pub fn is_infinite(&self) -> bool {
        self.infinite
    }

    /// Whether Next and Previous have anywhere to go. Previous always does
    /// once the track is past the restart threshold, because it restarts.
    pub fn bounds(&self, position: f64) -> Bounds {
        let Some(current) = self.current else { return Bounds::default() };
        Bounds {
            can_next: current + 1 < self.tracks.len() || (self.repeat == RepeatMode::All && !self.is_empty()) || self.can_extend(),
            can_previous: current > 0 || position > PREVIOUS_RESTART_THRESHOLD,
        }
    }

    /// The index to pre-resolve for a gapless switch. Repeat-track arms the
    /// same index again, which is how a single track repeats without a gap.
    pub fn armable_next(&self) -> Option<usize> {
        let current = self.current?;
        match self.repeat {
            RepeatMode::Track => Some(current),
            _ if current + 1 < self.tracks.len() => Some(current + 1),
            RepeatMode::All if !self.is_empty() => Some(0),
            _ => None,
        }
    }

    /// A radio with tracks left behind it can always be extended.
    fn can_extend(&self) -> bool {
        self.infinite && self.source_id.is_some() && !self.is_empty()
    }

    // -- moving through the queue -----------------------------------------

    /// Next. Repeat-all wraps; repeat-track does not, because a manual Next
    /// means the listener wants the following track, not this one again.
    pub fn advance(&mut self) -> Step {
        let Some(current) = self.current else { return self.exhausted() };
        if current + 1 < self.tracks.len() {
            return self.go(current + 1);
        }
        if self.repeat == RepeatMode::All && !self.is_empty() {
            return self.go(0);
        }
        self.exhausted()
    }

    /// The current track played to its end. Repeat-track plays it again;
    /// everything else follows Next.
    pub fn finished(&mut self) -> Step {
        match (self.repeat, self.current) {
            (RepeatMode::Track, Some(current)) => Step::Load(current),
            _ => self.advance(),
        }
    }

    /// Previous. Past the threshold it restarts the track, which is what the
    /// listener means by pressing it twice.
    pub fn back(&mut self, position: f64) -> Step {
        let Some(current) = self.current else { return Step::Stay };
        if position > PREVIOUS_RESTART_THRESHOLD || current == 0 {
            return Step::Restart;
        }
        self.go(current - 1)
    }

    pub fn jump(&mut self, index: usize) -> Step {
        if index >= self.tracks.len() { Step::Stay } else { self.go(index) }
    }

    /// The current track could not be played. This deliberately does not wrap
    /// under repeat-all and does not extend a radio: every track could fail,
    /// and the app would spin instead of stopping.
    pub fn failed_current(&mut self) -> Step {
        match self.current {
            Some(current) if current + 1 < self.tracks.len() => self.go(current + 1),
            _ => {
                self.current = None;
                Step::Stop
            }
        }
    }

    /// Adopt an index the pipeline switched to on its own, after a gapless handoff.
    pub fn adopt(&mut self, index: usize) -> Option<&Track> {
        if index < self.tracks.len() {
            self.current = Some(index);
        }
        self.current_track()
    }

    fn go(&mut self, index: usize) -> Step {
        self.current = Some(index);
        Step::Load(index)
    }

    fn exhausted(&mut self) -> Step {
        if self.can_extend() {
            return Step::Extend;
        }
        self.current = None;
        Step::Stop
    }

    // -- between runs -----------------------------------------------------

    pub fn snapshot(&self) -> QueueSnapshot {
        let repeat = match self.repeat {
            RepeatMode::Off => "off",
            RepeatMode::Track => "track",
            RepeatMode::All => "all",
        };
        QueueSnapshot {
            tracks: self.tracks.clone(),
            original: (self.original != self.tracks).then(|| self.original.clone()),
            current: self.current,
            shuffle: self.shuffle,
            repeat: repeat.to_owned(),
            source_id: self.source_id.clone(),
            source_title: self.source_title.clone(),
            infinite: self.infinite,
        }
    }

    /// Become the queue a snapshot was taken of. Nothing in a file is trusted to add up:
    /// an index past the end selects nothing, and an original order of another length is dropped.
    pub fn restore(&mut self, snapshot: QueueSnapshot) {
        let QueueSnapshot { tracks, original, current, shuffle, repeat, source_id, source_title, infinite } = snapshot;
        self.original = original.filter(|o| o.len() == tracks.len()).unwrap_or_else(|| tracks.clone());
        self.current = current.filter(|index| *index < tracks.len());
        self.tracks = tracks;
        self.shuffle = shuffle;
        self.repeat = match repeat.as_str() {
            "track" => RepeatMode::Track,
            "all" => RepeatMode::All,
            _ => RepeatMode::Off,
        };
        self.source_id = source_id;
        self.source_title = source_title;
        self.infinite = infinite;
    }

    // -- editing ----------------------------------------------------------

    /// Replace everything and choose where to start. An out-of-range index
    /// under shuffle means "no chosen first track", which is what Shuffle does.
    pub fn replace(&mut self, tracks: Vec<Track>, start_index: usize, shuffle: bool, source: Option<QueueSource>, infinite: bool) -> Step {
        self.original = tracks.clone();
        self.tracks = tracks;
        self.shuffle = shuffle;
        let (source_id, source_title) = source.map(|s| (Some(s.id), s.title)).unwrap_or_default();
        self.source_id = source_id;
        self.source_title = source_title;
        self.infinite = infinite;
        if shuffle {
            // The chosen track plays first, everything behind it is shuffled.
            let mut rest = std::mem::take(&mut self.tracks);
            let first = (start_index < rest.len()).then(|| rest.remove(start_index));
            shuffle_in_place(&mut rest);
            if let Some(first) = first {
                rest.insert(0, first);
            }
            self.tracks = rest;
            self.current = (!self.tracks.is_empty()).then_some(0);
        } else {
            self.current = (start_index < self.tracks.len()).then_some(start_index);
        }
        match self.current {
            Some(index) => Step::Load(index),
            None => Step::Stop,
        }
    }

    /// Replace everything around the playing track, which keeps playing.
    /// A new queue that starts on another track is a plain replace.
    pub fn replace_around_current(&mut self, mut tracks: Vec<Track>, start_index: usize, source: Option<QueueSource>, infinite: bool) -> Step {
        let playing = self.current_track().filter(|now| tracks.get(start_index).is_some_and(|t| t.video_id == now.video_id)).cloned();
        let Some(playing) = playing else { return self.replace(tracks, start_index, false, source, infinite) };
        // The copy that plays may carry metadata refined since it loaded.
        tracks[start_index] = playing;
        self.replace(tracks, start_index, false, source, infinite);
        Step::Stay
    }

    /// Load a queue without playing it, for the restored session and the demo.
    pub fn stage(&mut self, tracks: Vec<Track>, start_index: usize) {
        self.original = tracks.clone();
        self.tracks = tracks;
        self.shuffle = false;
        self.source_id = None;
        self.source_title.clear();
        self.infinite = false;
        self.current = (start_index < self.tracks.len()).then_some(start_index);
    }

    /// Empty the queue. Repeat survives, as it is a listener preference rather
    /// than a property of what is queued.
    pub fn clear(&mut self) {
        let repeat = self.repeat;
        *self = Self { repeat, ..Self::default() };
    }

    /// Add after the current track, or at the end. Playing starts if nothing was.
    pub fn insert(&mut self, tracks: Vec<Track>, play_next: bool) -> Step {
        if tracks.is_empty() {
            return Step::Stay;
        }
        let at = match (play_next, self.current) {
            (true, Some(current)) => current + 1,
            _ => self.tracks.len(),
        };
        let original_at = at.min(self.original.len());
        for (offset, track) in tracks.into_iter().enumerate() {
            self.tracks.insert(at + offset, track.clone());
            self.original.insert((original_at + offset).min(self.original.len()), track);
        }
        match self.current {
            Some(_) => Step::Stay,
            None => self.go(0),
        }
    }

    /// Bring in the songs of `source` the queue lacks, such as ones added to its playlist since it started.
    /// Each lands after the song it follows in `source`, or first when nothing precedes it. Returns how many came in.
    pub fn add_missing(&mut self, source: &[Track]) -> usize {
        let mut added = 0;
        let mut anchor: Option<&VideoId> = None;
        for track in source {
            if self.tracks.iter().any(|t| t.video_id == track.video_id) {
                anchor = Some(&track.video_id);
                continue;
            }
            let after = |list: &[Track]| anchor.and_then(|a| list.iter().position(|t| &t.video_id == a)).map_or(0, |i| i + 1);
            let (at, original_at) = (after(&self.tracks), after(&self.original).min(self.original.len()));
            self.tracks.insert(at, track.clone());
            self.original.insert(original_at, track.clone());
            if let Some(current) = self.current.filter(|&c| at <= c) {
                self.current = Some(current + 1);
            }
            anchor = Some(&track.video_id);
            added += 1;
        }
        added
    }

    /// Append tracks the radio fetched. Under shuffle they mix into what is
    /// still ahead, never into what already played. What plays does not change;
    /// a caller that wants to start there jumps afterwards.
    pub fn append(&mut self, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        self.original.extend(tracks.iter().cloned());
        if !self.shuffle {
            self.tracks.extend(tracks);
            return;
        }
        match self.current {
            Some(current) if current + 1 < self.tracks.len() => {
                let mut upcoming = self.tracks.split_off(current + 1);
                upcoming.extend(tracks);
                shuffle_in_place(&mut upcoming);
                self.tracks.extend(upcoming);
            }
            Some(_) => self.tracks.extend(tracks),
            None => {
                self.tracks.extend(tracks);
                shuffle_in_place(&mut self.tracks);
            }
        }
    }

    /// Nothing plays, but the queue stays as it is.
    pub fn clear_current(&mut self) {
        self.current = None;
    }

    /// Remove one row. Removing the playing track loads whatever slid into its
    /// place, which is what the queue sidebar's delete does.
    pub fn remove(&mut self, index: usize) -> Step {
        if index >= self.tracks.len() {
            return Step::Stay;
        }
        let removed = self.tracks.remove(index);
        if let Some(position) = self.original.iter().position(|t| *t == removed) {
            self.original.remove(position);
        }
        match self.current {
            Some(current) if index < current => {
                self.current = Some(current - 1);
                Step::Stay
            }
            Some(current) if index == current => {
                if current < self.tracks.len() {
                    Step::Load(current)
                } else {
                    self.current = None;
                    Step::Stop
                }
            }
            _ => Step::Stay,
        }
    }

    /// Drag-and-drop reorder: `to` is the row to land in front of, the queue's length
    /// for the very end. Returns whether anything moved; the playing track keeps
    /// playing and its index follows it.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tracks.len() || to > self.tracks.len() || from == to || from + 1 == to {
            return false;
        }
        let item = self.tracks.remove(from);
        let insert_at = if from < to { to - 1 } else { to };
        self.tracks.insert(insert_at, item);
        self.current = self.current.map(|current| {
            if current == from {
                insert_at
            } else if from < current && current <= insert_at {
                current - 1
            } else if insert_at <= current && current < from {
                current + 1
            } else {
                current
            }
        });
        true
    }

    // -- listener preferences ---------------------------------------------

    /// Hand the queue over to a radio it did not start as.
    ///
    /// A section played from Home is a plain queue with a stamp on it; once
    /// its radio arrives the stamp is replaced by the playlist behind it, and
    /// from there the infinite extender keeps it going.
    pub fn adopt_source(&mut self, source_id: String, infinite: bool) {
        self.source_id = Some(source_id);
        self.infinite = infinite;
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = mode;
    }

    /// Turn shuffle on or off, keeping the playing track playing. Returns the
    /// value afterwards, which is what the store mirrors.
    pub fn set_shuffle(&mut self, on: bool) -> bool {
        if on == self.shuffle {
            return self.shuffle;
        }
        let playing = self.current_track().cloned();
        if on {
            let mut rest: Vec<Track> = self.tracks.iter().filter(|t| Some(*t) != playing.as_ref()).cloned().collect();
            shuffle_in_place(&mut rest);
            match playing {
                Some(track) => {
                    rest.insert(0, track);
                    self.current = Some(0);
                }
                None => self.current = None,
            }
            self.tracks = rest;
        } else {
            self.tracks = self.original.clone();
            // Fall back to the id: a copy refined while playing no longer compares equal.
            self.current = playing
                .as_ref()
                .and_then(|p| self.tracks.iter().position(|t| t == p).or_else(|| self.tracks.iter().position(|t| t.video_id == p.video_id)))
                .or((!self.tracks.is_empty()).then_some(0));
        }
        self.shuffle = on;
        self.shuffle
    }

    pub fn toggle_shuffle(&mut self) -> bool {
        self.set_shuffle(!self.shuffle)
    }

    // -- track upkeep -----------------------------------------------------

    /// Replace the playing track with its audio twin, which carries a
    /// different video id. `refine_current` refuses that on purpose, since
    /// everywhere else a changed id means the queue moved on.
    pub fn swap_current(&mut self, previous: &VideoId, replacement: Track) -> bool {
        self.current.is_some_and(|index| self.swap_at(index, previous, replacement))
    }

    /// The same swap for a track that is not playing yet: the one armed for a gapless switch.
    pub fn swap_at(&mut self, index: usize, previous: &VideoId, replacement: Track) -> bool {
        let Some(slot) = self.tracks.get_mut(index) else { return false };
        if slot.video_id != *previous {
            return false;
        }
        if let Some(original) = self.original.iter_mut().find(|t| t.video_id == *previous) {
            *original = replacement.clone();
        }
        *slot = replacement;
        true
    }

    /// Replace the playing track with a richer copy, once the resolver has
    /// filled in the title, artist or art a search result lacked.
    pub fn refine_current(&mut self, refined: &Track) -> bool {
        let Some(slot) = self.current.and_then(|i| self.tracks.get_mut(i)) else { return false };
        if slot.video_id != refined.video_id {
            return false;
        }
        // The unshuffled order keeps its own copy, which shuffle-off brings back.
        if let Some(original) = self.original.iter_mut().find(|t| **t == *slot) {
            *original = refined.clone();
        }
        *slot = refined.clone();
        true
    }

    /// Overwrite the descriptive fields of every copy of a track, in both
    /// orders. What the queue tracks about it (rating, playlist row id) stays.
    pub fn refresh_metadata(&mut self, fresh: &Track) -> bool {
        let mut found = false;
        for track in self.tracks.iter_mut().chain(self.original.iter_mut()).filter(|t| t.video_id == fresh.video_id) {
            found = true;
            if !fresh.title.is_empty() {
                track.title = fresh.title.clone();
            }
            if !fresh.artists.is_empty() {
                track.artists = fresh.artists.clone();
                track.artist = fresh.artist.clone();
            }
            if fresh.album.is_some() {
                track.album = fresh.album.clone();
            }
            if fresh.thumb.is_some() {
                track.thumb = fresh.thumb.clone();
            }
        }
        found
    }

    /// Apply a rating to every copy of a track, in both orders.
    pub fn set_like_status(&mut self, video_id: &VideoId, status: LikeStatus) {
        for track in self.tracks.iter_mut().chain(self.original.iter_mut()) {
            if track.video_id == *video_id {
                track.like_status = status;
            }
        }
    }
}

/// Fisher-Yates with a tiny xorshift source. Good enough for a play queue, no rand dependency.
fn shuffle_in_place(items: &mut [Track]) {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15)
        | 1;
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let j = (seed % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track { video_id: VideoId(id.into()), title: id.into(), ..Track::default() }
    }

    #[test]
    fn the_audio_twin_takes_the_playing_slot_under_its_own_id() {
        let mut q = queue(&["video", "other"], 0);
        let mut twin = track("audio");
        twin.title = "Album master".into();

        assert!(q.swap_current(&VideoId("video".into()), twin));
        assert_eq!(q.current_track().map(|t| t.video_id.0.clone()), Some("audio".into()));
        assert_eq!(q.current_track().map(|t| t.title.clone()), Some("Album master".into()));
        assert_eq!(q.len(), 2, "the swap replaces the entry, it does not add one");

        // A queue that moved on while the lookup ran is left alone.
        assert!(!q.swap_current(&VideoId("video".into()), track("late")));
        assert_eq!(q.current_track().map(|t| t.video_id.0.clone()), Some("audio".into()));
    }

    fn queue(ids: &[&str], current: usize) -> Queue {
        let mut q = Queue::default();
        q.stage(ids.iter().map(|id| track(id)).collect(), current);
        q
    }

    fn ids(q: &Queue) -> Vec<String> {
        q.tracks().iter().map(|t| t.video_id.0.clone()).collect()
    }

    #[test]
    fn songs_missing_from_the_queue_slot_in_after_their_neighbors() {
        let mut q = queue(&["a", "b", "c"], 1);
        let source: Vec<Track> = ["new-first", "a", "b", "new-mid", "c", "new-last"].iter().map(|id| track(id)).collect();
        assert_eq!(q.add_missing(&source), 3);
        assert_eq!(ids(&q), ["new-first", "a", "b", "new-mid", "c", "new-last"]);
        assert_eq!(q.current_track().map(|t| t.video_id.0.clone()), Some("b".into()), "what plays stays put");
        assert_eq!(q.add_missing(&source), 0, "a second pass adds nothing");
    }

    #[test]
    fn advance_walks_forward_then_stops() {
        let mut q = queue(&["a", "b"], 0);
        assert_eq!(q.advance(), Step::Load(1));
        assert_eq!(q.advance(), Step::Stop);
        assert_eq!(q.current(), None);
    }

    #[test]
    fn advance_wraps_under_repeat_all_but_not_repeat_track() {
        let mut q = queue(&["a", "b"], 1);
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.advance(), Step::Load(0));
        q.set_repeat(RepeatMode::Track);
        q.jump(1);
        assert_eq!(q.advance(), Step::Stop);
    }

    #[test]
    fn a_finished_track_repeats_itself_under_repeat_track() {
        let mut q = queue(&["a", "b"], 0);
        q.set_repeat(RepeatMode::Track);
        assert_eq!(q.finished(), Step::Load(0));
        q.set_repeat(RepeatMode::Off);
        assert_eq!(q.finished(), Step::Load(1));
    }

    #[test]
    fn an_exhausted_radio_asks_for_more_instead_of_stopping() {
        let mut q = Queue::default();
        q.replace(vec![track("a")], 0, false, Some("RDAMVMa".into()), true);
        assert_eq!(q.advance(), Step::Extend);
        assert_eq!(q.current(), Some(0), "an extendable queue keeps its position");
    }

    #[test]
    fn a_snapshot_restores_the_queue_with_its_shuffle_and_place() {
        let mut q = queue(&["a", "b", "c", "d"], 1);
        q.set_shuffle(true);
        q.set_repeat(RepeatMode::All);
        q.adopt_source("PLx".into(), true);
        let mut back = Queue::default();
        back.restore(q.snapshot());
        assert_eq!(ids(&back), ids(&q));
        assert_eq!((back.current(), back.shuffle(), back.repeat(), back.source_id(), back.is_infinite()), (q.current(), true, RepeatMode::All, Some("PLx"), true));
        back.set_shuffle(false);
        assert_eq!(ids(&back), ["a", "b", "c", "d"], "the order before shuffling came along");
    }

    #[test]
    fn a_snapshot_that_does_not_add_up_is_restored_safely() {
        let snapshot = QueueSnapshot { tracks: vec![track("a")], original: Some(vec![track("a"), track("b")]), current: Some(7), ..QueueSnapshot::default() };
        let mut q = Queue::default();
        q.restore(snapshot);
        assert_eq!((q.current(), q.len()), (None, 1));
        q.set_shuffle(true);
        q.set_shuffle(false);
        assert_eq!(ids(&q), ["a"]);
    }

    #[test]
    fn a_radio_taking_over_keeps_the_name_the_queue_started_with() {
        let mut q = Queue::default();
        q.replace(vec![track("a")], 0, false, Some(QueueSource::new("home-radio:a:1", "Quick picks")), false);
        q.adopt_source("RDAMVMa".into(), true);
        assert_eq!(q.source_id(), Some("RDAMVMa"));
        assert_eq!(q.source_title(), "Quick picks");
        q.replace(vec![track("b")], 0, false, None, false);
        assert_eq!(q.source_title(), "", "a loose set has no name");
    }

    #[test]
    fn a_radio_seeded_from_the_playing_track_does_not_reload_it() {
        let mut q = queue(&["x", "a"], 1);
        let mut refined = track("a");
        refined.title = "Proper title".into();
        assert!(q.refine_current(&refined));

        assert_eq!(q.replace_around_current(vec![track("a"), track("b")], 0, Some("RDAMVMa".into()), true), Step::Stay);
        assert_eq!((ids(&q), q.current(), q.is_infinite()), (vec!["a".to_owned(), "b".to_owned()], Some(0), true));
        assert_eq!(q.current_track().unwrap().title, "Proper title", "the playing copy keeps its slot");

        assert_eq!(q.replace_around_current(vec![track("c"), track("d")], 0, None, true), Step::Load(0), "another seed starts its own radio");
    }

    #[test]
    fn back_restarts_past_the_threshold_and_at_the_first_track() {
        let mut q = queue(&["a", "b"], 1);
        assert_eq!(q.back(PREVIOUS_RESTART_THRESHOLD + 0.1), Step::Restart);
        assert_eq!(q.back(0.5), Step::Load(0));
        assert_eq!(q.back(0.5), Step::Restart, "nothing before the first track");
    }

    #[test]
    fn bounds_match_what_advance_and_back_will_do() {
        let mut q = queue(&["a", "b"], 0);
        assert_eq!(q.bounds(0.0), Bounds { can_next: true, can_previous: false });
        assert!(q.bounds(PREVIOUS_RESTART_THRESHOLD + 1.0).can_previous, "restart counts as going back");
        q.jump(1);
        assert_eq!(q.bounds(0.0), Bounds { can_next: false, can_previous: true });
        q.set_repeat(RepeatMode::All);
        assert!(q.bounds(0.0).can_next, "repeat-all always has a next");
    }

    #[test]
    fn a_failed_track_does_not_wrap_or_extend() {
        let mut q = Queue::default();
        q.replace(vec![track("a"), track("b")], 1, false, Some("RDAMVMa".into()), true);
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.failed_current(), Step::Stop);
        assert_eq!(q.current(), None);
    }

    #[test]
    fn removing_the_playing_track_loads_what_slid_into_its_place() {
        let mut q = queue(&["a", "b", "c"], 1);
        assert_eq!(q.remove(1), Step::Load(1));
        assert_eq!(ids(&q), ["a", "c"]);
        assert_eq!(q.remove(0), Step::Stay, "removing behind the play-head shifts the index");
        assert_eq!(q.current(), Some(0));
        assert_eq!(q.remove(0), Step::Stop, "the last track leaves nothing to play");
    }

    #[test]
    fn moving_a_row_carries_the_play_head_with_it() {
        let mut q = queue(&["a", "b", "c"], 0);
        assert!(q.move_item(0, 2));
        assert_eq!(ids(&q), ["b", "a", "c"]);
        assert_eq!(q.current(), Some(1), "the playing track kept playing");
        assert!(!q.move_item(0, 0));
        assert!(!q.move_item(9, 0));
    }

    #[test]
    fn a_row_moves_one_place_down_and_all_the_way_to_the_end() {
        let mut q = queue(&["a", "b", "c"], 0);
        assert!(!q.move_item(0, 1), "in front of the next row is where it already is");
        assert!(q.move_item(0, 2));
        assert_eq!(ids(&q), ["b", "a", "c"]);
        assert!(q.move_item(1, 3));
        assert_eq!(ids(&q), ["b", "c", "a"]);
        assert_eq!(q.current(), Some(2));
        assert!(!q.move_item(0, 4));
    }

    #[test]
    fn insert_plays_next_without_disturbing_the_current_track() {
        let mut q = queue(&["a", "b"], 0);
        assert_eq!(q.insert(vec![track("x")], true), Step::Stay);
        assert_eq!(ids(&q), ["a", "x", "b"]);
        assert_eq!(q.current(), Some(0));
        assert_eq!(q.insert(vec![track("z")], false), Step::Stay);
        assert_eq!(ids(&q), ["a", "x", "b", "z"]);
    }

    #[test]
    fn insert_into_an_empty_queue_starts_playing() {
        let mut q = Queue::default();
        assert_eq!(q.insert(vec![track("a")], false), Step::Load(0));
    }

    #[test]
    fn shuffle_keeps_the_playing_track_and_restores_the_order() {
        let mut q = queue(&["a", "b", "c", "d", "e"], 2);
        let before = ids(&q);
        assert!(q.set_shuffle(true));
        assert_eq!(q.current(), Some(0));
        assert_eq!(q.current_track().map(|t| t.video_id.0.clone()), Some("c".to_owned()));
        assert_eq!(q.len(), 5);
        assert!(!q.set_shuffle(false));
        assert_eq!(ids(&q), before, "the original order comes back");
        assert_eq!(q.current_track().map(|t| t.video_id.0.clone()), Some("c".to_owned()));
    }

    #[test]
    fn turning_shuffle_off_follows_a_track_refined_while_it_played() {
        let mut q = queue(&["a", "b", "c", "d", "e"], 3);
        q.set_shuffle(true);
        let mut refined = track("d");
        refined.title = "Proper title".into();
        assert!(q.refine_current(&refined));
        q.set_repeat(RepeatMode::Track);
        assert!(!q.set_shuffle(false));
        assert_eq!(q.current(), Some(3), "the play-head lands on the playing track's own row");
        assert_eq!(q.current_track().unwrap().title, "Proper title", "the refined copy survives the reorder");
        assert_eq!(q.armable_next(), Some(3));
    }

    #[test]
    fn a_radio_extension_never_reorders_what_already_played() {
        let mut q = queue(&["a", "b", "c"], 1);
        q.set_shuffle(true);
        let played: Vec<String> = ids(&q)[..=q.current().unwrap()].to_vec();
        q.append(vec![track("x"), track("y")]);
        assert_eq!(&ids(&q)[..played.len()], played.as_slice());
        assert_eq!(q.len(), 5);
    }

    #[test]
    fn armable_next_arms_the_same_track_under_repeat_track() {
        let mut q = queue(&["a", "b"], 0);
        assert_eq!(q.armable_next(), Some(1));
        q.set_repeat(RepeatMode::Track);
        assert_eq!(q.armable_next(), Some(0));
        q.set_repeat(RepeatMode::All);
        q.jump(1);
        assert_eq!(q.armable_next(), Some(0));
        q.set_repeat(RepeatMode::Off);
        assert_eq!(q.armable_next(), None);
    }

    #[test]
    fn refine_only_touches_the_track_it_names() {
        let mut q = queue(&["a", "b"], 0);
        let mut refined = track("a");
        refined.title = "Proper title".into();
        assert!(q.refine_current(&refined));
        assert_eq!(q.current_track().unwrap().title, "Proper title");
        assert!(!q.refine_current(&track("b")), "a stale resolution is ignored");
    }

    #[test]
    fn clear_keeps_repeat_but_nothing_else() {
        let mut q = queue(&["a"], 0);
        q.set_repeat(RepeatMode::All);
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.current(), None);
        assert_eq!(q.repeat(), RepeatMode::All);
    }
}
