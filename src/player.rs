//! Playback controller. Owns the queue and drives the audio thread.
//!
//! This is the Rust home of what Player (player.py) did on the GTK thread:
//! queue mutation, repeat and shuffle, the load generation counter, and the
//! reaction to audio events. It never blocks. Stream resolution runs on the
//! tokio runtime and comes back through `glib::spawn_future_local`.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gio::prelude::*;
use tokio::task::AbortHandle;

use crate::audio::{AudioCommand, AudioEvent, AudioEvents, AudioHandle, AudioTelemetry};
use crate::model::{LikeStatus, PlaybackStatus, RepeatMode, StreamInfo, Track, VideoId};
use crate::downloads::Downloads;
use crate::local_library::LocalLibrary;
use crate::net::NetHandle;
use crate::paths::Paths;
use crate::net::ytmusic::AuthState;
use crate::queue::{Bounds, Queue, QueueSource, Step};
use crate::state::{PlayerState, QueueEntry};
use gtk::glib;

const STREAM_RETRY_MAX: u8 = 2;
/// How often a song that failed offline checks for the network, and how long it waits in all.
const NETWORK_RECHECK: Duration = Duration::from_secs(3);
const NETWORK_WAIT_MAX: Duration = Duration::from_secs(300);

/// `history_mode`, the pref both apps read: when a play is recorded.
const HISTORY_IMMEDIATE: &str = "immediate";
const HISTORY_AFTER_30S: &str = "after_30s";
const HISTORY_NEVER: &str = "never";
/// The video type of a song, as opposed to a music video.
use crate::model::AUDIO_VIDEO_TYPE;
/// How long "after_30s" waits. YT Music counts a play at about this point.
const HISTORY_THRESHOLD_SECS: f64 = 30.0;
/// The seconds heard that make a play count: 30, or half of a song shorter than a minute, which would never get there.
fn listen_threshold(duration: f64) -> f64 {
    if duration > 0.0 { HISTORY_THRESHOLD_SECS.min(duration / 2.0) } else { HISTORY_THRESHOLD_SECS }
}

/// Two position ticks further apart than this are a seek, not listening.
const LISTEN_GAP_SECS: f64 = 2.0;

/// How long the current track has been heard. The position says where the
/// song is, and a seek past the mark is not a listen.
#[derive(Default)]
struct Listened {
    video_id: String,
    last_position: Option<f64>,
    seconds: f64,
}

impl Listened {
    /// Take a position tick and answer with the seconds heard so far.
    fn tick(&mut self, video_id: &str, position: f64, playing: bool) -> f64 {
        if self.video_id != video_id {
            *self = Self { video_id: video_id.to_owned(), ..Self::default() };
        }
        let step = self.last_position.map(|last| position - last).unwrap_or(0.0);
        if playing && step > 0.0 && step <= LISTEN_GAP_SECS {
            self.seconds += step;
        }
        self.last_position = Some(position);
        self.seconds
    }

    /// The audio twin of a video carries on the same listen under its own id.
    fn rename(&mut self, from: &str, to: &str) {
        if self.video_id == from {
            self.video_id = to.to_owned();
            self.last_position = None;
        }
    }
}
/// How long after a volume change made here the sink's own reports are taken
/// as echoes of it. Windows' sink reports late and sometimes the value before.
const VOLUME_ECHO_WINDOW: std::time::Duration = std::time::Duration::from_millis(500);

/// The track handed to playbin ahead of time, so the switch has no gap.
#[derive(Clone)]
struct Armed {
    index: usize,
    generation: u64,
    video_id: VideoId,
    /// The id the queue held before the audio twin took the slot.
    source: Option<VideoId>,
}

/// Port of _summarize_yt_dlp_error: the part of a resolver or pipeline error
/// a person would put in a toast. The first sentence after "ERROR:", capped.
fn summarize_error(message: &str) -> String {
    let message = message.split_once("ERROR:").map_or(message, |(_, rest)| rest).trim();
    let sentence = [". ", "; "].iter().find_map(|sep| message.split_once(sep)).map_or(message, |(first, _)| first);
    let trimmed = sentence.trim_matches([' ', '.']);
    if trimmed.is_empty() { tr!("Could not load this track") } else { trimmed.chars().take(140).collect() }
}

/// A play as the scrobbler sees it: a fresh one, or the same one under better metadata.
#[derive(Clone, Debug)]
pub enum PlayEvent {
    Started(Track),
    Refined(Track),
    /// The listener liked, disliked or cleared a song.
    Rated(Track, LikeStatus),
}

type PlayListener = Box<dyn Fn(&PlayEvent)>;

/// What the music is multiplied by while another player plays.
const DUCKED_GAIN: f64 = 0.3;

pub struct Player {
    me: Weak<Player>,
    state: PlayerState,
    queue: RefCell<Queue>,
    audio: AudioHandle,
    audio_events: RefCell<Option<AudioEvents>>,
    net: NetHandle,
    /// What is already on disk, checked before a stream is resolved.
    downloads: Arc<Downloads>,
    /// Likes without an account land here instead of on the network.
    local: Arc<LocalLibrary>,
    /// The stream behind what is playing, for the Stream Info panel.
    loaded: RefCell<Option<StreamInfo>>,
    /// Allocator for load generations. Monotonic, never reused.
    counter: Cell<u64>,
    /// Generation of the stream the pipeline should be playing right now.
    current: Cell<u64>,
    /// When the app last set the volume, so the sink's echo of it is ignored.
    volume_set_at: Cell<Option<std::time::Instant>>,
    /// The track pre-armed for a gapless switch, if any.
    armed_next: RefCell<Option<Armed>>,
    inflight: RefCell<Option<AbortHandle>>,
    retries: Cell<u8>,
    /// Spectrum frames keyed by stream time, what _viz_queue held: released
    /// once the sink has reached them, so the bars follow the audible sound.
    viz_queue: RefCell<std::collections::VecDeque<(i64, Vec<f32>)>>,
    /// Load generation the queued frames belong to. A gapless switch restarts
    /// stream time, so frames from the old stream would sit in the queue's
    /// front with times the new play-head never reaches, and the drain would
    /// hand back nothing until the length cap evicted them.
    viz_generation: Cell<u64>,
    /// The last position tick and its arrival time, interpolated between ticks.
    position_mark: Cell<Option<(std::time::Instant, f64)>>,
    /// A radio extension is in flight, like _is_fetching_infinite.
    infinite_fetching: Cell<bool>,
    /// Counter behind the queue stamps play_then_radio hands out.
    stamp: Cell<u64>,
    /// When a play is written to the account's history.
    history_mode: RefCell<String>,
    /// `download_liked` in the prefs: a like also queues the download.
    download_liked: Cell<bool>,
    /// The video this session has already recorded, so it records once.
    history_recorded: RefCell<Option<String>>,
    /// The video already written to the play log on this device.
    local_logged: RefCell<Option<String>>,
    /// Seconds of the current track heard, what "after 30 seconds" counts.
    listened: RefCell<Listened>,
    /// Videos already looked up for an audio twin, so the lookup is paid once.
    swap_checked: RefCell<std::collections::HashSet<String>>,
    /// Told when a play starts or its metadata is corrected. See `on_play`.
    play_listeners: RefCell<Vec<PlayListener>>,
    /// Turned down while another player plays.
    ducked: Cell<bool>,
    /// Set while the audio-version swap writes its metadata, so the source id survives it.
    swapping: Cell<bool>,
    /// Where the queue is kept between runs.
    session_file: std::path::PathBuf,
    /// `restore_queue` in the prefs: the queue is saved as it changes and comes back at startup.
    keep_session: Cell<bool>,
    /// A save is waiting for the queue to stop changing.
    session_save: RefCell<Option<glib::SourceId>>,
    /// The song a restored session stopped in and how far, for the first play to seek to.
    resume: RefCell<Option<(String, f64)>>,
}

impl Player {
    pub fn new(net: NetHandle, downloads: Arc<Downloads>, local: Arc<LocalLibrary>, audio: AudioHandle, events: AudioEvents, paths: &Paths) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            downloads,
            local,
            loaded: RefCell::new(None),
            state: PlayerState::new(),
            queue: RefCell::new(Queue::default()),
            audio,
            audio_events: RefCell::new(Some(events)),
            net,
            counter: Cell::new(0),
            current: Cell::new(0),
            volume_set_at: Cell::new(None),
            armed_next: RefCell::new(None),
            inflight: RefCell::new(None),
            retries: Cell::new(0),
            viz_queue: RefCell::new(std::collections::VecDeque::new()),
            viz_generation: Cell::new(0),
            position_mark: Cell::new(None),
            infinite_fetching: Cell::new(false),
            stamp: Cell::new(0),
            history_mode: RefCell::new(paths.read_prefs().get("history_mode").and_then(|v| v.as_str()).unwrap_or(HISTORY_IMMEDIATE).to_owned()),
            download_liked: Cell::new(paths.read_prefs().get("download_liked").and_then(|v| v.as_bool()).unwrap_or(false)),
            history_recorded: RefCell::new(None),
            local_logged: RefCell::new(None),
            listened: RefCell::new(Listened::default()),
            swap_checked: RefCell::new(std::collections::HashSet::new()),
            play_listeners: RefCell::new(Vec::new()),
            ducked: Cell::new(false),
            swapping: Cell::new(false),
            session_file: crate::session::file(paths),
            keep_session: Cell::new(session_allowed() && paths.read_prefs().get("restore_queue").and_then(|v| v.as_bool()).unwrap_or(true)),
            session_save: RefCell::new(None),
            resume: RefCell::new(None),
        })
    }

    /// Follow plays for the app's lifetime. A metadata re-emit mid-load never
    /// arrives as Started, so a listening clock is not restarted by one.
    pub fn on_play(&self, listener: impl Fn(&PlayEvent) + 'static) {
        self.play_listeners.borrow_mut().push(Box::new(listener));
    }

    fn emit_play(&self, event: PlayEvent) {
        for listener in self.play_listeners.borrow().iter() {
            listener(&event);
        }
    }

    /// Port of _precache_next: resolve the three tracks either side of the
    /// playing one, so Next, Previous and a short jump start from the stream
    /// cache. One after another on the runtime, and only what is not on disk.
    fn precache_neighbours(&self) {
        const REACH: usize = 3;
        let (tracks, current) = {
            let queue = self.queue.borrow();
            (queue.tracks().to_vec(), queue.current())
        };
        let Some(current) = current else { return };
        let wanted: Vec<VideoId> = (1..=REACH)
            .flat_map(|step| [current.checked_add(step), current.checked_sub(step)])
            .flatten()
            .filter_map(|i| tracks.get(i))
            .filter(|t| !t.video_id.0.is_empty() && !t.is_upload() && !self.downloads.is_downloaded(&t.video_id.0))
            .map(|t| t.video_id.clone())
            .collect();
        if wanted.is_empty() {
            return;
        }
        let resolver = self.net.resolver().clone();
        let auth = self.net.client().media_auth();
        self.net.spawn(async move {
            for video_id in wanted {
                if let Err(err) = resolver.resolve(video_id.clone(), auth.clone()).await {
                    tracing::debug!(%video_id, %err, "neighbour not pre-resolved");
                }
            }
        });
    }

    /// A track queued from a search or a shelf often has no album, which
    /// leaves Discord's art caption and the scrobble's album blank. The watch
    /// panel knows it, so it is asked once per play, off the hot path.
    fn backfill_album(&self, track: &Track) {
        if track.album.is_some() || track.video_id.0.is_empty() || track.is_upload() || track.video_id.0.starts_with("demo:") {
            return;
        }
        let api = self.net.client().api();
        let video_id = track.video_id.clone();
        let wanted = video_id.0.clone();
        let handle = self.net.spawn(async move { crate::net::playlists::get_watch_playlist(&*api, Some(&wanted), None, 1, false).await });
        let weak = self.weak_self();
        glib::spawn_future_local(async move {
            let album = handle.await.ok().and_then(Result::ok).and_then(|w| w.tracks.into_iter().map(|t| t.track).find(|t| t.video_id == video_id)).and_then(|t| t.album);
            if let (Some(player), Some(album)) = (weak.upgrade(), album) {
                // Only the album: the row's own title and artists stay as the listener saw them.
                player.refresh_track_metadata(&Track { video_id, album: Some(album), ..Track::default() });
            }
        });
    }

    /// Port of _apply_metadata: fresh title, artists, album and art for a
    /// track, written over every copy in the queue and over what is playing.
    pub fn refresh_track_metadata(&self, fresh: &Track) {
        if !self.queue.borrow_mut().refresh_metadata(fresh) {
            return;
        }
        self.sync_queue_model();
        let current = self.queue.borrow().current_track().cloned();
        if let Some(current) = current.filter(|t| t.video_id == fresh.video_id) {
            self.apply_track_metadata(Some(&current));
            self.emit_play(PlayEvent::Refined(current));
        }
    }

    /// Change when plays are written to the account's history, live.
    pub fn set_history_mode(&self, mode: &str) {
        self.history_mode.replace(mode.to_owned());
    }

    // -- the queue between runs --------------------------------------------

    /// Turn keeping the queue between runs on or off, live. Off forgets the saved one.
    pub fn set_keep_session(&self, enabled: bool) {
        if !session_allowed() {
            return;
        }
        self.keep_session.set(enabled);
        if enabled {
            self.save_session();
        } else {
            crate::session::clear(&self.session_file);
        }
    }

    /// Bring back the queue the last run ended with, stopped on its song at its position.
    /// With `play` it starts at once. Call after `start`, before anything else queues.
    pub fn restore_session(&self, play: bool) {
        if !self.keep_session.get() {
            return;
        }
        let Some(session) = crate::session::load(&self.session_file) else { return };
        let (track, shuffle, repeat) = {
            let mut q = self.queue.borrow_mut();
            q.restore(session.queue);
            (q.current_track().cloned(), q.shuffle(), q.repeat())
        };
        tracing::info!(tracks = self.queue.borrow().len(), position = session.position, play, "queue restored");
        self.state.set_shuffle(shuffle);
        self.state.set_repeat(repeat);
        self.state.set_status(PlaybackStatus::Stopped);
        let duration = track.as_ref().and_then(|t| t.duration_seconds).map(f64::from).unwrap_or(0.0);
        // A position at the very end would finish the song the moment it starts.
        let position = if duration > 0.0 && session.position > duration - 5.0 { 0.0 } else { session.position.max(0.0) };
        self.state.set_duration(duration);
        self.state.set_position(position);
        self.apply_track_metadata(track.as_ref());
        self.sync_queue_model();
        if let Some(track) = track {
            self.resume.replace(Some((track.video_id.0.clone(), position)));
            if play {
                self.load_current();
            }
        }
    }

    /// Save soon, once a burst of queue changes has passed.
    fn schedule_session_save(&self) {
        if !self.keep_session.get() || self.session_save.borrow().is_some() {
            return;
        }
        let weak = self.weak_self();
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
            if let Some(player) = weak.upgrade() {
                player.session_save.take();
                player.save_session();
            }
        });
        self.session_save.replace(Some(id));
    }

    fn save_session(&self) {
        if !self.keep_session.get() {
            return;
        }
        if let Some(id) = self.session_save.take() {
            id.remove();
        }
        let queue = self.queue.borrow().snapshot();
        if queue.tracks.is_empty() {
            crate::session::clear(&self.session_file);
            return;
        }
        // A restored song that never played is still where the last run left it.
        let position = match self.resume.borrow().as_ref() {
            Some((_, position)) if self.state.status() == PlaybackStatus::Stopped => *position,
            _ => self.state.position(),
        };
        crate::session::save(&self.session_file, &crate::session::Session { queue, position });
    }

    /// Turn downloading on a like on or off, live.
    pub fn set_download_liked(&self, enabled: bool) {
        self.download_liked.set(enabled);
    }

    pub fn state(&self) -> &PlayerState {
        &self.state
    }

    pub fn net(&self) -> &NetHandle {
        &self.net
    }

    pub fn current_track(&self) -> Option<Track> {
        self.queue.borrow().current_track().cloned()
    }

    pub fn queue_tracks(&self) -> Vec<Track> {
        self.queue.borrow().tracks().to_vec()
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.queue.borrow().repeat()
    }

    /// Whether Next and Previous have anywhere to go, for the transport bar
    /// and the system controls. The queue decides; nobody re-derives it.
    pub fn bounds(&self) -> Bounds {
        self.queue.borrow().bounds(self.state.position())
    }

    /// Port of pull_visualizer_bands: the spectrum frame the sink is playing
    /// right now, or None while paused or stopped so the bars fall. The most
    /// recent entry whose stream time the play-head has reached wins;
    /// entries more than a second behind are dropped.
    pub fn pull_visualizer_bands(&self) -> Option<Vec<f32>> {
        if self.state.status() != PlaybackStatus::Playing {
            return None;
        }
        let mut queue = self.viz_queue.borrow_mut();
        if queue.is_empty() {
            return None;
        }

        let Some((at, position)) = self.position_mark.get() else {
            return queue.back().map(|(_, b)| b.clone());
        };
        let pos_ns = ((position + at.elapsed().as_secs_f64()) * 1e9) as i64;
        let mut latest = None;
        for (st, bands) in queue.iter() {
            if *st < 0 || *st <= pos_ns {
                latest = Some(bands.clone());
            } else {
                break;
            }
        }
        let stale = pos_ns - 1_000_000_000;
        while queue.front().is_some_and(|(st, _)| *st >= 0 && *st < stale) {
            queue.pop_front();
        }
        latest
    }

    fn clear_visualizer_queue(&self) {
        self.viz_queue.borrow_mut().clear();
        self.position_mark.set(None);
    }

    pub fn local(&self) -> &Arc<LocalLibrary> {
        &self.local
    }

    /// Rate a track. Applies locally at once, reverts if the server rejects it.
    /// Without a session the like lives in the local library instead.
    pub fn set_like_status(&self, video_id: VideoId, status: LikeStatus) {
        self.rate(video_id, status, None);
    }

    /// `set_like_status` from a row that holds the track: a song liked off
    /// the queue is known by nothing else here.
    pub fn rate(&self, video_id: VideoId, status: LikeStatus, known: Option<Track>) {
        let known = self.queue.borrow().tracks().iter().find(|t| t.video_id == video_id).cloned().or(known);
        if let Some(track) = &known {
            self.emit_play(PlayEvent::Rated(track.clone(), status));
        }
        if status == LikeStatus::Like && self.download_liked.get() {
            self.download_liked_track(&video_id, known.clone());
        }
        let client = self.net.client().clone();
        if !client.auth_state().has_session() {
            let track = self.local.track_or_stub(&video_id, known);
            self.local.set_liked(&track, status == LikeStatus::Like);
            self.apply_like_locally(&video_id, status);
            self.state.emit_queue_changed();
            return;
        }
        let previous = client
            .known_like_status(video_id.as_str())
            .or_else(|| {
                self.queue
                    .borrow()
                    .tracks()
                    .iter()
                    .find(|t| t.video_id == video_id)
                    .map(|t| t.like_status)
            })
            .unwrap_or_default();
        self.apply_like_locally(&video_id, status);
        let vid = video_id.clone();
        let handle = self
            .net
            .spawn(async move { client.rate_song(vid.as_str(), status).await });
        let weak = self.weak_self();
        glib::spawn_future_local(async move {
            let Ok(Err(err)) = handle.await else { return };
            tracing::warn!(%err, %video_id, "rating failed");
            if let Some(player) = weak.upgrade() {
                player.apply_like_locally(&video_id, previous);
                player.state.emit_notice(&tr!("Couldn't update rating"));
            }
        });
    }

    /// Queue a liked track for download. A like from a card carries only the
    /// id, and the download job fills in the rest.
    fn download_liked_track(&self, video_id: &VideoId, known: Option<Track>) {
        let track = known.unwrap_or_else(|| Track { video_id: video_id.clone(), ..Track::default() });
        if track.is_live {
            return;
        }
        self.downloads.queue_tracks(vec![track], "", "");
    }

    /// Look up the likes that were saved as a bare id and give them their
    /// title, artist and cover. Call once at startup, when the network may be used.
    pub fn fill_liked_stubs(&self) {
        let stubs = self.local.liked_stubs();
        if stubs.is_empty() {
            return;
        }
        tracing::info!(count = stubs.len(), "looking up likes saved without a title");
        let (api, local) = (self.net.client().api(), self.local.clone());
        self.net.spawn(async move {
            for video_id in stubs {
                match crate::net::playlists::get_watch_playlist(&*api, Some(video_id.as_str()), None, 1, false).await {
                    Ok(watch) => {
                        if let Some(track) = watch.tracks.into_iter().map(|w| w.track).find(|t| t.video_id == video_id) {
                            local.fill_liked(&track);
                        }
                    }
                    // Offline, most likely. The next start tries again.
                    Err(err) => {
                        tracing::debug!(%err, "like lookup failed");
                        break;
                    }
                }
            }
        });
    }

    fn apply_like_locally(&self, video_id: &VideoId, status: LikeStatus) {
        self.net
            .client()
            .set_known_like_status(video_id.as_str(), status);
        self.queue.borrow_mut().set_like_status(video_id, status);
        if self.state.video_id() == video_id.as_str() {
            self.state.set_like_status(status.as_str().to_owned());
        }
        self.state.emit_like_changed(video_id.as_str(), status.as_str());
    }

    /// Attach the event pumps to the GTK main context. Call once, from startup.
    pub fn start(self: &Rc<Self>) {
        let Some(events) = self.audio_events.borrow_mut().take() else {
            return;
        };

        let weak = Rc::downgrade(self);
        let control = events.control;
        glib::spawn_future_local(async move {
            while let Ok(event) = control.recv().await {
                let Some(player) = weak.upgrade() else { break };
                player.on_audio_event(event);
            }
        });

        let weak = Rc::downgrade(self);
        let telemetry = events.telemetry;
        glib::spawn_future_local(async move {
            while let Ok(item) = telemetry.recv().await {
                let Some(player) = weak.upgrade() else { break };
                player.on_telemetry(item);
            }
        });

        let weak = Rc::downgrade(self);
        let mut auth = self.net.client().subscribe_auth();
        glib::spawn_future_local(async move {
            loop {
                let snapshot = auth.borrow_and_update().clone();
                let Some(player) = weak.upgrade() else { break };
                player.apply_auth(&snapshot);
                if auth.changed().await.is_err() {
                    break;
                }
            }
        });

        // Deferred validation of the saved session, same as check_auth() in window.py.
        self.validate_session();
    }

    /// Confirm the saved session with YouTube. In offline mode this waits until the mode is switched off.
    fn validate_session(&self) {
        if crate::net::offline::sealed() {
            return;
        }
        let client = self.net.client().clone();
        self.net.spawn(async move {
            if let Err(err) = client.validate().await {
                tracing::warn!(%err, "session validation failed");
            }
        });
    }

    pub fn shutdown(&self) {
        // First, while the position is still the listener's.
        self.save_session();
        self.abort_inflight();
        self.audio.send(AudioCommand::Stop);
        self.audio.shutdown();
    }

    // -- queue API (public surface for the UI) ----------------------------

    /// Load a queue and select `start_index` without starting playback.
    /// Used for the demo queue and, later, for restoring the last session.
    pub fn stage_tracks(&self, tracks: Vec<Track>, start_index: usize) {
        self.abort_inflight();
        self.disarm_gapless();
        self.audio.send(AudioCommand::Stop);
        let track = {
            let mut q = self.queue.borrow_mut();
            q.stage(tracks, start_index);
            q.current_track().cloned()
        };
        self.state.set_shuffle(false);
        self.state.set_status(PlaybackStatus::Stopped);
        self.state.set_position(0.0);
        self.state.set_duration(
            track
                .as_ref()
                .and_then(|t| t.duration_seconds)
                .map(f64::from)
                .unwrap_or(0.0),
        );
        self.apply_track_metadata(track.as_ref());
        self.sync_queue_model();
    }

    pub fn play_tracks(
        &self,
        tracks: Vec<Track>,
        start_index: usize,
        shuffle: bool,
        source: Option<QueueSource>,
        infinite: bool,
    ) {
        let step = self.queue.borrow_mut().replace(tracks, start_index, shuffle, source, infinite);
        self.state.set_shuffle(shuffle);
        self.sync_queue_model();
        self.apply(step);
        if self.state.queue_length() > 0 {
            self.state.emit_queue_started();
        }
    }

    /// Like play_tracks, but a queue that starts on the track already playing
    /// takes over around it instead of starting it again.
    pub fn play_tracks_around_current(&self, tracks: Vec<Track>, start_index: usize, source: Option<QueueSource>, infinite: bool) {
        // A stopped track has no playback to keep.
        if self.state.status() == PlaybackStatus::Stopped {
            return self.play_tracks(tracks, start_index, false, source, infinite);
        }
        let step = self.queue.borrow_mut().replace_around_current(tracks, start_index, source, infinite);
        self.state.set_shuffle(false);
        self.sync_queue_model();
        match step {
            Step::Stay => {
                if self.state.status() == PlaybackStatus::Paused {
                    self.play();
                }
                self.maybe_extend_infinite();
            }
            step => self.apply(step),
        }
        if self.state.queue_length() > 0 {
            self.state.emit_queue_started();
        }
    }

    pub fn add_to_queue(&self, tracks: Vec<Track>, play_next: bool) {
        let was_empty = self.state.queue_length() == 0;
        let step = self.queue.borrow_mut().insert(tracks, play_next);
        self.sync_queue_model();
        self.apply(step);
        if was_empty && self.state.queue_length() > 0 {
            self.state.emit_queue_started();
        }
    }

    pub fn remove_from_queue(&self, index: usize) {
        let step = self.queue.borrow_mut().remove(index);
        self.sync_queue_model();
        self.apply(step);
    }

    pub fn move_queue_item(&self, old_index: usize, new_index: usize) -> bool {
        if !self.queue.borrow_mut().move_item(old_index, new_index) {
            return false;
        }
        self.sync_queue_model();
        true
    }

    pub fn clear_queue(&self) {
        self.abort_inflight();
        // A fresh generation makes any in-flight resolution stale.
        self.current.set(self.alloc_generation());
        self.queue.borrow_mut().clear();
        self.audio.send(AudioCommand::Stop);
        self.state.set_status(PlaybackStatus::Stopped);
        self.state.set_shuffle(false);
        self.apply_track_metadata(None);
        self.sync_queue_model();
    }

    pub fn play_queue_index(&self, index: usize) {
        let step = self.queue.borrow_mut().jump(index);
        self.apply(step);
    }

    pub fn next(&self) {
        let step = self.queue.borrow_mut().advance();
        self.apply(step);
    }

    pub fn previous(&self) {
        let step = self.queue.borrow_mut().back(self.state.position());
        self.apply(step);
    }

    pub fn toggle_shuffle(&self) {
        let shuffled = self.queue.borrow_mut().toggle_shuffle();
        self.state.set_shuffle(shuffled);
        self.sync_queue_model();
    }

    /// Shuffle on or off, for callers that know which they want.
    pub fn set_shuffle(&self, on: bool) {
        if self.queue.borrow().shuffle() != on {
            self.toggle_shuffle();
        }
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        self.queue.borrow_mut().set_repeat(mode);
        self.state.set_repeat(mode);
        // Repeat changes what follows the current track, so what is armed may be wrong.
        self.resync_gapless();
    }

    /// Carry out what the queue decided.
    fn apply(&self, step: Step) {
        match step {
            Step::Load(_) => {
                self.load_current();
                self.maybe_extend_infinite();
            }
            Step::Restart => self.seek(0.0),
            Step::Stop => {
                self.stop();
                self.mark_current(None);
            }
            // A deduped batch can leave a radio dry before the halfway trigger fires.
            Step::Extend => self.force_radio_extend(),
            Step::Stay => {}
        }
    }

    // -- transport API ----------------------------------------------------

    pub fn play(&self) {
        if self.queue.borrow().current().is_none() {
            return;
        }
        self.audio.send(AudioCommand::Play);
    }

    pub fn pause(&self) {
        self.audio.send(AudioCommand::Pause);
    }

    pub fn toggle_play(&self) {
        match self.state.status() {
            PlaybackStatus::Playing => self.pause(),
            PlaybackStatus::Paused => self.play(),
            PlaybackStatus::Stopped if self.queue.borrow().current().is_some() => self.load_current(),
            _ => {}
        }
    }

    pub fn stop(&self) {
        self.abort_inflight();
        self.disarm_gapless();
        self.audio.send(AudioCommand::Stop);
        self.state.set_status(PlaybackStatus::Stopped);
        self.state.set_position(0.0);
    }

    pub fn seek(&self, seconds: f64) {
        // Queued spectrum frames belong to the old position on either side of the seek.
        self.clear_visualizer_queue();
        self.audio.send(AudioCommand::Seek { seconds });
        let target = seconds.max(0.0);
        self.state.set_position(target);
        self.state.emit_seeked(target);
    }

    /// The state takes the new level at once; the sink's report of it would
    /// arrive late and, while dragging, behind the pointer.
    pub fn set_volume(&self, volume: f64) {
        let volume = volume.clamp(0.0, 1.0);
        self.volume_set_at.set(Some(std::time::Instant::now()));
        if (self.state.volume() - volume).abs() > 1e-3 {
            self.state.set_volume(volume);
        }
        self.audio.send(AudioCommand::SetVolume(volume));
    }

    pub fn set_mute(&self, muted: bool) {
        self.audio.send(AudioCommand::SetMute(muted));
    }

    // -- loading ----------------------------------------------------------

    fn alloc_generation(&self) -> u64 {
        let g = self.counter.get() + 1;
        self.counter.set(g);
        g
    }

    fn abort_inflight(&self) {
        if let Some(handle) = self.inflight.borrow_mut().take() {
            handle.abort();
        }
    }

    fn disarm_gapless(&self) {
        if self.armed_next.borrow_mut().take().is_some() {
            self.audio.send(AudioCommand::DisarmNext);
        }
    }

    /// Keep the armed track in step with the queue after an edit.
    ///
    /// Only an edit that changes what follows the current track makes the
    /// armed URI wrong. Disarming on every edit meant a radio extension, which
    /// appends to the queue, cancelled gapless for the rest of the track.
    fn resync_gapless(&self) {
        let armed = self.armed_next.borrow().as_ref().map(|a| a.video_id.clone());
        let (wanted_index, wanted) = {
            let q = self.queue.borrow();
            let index = q.armable_next();
            (index, index.and_then(|i| q.track_at(i)).map(|t| t.video_id.clone()))
        };
        if armed == wanted {
            // Same track, but a shuffle toggle, a move or a removal may have shifted its row.
            if let (Some(armed), Some(index)) = (self.armed_next.borrow_mut().as_mut(), wanted_index) {
                armed.index = index;
            }
            return;
        }
        self.disarm_gapless();
        if wanted.is_some() && self.state.status() == PlaybackStatus::Playing {
            self.arm_gapless();
        }
    }

    /// Start playing the queue's current index under a new generation.
    fn load_current(&self) {
        // A new stream restarts stream time; queued frames would mislead the drain.
        self.clear_visualizer_queue();
        let (index, track) = {
            let q = self.queue.borrow();
            match q.current().zip(q.current_track().cloned()) {
                Some(pair) => pair,
                None => {
                    drop(q);
                    self.stop();
                    return;
                }
            }
        };
        self.abort_inflight();
        self.disarm_gapless();
        let generation = self.alloc_generation();
        self.current.set(generation);
        self.retries.set(0);
        // Resolution can take seconds for an uncached stream, and the pipeline
        // would keep playing the old track throughout. Tear it down now, as
        // Player.set_queue and play_queue_index did. The Stopped event this
        // raises carries the old generation, so the Loading state set below
        // survives it. Gapless never comes through here: the pipeline swaps
        // to the armed URI on its own and reports StreamStarted.
        self.audio.send(AudioCommand::Stop);

        self.mark_current(Some(index));
        self.state.set_status(PlaybackStatus::Loading);
        self.state.set_position(0.0);
        self.state
            .set_duration(track.duration_seconds.map(f64::from).unwrap_or(0.0));
        self.apply_track_metadata(Some(&track));
        self.emit_play(PlayEvent::Started(track.clone()));
        self.backfill_album(&track);
        tracing::debug!(generation, index, video_id = %track.video_id, "loading");

        self.spawn_resolve(track, generation, false);
    }

    /// Resolve `track` on the runtime; on success either load it or arm it for gapless.
    fn spawn_resolve(&self, track: Track, generation: u64, arm_only: bool) {
        // A downloaded file needs no resolve and plays offline.
        if let Some(uri) = self.downloads.local_path(track.video_id.as_str()).and_then(|p| glib::filename_to_uri(&p, None).ok()) {
            tracing::debug!(video_id = %track.video_id, "playing the downloaded file");
            if !arm_only {
                *self.loaded.borrow_mut() = Some(StreamInfo { uri: uri.to_string(), is_local: true, ..StreamInfo::default() });
            }
            match arm_only {
                true if self.armed_next.borrow().as_ref().is_some_and(|a| a.generation == generation) => self.audio.send(AudioCommand::ArmNext { uri: uri.to_string(), generation, auth: None }),
                true => {}
                false => {
                    self.apply_gain(&track.video_id);
                    self.audio.send(AudioCommand::Load { uri: uri.to_string(), generation, auth: None });
                    self.measure_download(track.video_id.clone(), generation);
                }
            }
            return;
        }
        // In offline mode a song that is not on disk is never fetched. The queue moves on to one that is.
        if crate::net::offline::sealed() {
            if !arm_only {
                let weak = self.weak_self();
                glib::idle_add_local_once(move || {
                    if let Some(player) = weak.upgrade().filter(|p| p.current.get() == generation) {
                        player.skip_to_downloaded();
                    }
                });
            }
            return;
        }
        let auth = self.net.client().media_auth();
        let resolver = self.net.resolver().clone();
        let video_id = track.video_id.clone();
        let resolve_auth = auth.clone();
        // Port of the swap _fetch_and_play does before yt-dlp runs: a music
        // video's audio twin is the cleaner album master, and its id is what
        // the stream cache should be keyed on, so this has to happen first.
        // An armed track goes through the same swap, or every track after the
        // first of an album would play as its music video.
        let swap = self.wants_audio_version(&track);
        let api = self.net.client().api();
        let handle = self.net.spawn(async move {
            if !swap {
                return (None, resolver.resolve(video_id, resolve_auth).await);
            }
            // The lookup is the slow half, over a second for some videos, so the
            // video's own stream resolves alongside it. Most lookups find no twin
            // and that stream is the one to play. When there is a twin the extra
            // resolve cost nothing but a request, and the twin resolves in a
            // fraction of a second through the player endpoint.
            let lookup = async {
                match crate::net::playlists::find_audio_version(&api, video_id.as_str()).await {
                    Ok(twin) => twin,
                    Err(err) => {
                        tracing::warn!(%err, video_id = %video_id, "audio-version lookup failed");
                        None
                    }
                }
            };
            let (twin, own) = tokio::join!(lookup, resolver.resolve(video_id.clone(), resolve_auth.clone()));
            match twin {
                Some(twin) => {
                    let resolved = resolver.resolve(twin.video_id.clone(), resolve_auth).await;
                    (Some(twin), resolved)
                }
                None => (None, own),
            }
        });
        if !arm_only {
            *self.inflight.borrow_mut() = Some(handle.abort_handle());
        }

        let weak = self.weak_self();
        glib::spawn_future_local(async move {
            let outcome = handle.await;
            let Some(player) = weak.upgrade() else { return };
            let Ok((twin, result)) = outcome else { return };
            if arm_only {
                if !player.armed_next.borrow().as_ref().is_some_and(|a| a.generation == generation) {
                    // The answer went unused, so the track is asked about again when it loads.
                    if swap {
                        player.swap_checked.borrow_mut().remove(track.video_id.as_str());
                    }
                    return;
                }
                if let Some(twin) = twin {
                    player.arm_audio_version(&track, twin);
                }
                if let Ok(info) = result {
                    player.audio.send(AudioCommand::ArmNext {
                        uri: info.uri,
                        generation,
                        auth,
                    });
                }
                return;
            }
            if player.current.get() != generation {
                tracing::debug!(generation, "stale resolution dropped");
                return;
            }
            player.inflight.borrow_mut().take();
            // Everything below reads the track that is actually going to play.
            let track = match twin {
                Some(twin) => player.apply_audio_version(&track, twin),
                None => track,
            };
            match result {
                Ok(info) => {
                    // The bars show LIVE from the stream itself, so a queue entry that did not know still gets it.
                    if !arm_only && crate::audio::is_live_uri(&info.uri) {
                        player.state.set_live(true);
                    }
                    *player.loaded.borrow_mut() = Some(info.clone());
                    if !info.from_cache {
                        player.refine_metadata(
                            &track,
                            info.title.as_deref(),
                            info.uploader.as_deref(),
                            info.thumbnail.as_deref(),
                        );
                    }
                    player.apply_gain(&track.video_id);
                    player.audio.send(AudioCommand::Load {
                        uri: info.uri,
                        generation,
                        auth,
                    });
                }
                Err(err) => {
                    tracing::warn!(video_id = %track.video_id, %err, "resolution failed");
                    player.track_failed(track, summarize_error(&err.to_string()));
                }
            }
        });
    }

    /// A file downloaded before normalization came along has never been measured. The stream's details say how loud it is.
    fn measure_download(&self, video_id: VideoId, generation: u64) {
        if crate::net::loudness::known(video_id.as_str()) || crate::net::offline::sealed() || video_id.as_str().contains(':') {
            return;
        }
        let resolver = self.net.resolver().clone();
        let id = video_id.clone();
        let handle = self.net.spawn(async move { resolver.resolve(id, None).await.is_ok() });
        let weak = self.weak_self();
        glib::spawn_future_local(async move {
            let (Some(player), Ok(true)) = (weak.upgrade(), handle.await) else { return };
            if player.current.get() == generation {
                player.apply_gain(&video_id);
            }
        });
    }

    fn apply_gain(&self, video_id: &VideoId) {
        let duck = if self.ducked.get() { DUCKED_GAIN } else { 1.0 };
        self.audio.send(AudioCommand::SetGain(crate::net::loudness::gain(video_id.as_str()) * duck));
    }

    /// Another player started or stopped. The song in the speakers follows at once.
    pub fn set_ducked(&self, ducked: bool) {
        tracing::debug!(ducked, "another player");
        self.ducked.set(ducked);
        self.apply_gain(&VideoId(self.state.video_id()));
    }

    /// The Normalize Volume setting. The song playing changes straight away.
    pub fn set_normalize_volume(&self, on: bool) {
        crate::net::loudness::set_enabled(on);
        self.apply_gain(&VideoId(self.state.video_id()));
    }

    /// What is playing and how, for the Stream Info panel in the expanded
    /// player. The pipeline half is queried on the audio thread; `full` keeps
    /// the whole signed URI, which is what the Copy button wants.
    pub async fn stream_debug(&self, full: bool) -> String {
        let mut lines = Vec::new();
        let track = self.current_track();
        lines.push(format!("Track:      {}", track.as_ref().map(|t| t.video_id.0.clone()).unwrap_or_else(|| "none".to_owned())));
        if let Some(track) = &track {
            lines.push(format!("Title:      {} - {}", track.artist, track.title));
        }
        let loaded = self.loaded.borrow().clone();
        match &loaded {
            Some(info) if info.is_local => lines.push("Source:     local file".to_owned()),
            Some(info) if info.from_cache => lines.push("Source:     cached stream url".to_owned()),
            Some(_) => lines.push("Source:     fresh resolution".to_owned()),
            None => lines.push("Source:     nothing loaded".to_owned()),
        }
        if let Some(info) = &loaded {
            let format = [info.format_id.as_deref(), info.protocol.as_deref(), info.ext.as_deref(), info.acodec.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" - ");
            if !format.is_empty() {
                lines.push(format!("Format:     {format}"));
            }
            // Signed urls run to several hundred characters, too wide for the panel.
            let uri = match full || info.uri.len() <= 96 {
                true => info.uri.clone(),
                false => format!("{}…", &info.uri[..96]),
            };
            lines.push(format!("URI:        {uri}"));
        }
        let (reply, answers) = async_channel::bounded(1);
        self.audio.send(AudioCommand::Describe { reply });
        match answers.recv().await {
            Ok(text) => lines.push(text),
            Err(_) => lines.push("State:      the audio thread did not answer".to_owned()),
        }
        lines.join("\n")
    }

    /// Jump to the next queued song that is downloaded, or stop when none is left.
    fn skip_to_downloaded(&self) {
        let next = {
            let q = self.queue.borrow();
            let from = q.current().map_or(0, |i| i + 1);
            (from..q.len()).find(|i| q.track_at(*i).is_some_and(|t| self.downloads.is_downloaded(t.video_id.as_str())))
        };
        match next {
            Some(index) => {
                let step = self.queue.borrow_mut().jump(index);
                self.apply(step);
            }
            None => {
                self.state.emit_notice(&tr!("Offline mode is on, and this song is not downloaded"));
                self.stop();
            }
        }
    }

    /// Offline mode was switched. Turned on, a stream from the network stops and nothing from it stays armed. Turned off, the session is checked.
    pub fn offline_changed(&self) {
        if !crate::net::offline::sealed() {
            // The session was never checked if the app started in offline mode.
            self.validate_session();
            return;
        }
        self.disarm_gapless();
        let streaming = self.loaded.borrow().as_ref().is_some_and(|info| !info.is_local);
        if streaming || self.state.status() == PlaybackStatus::Loading {
            self.stop();
        }
    }

    /// A song would not load. With the network gone, as just after waking from sleep, every
    /// next song fails the same way, and moving on would run through the whole queue. So the
    /// song waits for the network instead, and only a song that fails online is skipped.
    fn track_failed(&self, track: Track, error: String) {
        let generation = self.current.get();
        let handle = self.net.spawn(crate::net::online::reachable());
        let weak = self.weak_self();
        glib::spawn_future_local(async move {
            let online = handle.await.unwrap_or(true);
            let Some(player) = weak.upgrade().filter(|p| p.current.get() == generation) else { return };
            if online {
                player.state.emit_track_error(track.video_id.as_str(), &track.title, &error);
                player.advance_after_failure();
            } else {
                tracing::info!(video_id = %track.video_id, "offline, the song waits for the network");
                player.state.emit_notice(&tr!("Waiting for the network…"));
                player.wait_for_network(generation, Instant::now());
            }
        });
    }

    /// Check every few seconds until the network is back, then load the same song again.
    fn wait_for_network(&self, generation: u64, since: Instant) {
        let weak = self.weak_self();
        glib::timeout_add_local_once(NETWORK_RECHECK, move || {
            let Some(player) = weak.upgrade().filter(|p| p.current.get() == generation) else { return };
            if since.elapsed() > NETWORK_WAIT_MAX {
                player.state.emit_notice(&tr!("No network, playback stopped"));
                player.stop();
                return;
            }
            let handle = player.net.spawn(crate::net::online::reachable());
            let weak = player.weak_self();
            glib::spawn_future_local(async move {
                let online = handle.await.unwrap_or(false);
                let Some(player) = weak.upgrade().filter(|p| p.current.get() == generation) else { return };
                if online {
                    tracing::info!("network back, loading the song again");
                    player.load_current();
                } else {
                    player.wait_for_network(generation, since);
                }
            });
        });
    }

    fn advance_after_failure(&self) {
        let step = self.queue.borrow_mut().failed_current();
        self.apply(step);
    }

    /// Pre-resolve the following track and hand its URI to playbin for a gapless switch.
    fn arm_gapless(&self) {
        let next = {
            let q = self.queue.borrow();
            // A live stream fires about-to-finish a few seconds in, at the end of each
            // fragment, and playbin would take the armed track as its cue to switch.
            if q.current_track().is_some_and(|t| t.is_live) {
                return;
            }
            q.armable_next().and_then(|i| q.track_at(i).map(|t| (i, t.clone())))
        };
        let Some((index, track)) = next else { return };
        if track.is_upload() || track.is_live {
            return;
        }
        let generation = self.alloc_generation();
        self.armed_next.replace(Some(Armed { index, generation, video_id: track.video_id.clone(), source: None }));
        self.spawn_resolve(track, generation, true);
    }

    // -- event application ------------------------------------------------

    fn on_audio_event(&self, event: AudioEvent) {
        match event {
            AudioEvent::VolumeChanged { volume, muted } => {
                // A change from outside (the system mixer, another app) still lands.
                let echo = self.volume_set_at.get().is_some_and(|at| at.elapsed() < VOLUME_ECHO_WINDOW);
                if !echo && (self.state.volume() - volume).abs() > 1e-3 {
                    self.state.set_volume(volume);
                }
                if self.state.muted() != muted {
                    self.state.set_muted(muted);
                }
            }
            AudioEvent::StreamStarted { generation } => {
                if let Some(armed) = self.armed_next.borrow_mut().take() {
                    if armed.generation == generation {
                        let index = armed.index;
                        self.current.set(generation);
                        self.retries.set(0);
                        let track = self.queue.borrow_mut().adopt(index).cloned();
                        if let Some(track) = &track {
                            self.apply_gain(&track.video_id);
                        }
                        self.mark_current(Some(index));
                        self.clear_visualizer_queue();
                        self.state.set_position(0.0);
                        self.state.set_duration(
                            track
                                .as_ref()
                                .and_then(|t| t.duration_seconds)
                                .map(f64::from)
                                .unwrap_or(0.0),
                        );
                        // Rows on the page the listener came from still hold the video's id.
                        let swapped = armed.source.is_some();
                        if let Some(source) = armed.source {
                            self.state.set_source_video_id(source.0);
                        }
                        self.swapping.set(swapped);
                        self.apply_track_metadata(track.as_ref());
                        self.swapping.set(false);
                        if let Some(track) = track {
                            self.emit_play(PlayEvent::Started(track));
                        }
                    }
                }
            }
            AudioEvent::StateChanged { generation, status } => {
                if generation != self.current.get()
                    && !self.armed_next.borrow().as_ref().is_some_and(|a| a.generation == generation)
                {
                    return;
                }
                tracing::debug!(generation, ?status, "audio state");
                if status == PlaybackStatus::Playing
                    && self.state.status() != PlaybackStatus::Playing
                {
                    self.retries.set(0);
                    if self.armed_next.borrow().is_none() {
                        self.arm_gapless();
                    }
                    self.precache_neighbours();
                    // The first play after a restart picks the song up where the last run left it.
                    if let Some((video_id, position)) = self.resume.take() {
                        let same = self.queue.borrow().current_track().is_some_and(|t| t.video_id.0 == video_id);
                        if same && position > 1.0 {
                            self.seek(position);
                        }
                    }
                }
                self.state.set_status(status);
                self.sync_paused_flag();
                // A pause is a likely last word before the app closes or is killed.
                if status == PlaybackStatus::Paused {
                    self.schedule_session_save();
                }
            }
            AudioEvent::Prerolled { .. } => {}
            AudioEvent::EndOfStream { generation } => {
                if generation != self.current.get() {
                    return;
                }
                let step = self.queue.borrow_mut().finished();
                self.apply(step);
            }
            AudioEvent::Error {
                generation,
                message,
                debug: debug_info,
            } => {
                if generation != self.current.get() {
                    return;
                }
                tracing::warn!(%message, ?debug_info, "stream error");
                let track = self.queue.borrow().current_track().cloned();
                let Some(track) = track else { return };
                if self.retries.get() < STREAM_RETRY_MAX {
                    // googlevideo hosts rotate; a fresh resolution usually lands on a healthy one.
                    self.retries.set(self.retries.get() + 1);
                    let resolver = self.net.resolver().clone();
                    let vid = track.video_id.clone();
                    self.net
                        .spawn(async move { resolver.invalidate(&vid).await });
                    let retries = self.retries.get();
                    // The retry picks the song up where the stream broke, not at 0:00.
                    let position = self.state.position();
                    if self.resume.borrow().is_none() && position > 1.0 {
                        self.resume.replace(Some((track.video_id.0.clone(), position)));
                    }
                    self.load_current();
                    self.retries.set(retries);
                } else {
                    self.track_failed(track, summarize_error(&message));
                }
            }
        }
    }

    fn on_telemetry(&self, item: AudioTelemetry) {
        match item {
            AudioTelemetry::Position {
                generation,
                position,
                duration,
            } => {
                if generation != self.current.get()
                    || self.state.status() == PlaybackStatus::Loading
                {
                    return;
                }
                self.state.set_position(position);
                self.position_mark
                    .set(Some((std::time::Instant::now(), position)));
                let playing = self.state.status() == PlaybackStatus::Playing;
                let listened = self.listened.borrow_mut().tick(&self.state.video_id(), position, playing);
                let length = duration.unwrap_or(self.state.duration());
                if self.history_mode.borrow().as_str() == HISTORY_AFTER_30S && listened >= listen_threshold(length) && playing {
                    self.record_play(&self.state.video_id());
                }
                if playing {
                    self.log_local_play(listened, length);
                }
                if let Some(d) = duration {
                    if (self.state.duration() - d).abs() > 0.1 {
                        self.state.set_duration(d);
                    }
                }
            }
            AudioTelemetry::Spectrum {
                generation,
                stream_time,
                bands,
            } => {
                if generation != self.current.get() {
                    return;
                }
                let mut queue = self.viz_queue.borrow_mut();
                if self.viz_generation.replace(generation) != generation {
                    queue.clear();
                }
                queue.push_back((stream_time, bands));
                // About three seconds at the element's 30 Hz tick.
                while queue.len() > 90 {
                    queue.pop_front();
                }
            }
        }
    }

    fn apply_auth(&self, auth: &AuthState) {
        match auth {
            AuthState::Authenticated(info) => {
                self.state.set_authenticated(true);
                self.state.set_account_name(info.name.clone());
                self.state
                    .set_account_handle(info.handle.clone().unwrap_or_default());
                self.state
                    .set_account_photo_url(info.photo_url.clone().unwrap_or_default());
            }
            other => {
                tracing::debug!(?other, "auth state");
                self.state.set_authenticated(false);
                self.state.set_account_name(String::new());
                self.state.set_account_handle(String::new());
                self.state.set_account_photo_url(String::new());
            }
        }
    }

    // -- state mirroring --------------------------------------------------

    fn apply_track_metadata(&self, track: Option<&Track>) {
        // A different track ends whatever swap the last one went through. The
        // swap itself sets the source id first and keeps the new id, so it survives this.
        let incoming = track.map(|t| t.video_id.0.as_str()).unwrap_or_default();
        if incoming != self.state.video_id() && !self.swapping.get() {
            self.state.set_source_video_id(String::new());
        }
        // A new track is a fresh gate, whichever way it started playing.
        if track.map(|t| t.video_id.0.as_str()) != self.history_recorded.borrow().as_deref() {
            self.history_recorded.replace(None);
        }
        if track.map(|t| t.video_id.0.as_str()) != self.local_logged.borrow().as_deref() {
            self.local_logged.replace(None);
        }
        if let Some(t) = track.filter(|_| self.history_mode.borrow().as_str() == HISTORY_IMMEDIATE) {
            self.record_play(&t.video_id.0);
        }
        // Notify once all fields are set, or a handler pairs the new id with the old rating.
        let _notify = self.state.freeze_notify();
        match track {
            Some(t) => {
                self.state.set_title(t.title.clone());
                self.state.set_artist(t.artist.clone());
                // The id before the address: covers look the track's own
                // downloaded art up by id when the address changes.
                self.state.set_video_id(t.video_id.0.clone());
                self.state
                    .set_thumbnail_url(t.thumb.clone().unwrap_or_default());
                self.state
                    .set_like_status(t.like_status.as_str().to_owned());
                self.state.set_live(t.is_live);
            }
            None => {
                self.state.set_title(String::new());
                self.state.set_artist(String::new());
                self.state.set_live(false);
                self.state.set_thumbnail_url(String::new());
                self.state.set_video_id(String::new());
                self.state.set_like_status("INDIFFERENT".to_owned());
                self.state.set_position(0.0);
                self.state.set_duration(0.0);
            }
        }
    }

    /// Whether this track is worth a lookup for its audio twin.
    ///
    /// Uploads have no counterpart, and a track that says it is already the
    /// audio version needs no lookup. Anything else is asked about once per
    /// session: the answer costs a request, and it does not change.
    fn wants_audio_version(&self, track: &Track) -> bool {
        if !crate::net::twins::enabled() || track.video_id.0.is_empty() || track.entity_id.is_some() {
            return false;
        }
        if track.video_type.as_deref() == Some(AUDIO_VIDEO_TYPE) {
            return false;
        }
        // An episode has no song twin, and a search for one finds a stranger.
        if track.is_episode() {
            return false;
        }
        self.swap_checked.borrow_mut().insert(track.video_id.0.clone())
    }

    /// Put the audio twin in the playing slot, keeping what the queue entry
    /// already knew. Port of the swap block in _fetch_and_play: the id, the
    /// type, and the three display fields move over, the rest stays.
    fn apply_audio_version(&self, previous: &Track, twin: Track) -> Track {
        let swapped = previous.as_audio_version(twin);
        tracing::info!(from = %previous.video_id, to = %swapped.video_id, title = %swapped.title, "playing the audio version");

        if !self.queue.borrow_mut().swap_current(&previous.video_id, swapped.clone()) {
            return swapped;
        }
        // This is the same play under a new id: the history entry the load
        // already recorded stands, so mark it before the metadata goes out.
        // One still waiting for its 30 seconds keeps waiting.
        if self.history_recorded.borrow().as_deref() == Some(previous.video_id.as_str()) {
            self.history_recorded.replace(Some(swapped.video_id.0.clone()));
        }
        self.listened.borrow_mut().rename(&previous.video_id.0, &swapped.video_id.0);
        if self.local_logged.borrow().as_deref() == Some(previous.video_id.as_str()) {
            self.local_logged.replace(Some(swapped.video_id.0.clone()));
        }
        self.sync_queue_model();
        // Rows on the page the listener came from still hold the video's id.
        self.state.set_source_video_id(previous.video_id.0.clone());
        self.swapping.set(true);
        self.apply_track_metadata(Some(&swapped));
        self.swapping.set(false);
        self.emit_play(PlayEvent::Refined(swapped.clone()));
        swapped
    }

    /// Fill placeholder metadata from the resolver, like _fetch_and_play did.    /// The same swap for the armed track, which is not playing yet: only the
    /// queue entry changes, and the bars follow when the stream starts.
    fn arm_audio_version(&self, previous: &Track, twin: Track) {
        let swapped = previous.as_audio_version(twin);
        let Some(index) = self.armed_next.borrow().as_ref().map(|a| a.index) else { return };
        if !self.queue.borrow_mut().swap_at(index, &previous.video_id, swapped.clone()) {
            return;
        }
        tracing::info!(from = %previous.video_id, to = %swapped.video_id, title = %swapped.title, "armed the audio version");
        if let Some(armed) = self.armed_next.borrow_mut().as_mut() {
            armed.video_id = swapped.video_id.clone();
            armed.source = Some(previous.video_id.clone());
        }
        self.sync_queue_model();
    }

    /// Fill placeholder metadata from the resolver, like _fetch_and_play did.
    fn refine_metadata(
        &self,
        track: &Track,
        title: Option<&str>,
        artist: Option<&str>,
        thumb: Option<&str>,
    ) {
        let mut changed = track.clone();
        if changed.title.is_empty() || changed.title == "Loading..." {
            if let Some(t) = title {
                changed.title = t.to_owned();
            }
        }
        if changed.artist.is_empty() || changed.artist == "Unknown" {
            if let Some(a) = artist {
                changed.artist = a.to_owned();
            }
        }
        if changed.thumb.is_none() {
            changed.thumb = thumb.map(str::to_owned);
        }
        if changed == *track {
            return;
        }
        self.queue.borrow_mut().refine_current(&changed);
        self.apply_track_metadata(Some(&changed));
        self.emit_play(PlayEvent::Refined(changed));
    }

    /// Mirror the current index into the store and flip the `playing` flag on the affected rows.
    fn mark_current(&self, index: Option<usize>) {
        let value = index.map(|i| i as i32).unwrap_or(-1);
        if self.state.current_index() != value {
            self.state.set_current_index(value);
            self.schedule_session_save();
        }
        let paused = self.state.status() != PlaybackStatus::Playing;
        let model = self.state.queue_model();
        for i in 0..model.n_items() {
            if let Some(entry) = model.item(i).and_downcast::<QueueEntry>() {
                let playing = index == Some(i as usize);
                if entry.playing() != playing {
                    entry.set_playing(playing);
                }
                if entry.paused() != paused {
                    entry.set_paused(paused);
                }
            }
        }
    }

    /// Keep the playing row's pause indicator in step with the transport state.
    fn sync_paused_flag(&self) {
        let paused = self.state.status() != PlaybackStatus::Playing;
        let model = self.state.queue_model();
        for i in 0..model.n_items() {
            if let Some(entry) = model.item(i).and_downcast::<QueueEntry>() {
                if entry.paused() != paused {
                    entry.set_paused(paused);
                }
            }
        }
    }

    /// Rebuild the ListStore after a structural change.
    /// Mirror the queue into the list model the panels bind to.
    ///
    /// Only the rows that differ are replaced. This used to swap all of them,
    /// and with a queue of 951 that rebuilt every row widget in both queue
    /// views on each sync, which is also when blank tiles showed up in the list.
    fn sync_queue_model(&self) {
        let paused = self.state.status() != PlaybackStatus::Playing;
        let (tracks, current) = {
            let q = self.queue.borrow();
            (q.tracks().to_vec(), q.current())
        };
        let model = self.state.queue_model();
        let old: Vec<QueueEntry> = (0..model.n_items()).filter_map(|i| model.item(i).and_downcast::<QueueEntry>()).collect();
        let old_ids: Vec<String> = old.iter().map(|e| e.video_id()).collect();
        let new_ids: Vec<String> = tracks.iter().map(|t| t.video_id.0.clone()).collect();
        let (prefix, suffix) = crate::state::queue_entry::shared_ends(&old_ids, &new_ids);

        let middle: Vec<QueueEntry> = tracks[prefix..tracks.len() - suffix].iter().enumerate().map(|(offset, t)| QueueEntry::new((prefix + offset) as u32, t, Some(prefix + offset) == current, paused)).collect();
        let removed = old.len() - prefix - suffix;
        if removed > 0 || !middle.is_empty() {
            model.splice(prefix as u32, removed as u32, &middle);
        }
        // The rows that stayed: new positions after the middle moved, fresh metadata, the play marker.
        for (i, entry) in old[..prefix].iter().enumerate() {
            entry.update(i as u32, &tracks[i], Some(i) == current, paused);
        }
        for (offset, entry) in old[old.len() - suffix..].iter().enumerate() {
            let i = tracks.len() - suffix + offset;
            entry.update(i as u32, &tracks[i], Some(i) == current, paused);
        }
        self.state.set_queue_length(tracks.len() as u32);
        self.state.set_queue_duration(tracks.iter().filter_map(|t| t.duration_seconds).sum::<u32>());
        let source_title = self.queue.borrow().source_title().to_owned();
        if self.state.queue_source_title() != source_title {
            self.state.set_queue_source_title(source_title);
        }
        self.mark_current(current);
        self.resync_gapless();
        self.state.emit_queue_changed();
        self.schedule_session_save();
    }

    fn weak_self(&self) -> Weak<Self> {
        self.me.clone()
    }
}

// -- playlist page support ------------------------------------------------

impl Player {
    /// The playlist or album the queue came from, what a page compares itself to.
    pub fn queue_source_id(&self) -> Option<String> {
        self.queue.borrow().source_id().map(str::to_owned)
    }

    pub fn queue_is_infinite(&self) -> bool {
        self.queue.borrow().is_infinite()
    }

    /// Port of add_history_item_async: tell the account this played, once per
    /// track, and put it at the top of the shared cache so the history page
    /// shows it before YouTube's own roll-up catches up.
    ///
    /// `history_mode` in the prefs both apps share decides when this runs:
    /// "immediate" as the track loads, "after_30s" once it has played that
    /// long, "never" not at all.
    fn record_play(&self, video_id: &str) {
        if video_id.is_empty() || self.history_mode.borrow().as_str() == HISTORY_NEVER {
            return;
        }
        // A demo run plays whatever the test needs. That is not the listener's history,
        // unless MIXTAPES_DEMO_PRESENCE=1 lets it through as it does for scrobbles.
        if std::env::var_os("MIXTAPES_DEMO").is_some() && std::env::var_os("MIXTAPES_DEMO_PRESENCE").is_none() {
            return;
        }
        if self.history_recorded.borrow().as_deref() == Some(video_id) {
            return;
        }
        if !matches!(self.net.client().auth_state(), crate::net::ytmusic::AuthState::Authenticated(_)) {
            return;
        }
        self.history_recorded.replace(Some(video_id.to_owned()));

        let api = self.net.client().api();
        let http = self.net.client().http().clone();
        let auth = self.net.client().media_auth();
        let downloads = self.downloads.clone();
        let video_id = video_id.to_owned();
        self.net.spawn(async move {
            match crate::net::history::record_play(&api, &http, auth.as_ref(), &video_id).await {
                Ok(track) => {
                    tracing::debug!(video_id = %track.video_id, "play recorded");
                    crate::net::history::prepend_cached(downloads.store(), &track);
                }
                Err(err) => tracing::warn!(%err, video_id, "recording the play failed"),
            }
        });
    }

    /// Without an account, a listen goes to the play log on this device, which
    /// the local shelves on Home are built from. Once per track, after 30
    /// seconds heard or half the song, and never when history is switched off.
    fn log_local_play(&self, listened: f64, duration: f64) {
        if listened < listen_threshold(duration) || self.history_mode.borrow().as_str() == HISTORY_NEVER {
            return;
        }
        if self.net.client().is_authenticated() {
            return;
        }
        let Some(track) = self.current_track() else { return };
        if self.local_logged.borrow().as_deref() == Some(track.video_id.as_str()) {
            return;
        }
        self.local_logged.replace(Some(track.video_id.0.clone()));
        self.local.log_play(&track);
    }

    /// Add the songs of `source` the queue lacks, each beside its neighbors there.
    pub fn add_missing_to_queue(&self, source: &[Track]) {
        if self.queue.borrow_mut().add_missing(source) > 0 {
            self.sync_queue_model();
        }
    }

    /// Port of Player.extend_queue: append at the end. Under shuffle the new
    /// tracks mix into the upcoming part, never into history or the current song.
    pub fn extend_queue(&self, tracks: Vec<Track>) {
        if tracks.is_empty() {
            return;
        }
        self.queue.borrow_mut().append(tracks);
        self.sync_queue_model();
    }

    /// Port of Player.play_then_radio: play a section, then keep going with a
    /// radio seeded from its last track.
    ///
    /// The queue is stamped with an id of its own so the reply can tell it is
    /// still the queue that asked; the real radio playlist replaces the stamp
    /// once the tracks land, and the infinite extender takes it from there.
    /// `title` names the queue in its header: the shelf the tracks came from.
    pub fn play_then_radio(self: &Rc<Self>, tracks: Vec<Track>, start_index: usize, seed: &str, title: &str) {
        if tracks.is_empty() || seed.is_empty() {
            self.play_tracks(tracks, start_index, false, QueueSource::shelf(title), false);
            return;
        }
        let stamp = format!("home-radio:{seed}:{}", self.next_stamp());
        self.play_tracks(tracks, start_index, false, Some(QueueSource::new(stamp.as_str(), title.trim())), false);

        let api = self.net.client().api();
        let seed = seed.to_owned();
        let handle = self.net.spawn(async move { crate::net::playlists::radio_tracks(&api, Some(&seed), None).await });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let watch = match handle.await {
                Ok(Ok(watch)) => watch,
                Ok(Err(err)) => {
                    tracing::warn!(%err, "section radio failed");
                    return;
                }
                Err(_) => return,
            };
            let Some(player) = weak.upgrade() else { return };
            // The listener has moved on; their queue is not ours to extend.
            if player.queue.borrow().source_id() != Some(stamp.as_str()) {
                return;
            }
            let existing: std::collections::HashSet<String> = player.queue.borrow().tracks().iter().map(|t| t.video_id.0.clone()).collect();
            let fresh: Vec<Track> = watch.tracks.into_iter().map(|t| t.track).filter(|t| !t.video_id.0.is_empty() && !existing.contains(&t.video_id.0)).collect();
            if !fresh.is_empty() {
                player.extend_queue(fresh);
            }
            if let Some(playlist_id) = watch.playlist_id {
                player.queue.borrow_mut().adopt_source(playlist_id, true);
            }
        });
    }

    /// A number that is not the last one, so two sections played in a row
    /// cannot share a stamp.
    fn next_stamp(&self) -> u64 {
        let next = self.stamp.get().wrapping_add(1);
        self.stamp.set(next);
        next
    }

    /// Port of Player.start_radio: fetch a mix for a song or playlist on the
    /// runtime and play it as an infinite queue sourced from the radio id.
    /// A song from a link: the queue YouTube Music would play for it, which is
    /// the linked playlist from that song on, or the song's own radio.
    pub fn play_link(self: &Rc<Self>, video_id: String, playlist_id: Option<String>) {
        let api = self.net.client().api();
        let (vid, list) = (video_id.clone(), playlist_id.clone());
        let handle = self.net.spawn(async move { crate::net::playlists::get_watch_playlist(&api, Some(&vid), list.as_deref(), 50, false).await });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            match handle.await {
                Ok(Ok(watch)) => {
                    let tracks: Vec<Track> = watch.tracks.into_iter().map(|t| t.track).collect();
                    let Some(player) = weak.upgrade() else { return };
                    let Some(index) = tracks.iter().position(|t| t.video_id.as_str() == video_id).or((!tracks.is_empty()).then_some(0)) else {
                        tracing::warn!(video_id, "link: no tracks returned");
                        return;
                    };
                    // A linked playlist ends where it ends. A lone song keeps going as its radio.
                    let infinite = playlist_id.is_none();
                    let title = if infinite { radio_title(&tracks[index].title) } else { String::new() };
                    let source = watch.playlist_id.or(playlist_id).map(|id| QueueSource::new(id, title));
                    player.play_tracks(tracks, index, false, source, infinite);
                }
                Ok(Err(err)) => tracing::warn!(%err, video_id, "link playback failed"),
                Err(_) => {}
            }
        });
    }

    /// `seed_name` is the song, playlist or artist the radio grows from, for the queue header.
    pub fn start_radio(self: &Rc<Self>, video_id: Option<String>, playlist_id: Option<String>, seed_name: &str) {
        let title = radio_title(seed_name);
        let api = self.net.client().api();
        let handle = self.net.spawn(async move {
            crate::net::playlists::radio_tracks(&api, video_id.as_deref(), playlist_id.as_deref())
                .await
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            match handle.await {
                Ok(Ok(watch)) => {
                    let tracks: Vec<Track> = watch.tracks.into_iter().map(|t| t.track).collect();
                    if tracks.is_empty() {
                        tracing::warn!("radio: no tracks returned");
                        return;
                    }
                    if let Some(player) = weak.upgrade() {
                        let source = watch.playlist_id.map(|id| QueueSource::new(id, title));
                        player.play_tracks_around_current(tracks, 0, source, true);
                    }
                }
                Ok(Err(err)) => tracing::warn!(%err, "radio failed"),
                Err(_) => {}
            }
        });
    }
}

/// A demo run plays scratch queues. It neither restores the listener's queue nor
/// overwrites it, unless MIXTAPES_DEMO_SESSION=1 asks for that on purpose.
fn session_allowed() -> bool {
    std::env::var_os("MIXTAPES_DEMO").is_none() || std::env::var_os("MIXTAPES_DEMO_SESSION").is_some()
}

/// What the queue header calls a radio grown from `seed_name`.
fn radio_title(seed_name: &str) -> String {
    if seed_name.is_empty() { tr!("Radio") } else { tr!("Radio of {seed_name}", seed_name) }
}

// -- infinite radio -------------------------------------------------------

impl Player {
    /// Port of _maybe_extend_infinite: fetch more radio tracks when fewer
    /// than fifteen remain or the play-head is past halfway.
    pub fn maybe_extend_infinite(&self) {
        let (infinite, has_source, current, len) = {
            let q = self.queue.borrow();
            (q.is_infinite(), q.source_id().is_some(), q.current(), q.len())
        };
        if !infinite || !has_source || self.infinite_fetching.get() {
            return;
        }
        let Some(current) = current else { return };
        if len == 0 || current >= len {
            return;
        }
        let remaining = len - 1 - current;
        if remaining <= 15 || current >= len / 2 {
            self.start_infinite_fetch();
        }
    }

    /// Port of _start_infinite_fetch: seed the watch playlist from the queue's
    /// tail, retry once from the playing track when the batch was all duplicates.
    fn start_infinite_fetch(&self) {
        self.infinite_fetching.set(true);
        let (last_vid, source, existing) = {
            let q = self.queue.borrow();
            (
                q.tracks().last().map(|t| t.video_id.0.clone()),
                q.source_id().map(str::to_owned),
                q.tracks().iter().map(|t| t.video_id.0.clone()).collect::<std::collections::HashSet<_>>(),
            )
        };
        // Queue-identity stamps with a colon are not playlist ids.
        let playlist_id = source.filter(|s| !s.contains(':'));
        let current_vid = Some(self.state.video_id()).filter(|v| !v.is_empty());
        let api = self.net.client().api();
        let handle = self.net.spawn(async move {
            let mut fresh = fetch_new_radio_tracks(
                &api,
                last_vid.as_deref(),
                playlist_id.as_deref(),
                &existing,
            )
            .await;
            if fresh.is_empty() {
                if let Some(cv) = current_vid.filter(|c| Some(c) != last_vid.as_ref()) {
                    fresh = fetch_new_radio_tracks(&api, Some(&cv), None, &existing).await;
                }
            }
            fresh
        });
        let weak = self.me.clone();
        glib::spawn_future_local(async move {
            let fresh = handle.await.unwrap_or_default();
            let Some(player) = weak.upgrade() else { return };
            player.infinite_fetching.set(false);
            if !fresh.is_empty() {
                player.extend_queue(fresh);
            }
        });
    }

    /// Port of _force_radio_extend: the queue ran dry on a radio. Seed from
    /// the playing track and accept repeats over silence.
    fn force_radio_extend(&self) {
        if self.infinite_fetching.get() {
            return;
        }
        self.infinite_fetching.set(true);
        let (last_vid, existing) = {
            let q = self.queue.borrow();
            (
                q.tracks().last().map(|t| t.video_id.0.clone()),
                q.tracks().iter().map(|t| t.video_id.0.clone()).collect::<std::collections::HashSet<_>>(),
            )
        };
        let seed = Some(self.state.video_id())
            .filter(|v| !v.is_empty())
            .or(last_vid);
        let Some(seed) = seed else {
            self.infinite_fetching.set(false);
            self.queue.borrow_mut().clear_current();
            self.apply(Step::Stop);
            return;
        };
        let api = self.net.client().api();
        let seed_c = seed.clone();
        let handle = self.net.spawn(async move {
            let all: Vec<Track> = crate::net::playlists::radio_tracks(&api, Some(&seed_c), None)
                .await
                .map(|w| w.tracks.into_iter().map(|t| t.track).collect())
                .unwrap_or_default();
            let mut fresh: Vec<Track> = all
                .iter()
                .filter(|t| !t.video_id.0.is_empty() && !existing.contains(&t.video_id.0))
                .cloned()
                .collect();
            if fresh.is_empty() {
                fresh = all
                    .into_iter()
                    .filter(|t| !t.video_id.0.is_empty() && t.video_id.0 != seed_c)
                    .collect();
            }
            fresh
        });
        let weak = self.me.clone();
        glib::spawn_future_local(async move {
            let fresh = handle.await.unwrap_or_default();
            let Some(player) = weak.upgrade() else { return };
            player.infinite_fetching.set(false);
            if fresh.is_empty() {
                player.queue.borrow_mut().clear_current();
                player.apply(Step::Stop);
                return;
            }
            let start = player.queue.borrow().len();
            player.extend_queue(fresh);
            let step = player.queue.borrow_mut().jump(start);
            player.apply(step);
        });
    }
}

/// Radio tracks for a seed minus the ids already queued.
async fn fetch_new_radio_tracks(
    api: &ytmusicapi::YTMusicClient,
    video_id: Option<&str>,
    playlist_id: Option<&str>,
    existing: &std::collections::HashSet<String>,
) -> Vec<Track> {
    match crate::net::playlists::radio_tracks(api, video_id, playlist_id).await {
        Ok(watch) => watch
            .tracks
            .into_iter()
            .map(|t| t.track)
            .filter(|t| !t.video_id.0.is_empty() && !existing.contains(&t.video_id.0))
            .collect(),
        Err(err) => {
            tracing::warn!(%err, "radio extension failed");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seek_past_the_mark_is_not_thirty_seconds_heard() {
        let mut listened = Listened::default();
        for tick in 0..50 {
            listened.tick("a", f64::from(tick) * 0.1, true);
        }
        let heard = listened.tick("a", 95.0, true);
        assert!((heard - 4.9).abs() < 1e-6, "five seconds heard, the jump adds none: {heard}");
        // Playing on from there counts again.
        assert!((listened.tick("a", 95.5, true) - 5.4).abs() < 1e-6);
    }

    #[test]
    fn paused_ticks_and_a_seek_back_add_nothing() {
        assert_eq!(listen_threshold(20.0), 10.0);
        assert_eq!(listen_threshold(240.0), 30.0);
        assert_eq!(listen_threshold(0.0), 30.0);
        let mut listened = Listened::default();
        listened.tick("a", 10.0, true);
        listened.tick("a", 11.0, true);
        assert_eq!(listened.tick("a", 11.5, false), 1.0);
        assert_eq!(listened.tick("a", 3.0, true), 1.0);
        assert_eq!(listened.tick("a", 4.0, true), 2.0);
    }

    #[test]
    fn another_track_starts_from_nothing_and_a_twin_carries_on() {
        let mut listened = Listened::default();
        listened.tick("a", 0.0, true);
        listened.tick("a", 1.5, true);
        assert_eq!(listened.tick("b", 40.0, true), 0.0);
        listened.tick("b", 41.0, true);
        listened.rename("b", "c");
        // The twin restarts its own position, which is not a step back in the listen.
        assert_eq!(listened.tick("c", 0.2, true), 1.0);
        assert_eq!(listened.tick("c", 1.2, true), 2.0);
    }
}
