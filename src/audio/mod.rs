//! Audio engine: one dedicated thread that owns the playbin pipeline.
//!
//! The thread runs its own GLib main context. The GStreamer bus watch, the
//! 100 ms position ticker and the command receiver all live on that context,
//! so blocking calls such as `set_state(Null)` stall this loop and never the
//! GTK loop. Two callbacks run on GStreamer streaming threads (about-to-finish
//! and source-setup); they touch only `Arc<Mutex<_>>` slots and stay short.
//!
//! Commands flow in over an unbounded channel. Events flow out over two
//! channels: `control` (unbounded, lossless) and `telemetry` (bounded,
//! newest-wins). Every event is stamped with the load generation it belongs
//! to so the controller can drop anything stale.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use async_channel::{Receiver, Sender};
use gst::prelude::*;
use gst_audio::prelude::*;

use crate::model::{HttpAuth, PlaybackStatus};

const TELEMETRY_CAPACITY: usize = 64;
const POSITION_TICK: Duration = Duration::from_millis(100);
const SPECTRUM_BANDS: u32 = 128;
const SPECTRUM_THRESHOLD_DB: i32 = -80;
/// How long a playing position may stand still before the network counts as behind.
const STALL_AFTER: Duration = Duration::from_millis(400);
/// How long a stalled stream holds to let audio arrive.
const REFILL_WAIT: Duration = Duration::from_secs(3);
/// How long after a start or a seek a standing position means nothing.
const STALL_SETTLE: Duration = Duration::from_secs(2);
const SPECTRUM_INTERVAL_NS: u64 = 33_000_000;

#[derive(Debug)]
pub enum AudioCommand {
    /// Tear down the current stream and start `uri`. `auth` rides along for the HTTP source.
    Load { uri: String, generation: u64, auth: Option<HttpAuth> },
    /// Pre-set the next URI for gapless playback under a fresh generation.
    ArmNext { uri: String, generation: u64, auth: Option<HttpAuth> },
    /// Forget any armed URI. Sent on every queue mutation.
    DisarmNext,
    Play,
    Pause,
    Stop,
    Seek { seconds: f64 },
    /// Report what the pipeline is doing, for the Stream Info panel. The
    /// answer goes back on `reply` because only this thread may ask playbin.
    Describe { reply: async_channel::Sender<String> },
    SetVolume(f64),
    SetMute(bool),
    /// What the song in the speakers is multiplied by, from its measured loudness.
    SetGain(f64),
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    StateChanged { generation: u64, status: PlaybackStatus },
    /// The pipeline switched to an armed URI. `generation` is the armed one.
    StreamStarted { generation: u64 },
    /// Preroll finished; duration is now queryable.
    Prerolled { generation: u64 },
    EndOfStream { generation: u64 },
    Error { generation: u64, message: String, debug: Option<String> },
    /// External or internal volume change, in cubic (user-facing) scale.
    VolumeChanged { volume: f64, muted: bool },
}

#[derive(Debug, Clone)]
pub enum AudioTelemetry {
    Position { generation: u64, position: f64, duration: Option<f64> },
    /// `stream_time` is the position the frame belongs to, in ns, or -1 when the element did not tag it.
    Spectrum { generation: u64, stream_time: i64, bands: Vec<f32> },
}

/// Receivers handed to the controller exactly once.
pub struct AudioEvents {
    pub control: Receiver<AudioEvent>,
    pub telemetry: Receiver<AudioTelemetry>,
}

/// Cheap handle held by the controller on the GTK thread.
pub struct AudioHandle {
    cmd: Sender<AudioCommand>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl AudioHandle {
    pub fn send(&self, cmd: AudioCommand) {
        if self.cmd.send_blocking(cmd).is_err() {
            tracing::warn!("audio thread is gone; command dropped");
        }
    }

    /// Ask the thread to stop and wait for it.
    pub fn shutdown(&self) {
        self.send(AudioCommand::Shutdown);
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

/// Spawn the audio thread. Call after `gst::init()`.
pub fn spawn() -> anyhow::Result<(AudioHandle, AudioEvents)> {
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<AudioCommand>();
    let (control_tx, control_rx) = async_channel::unbounded::<AudioEvent>();
    let (telemetry_tx, telemetry_rx) = async_channel::bounded::<AudioTelemetry>(TELEMETRY_CAPACITY);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<()>>();

    let thread = std::thread::Builder::new()
        .name("mixtapes-audio".into())
        .spawn(move || run_loop(cmd_rx, control_tx, telemetry_tx, ready_tx))?;

    ready_rx.recv().unwrap_or_else(|_| Err(anyhow::anyhow!("audio thread died during setup")))?;

    Ok((
        AudioHandle { cmd: cmd_tx, thread: Mutex::new(Some(thread)) },
        AudioEvents { control: control_rx, telemetry: telemetry_rx },
    ))
}

/// State shared with GStreamer streaming-thread callbacks.
struct Shared {
    generation: AtomicU64,
    armed_next: Mutex<Option<(String, u64)>>,
    pending_gapless: Mutex<Option<u64>>,
    http_auth: Mutex<Option<HttpAuth>>,
    /// The playing URI is a live HLS stream. Its about-to-finish fires per fragment and means nothing.
    live: std::sync::atomic::AtomicBool,
    /// Set from a load until `restore_levels` has run. The new sink reports
    /// its own defaults first, and passing those on flicked the slider to full.
    levels_settling: std::sync::atomic::AtomicBool,
}

/// A live HLS playlist, by its address. The queue's track may not know it is live.
pub fn is_live_uri(uri: &str) -> bool {
    uri.contains("/manifest/hls_") || uri.split('?').next().is_some_and(|path| path.ends_with(".m3u8"))
}

struct Engine {
    playbin: gst::Element,
    /// Turns a loud song down. Separate from the listener's volume, which playbin holds.
    normalizer: Option<gst::Element>,
    /// The sink playbin plays into, held so its remembered device can be cleared.
    audio_sink: Option<gst::Element>,
    shared: Arc<Shared>,
    control: Sender<AudioEvent>,
    telemetry: Sender<AudioTelemetry>,
    loading: Cell<bool>,
    /// The last position seen moving, and when: a position that stands still while
    /// playing means the network fell behind.
    moved: Cell<Option<(gst::ClockTime, Instant)>>,
    /// While set, the pipeline sits in Paused to let the network catch up, until then.
    refill_until: Cell<Option<Instant>>,
    /// Starting and seeking stand still for a moment by nature.
    settles_at: Cell<Instant>,
    last_status: Cell<PlaybackStatus>,
    main_loop: glib::MainLoop,
    /// The last mute and volume asked for. Every load builds a new sink, and
    /// a new wasapi2sink opens unmuted and carries that into the Windows
    /// mixer, so these are applied again once the new stream is ready.
    wanted_mute: Cell<Option<bool>>,
    wanted_volume: Cell<Option<f64>>,
}

fn run_loop(
    cmd_rx: Receiver<AudioCommand>,
    control: Sender<AudioEvent>,
    telemetry: Sender<AudioTelemetry>,
    ready: std::sync::mpsc::Sender<anyhow::Result<()>>,
) {
    let ctx = glib::MainContext::new();
    let main_loop = glib::MainLoop::new(Some(&ctx), false);

    let setup = ctx.with_thread_default(|| -> anyhow::Result<(Rc<Engine>, gst::bus::BusWatchGuard)> {
        let engine = Rc::new(Engine::build(control, telemetry, main_loop.clone())?);

        let bus = engine.playbin.bus().expect("playbin has a bus");
        let watch = {
            let engine = engine.clone();
            bus.add_watch_local(move |_, msg| {
                engine.on_message(msg);
                glib::ControlFlow::Continue
            })?
        };

        // timeout_add_local targets the global default context, which is the GTK
        // thread. Build the source by hand and attach it to this thread's context.
        {
            let engine = glib::thread_guard::ThreadGuard::new(engine.clone());
            let ticker = glib::timeout_source_new(POSITION_TICK, Some("mixtapes-position-tick"), glib::Priority::DEFAULT, move || {
                engine.get_ref().tick();
                glib::ControlFlow::Continue
            });
            ticker.attach(Some(&ctx));
        }

        {
            let engine = engine.clone();
            ctx.spawn_local(async move {
                while let Ok(cmd) = cmd_rx.recv().await {
                    if engine.handle(cmd).is_break() {
                        break;
                    }
                }
                engine.main_loop.quit();
            });
        }

        Ok((engine, watch))
    });

    let (engine, _watch) = match setup {
        Ok(Ok(pair)) => {
            let _ = ready.send(Ok(()));
            pair
        }
        Ok(Err(err)) => {
            let _ = ready.send(Err(err));
            return;
        }
        Err(err) => {
            let _ = ready.send(Err(anyhow::anyhow!("could not acquire audio main context: {err}")));
            return;
        }
    };

    engine.emit(AudioEvent::VolumeChanged { volume: cubic_volume(&engine.playbin), muted: engine.playbin.property::<bool>("mute") });
    main_loop.run();
    let _ = engine.playbin.set_state(gst::State::Null);
    tracing::info!("audio thread exited");
}

/// Tell the decoder to expose picture and video streams as they are.
///
/// A downloaded song carries its cover as an attached picture, which decodebin
/// treats as a second stream and finds a decoder for. With NVIDIA's plugin
/// installed the top-ranked JPEG decoder is `nvjpegdec`, and loading it runs
/// `cuInit` and creates a CUDA context: 1120 samples per capture in sysprof.
/// On battery the GPU is asleep, so every track change woke it and stalled
/// for several hundred milliseconds. The video flag is off and nothing shows
/// that stream, so no decoder is plugged for it at all.
fn leave_pictures_undecoded(playbin: &gst::Element) {
    playbin.connect("element-setup", false, |values| {
        let element = values[1].get::<gst::Element>().ok()?;
        if element.factory().is_none_or(|f| f.name() != "uridecodebin") {
            return None;
        }
        element.connect("autoplug-select", false, |values| {
            let factory = values[3].get::<gst::ElementFactory>().ok()?;
            let result = glib::EnumClass::with_type(glib::Type::from_name("GstAutoplugSelectResult")?)?;
            result.to_value_by_nick(if decodes_pictures(factory.metadata(gst::ELEMENT_METADATA_KLASS).unwrap_or_default()) { "expose" } else { "try" })
        });
        None
    });
}

/// True for a decoder of video or still images, going by its factory class.
fn decodes_pictures(klass: &str) -> bool {
    klass.contains("Decoder") && (klass.contains("Video") || klass.contains("Image"))
}

/// Fragmented m4a, the only format upload-locker tracks come in, cannot seek
/// while qtdemux is fed in push mode ("ignoring seek in push mode"). With the
/// download flag queue2 keeps the stream in a temp file and the demuxer pulls
/// from it, which makes every position reachable. Opus in WebM seeks fine
/// without it, so those streams stay off the disk.
fn set_download_buffering(playbin: &gst::Element, uri: &str) {
    let wanted = uri.starts_with("http") && uri.contains("mime=audio%2Fmp4");
    let flags = playbin.property_value("flags");
    let Some(class) = glib::FlagsClass::with_type(flags.type_()) else { return };
    let Some(builder) = class.builder_with_value(flags) else { return };
    let builder = if wanted { builder.set_by_nick("download") } else { builder.unset_by_nick("download") };
    if let Some(value) = builder.build() {
        playbin.set_property_from_value("flags", &value);
    }
}

/// Chain the elements that exist. Playbin takes one filter, so two go in a bin.
fn audio_filter(spectrum: Option<&gst::Element>, normalizer: Option<&gst::Element>) -> anyhow::Result<Option<gst::Element>> {
    let (first, second) = match (spectrum, normalizer) {
        (Some(first), Some(second)) => (first, second),
        (one, other) => return Ok(one.or(other).cloned()),
    };
    let bin = gst::Bin::new();
    bin.add_many([first, second])?;
    first.link(second)?;
    let sink = gst::GhostPad::builder_with_target(&first.static_pad("sink").context("no sink pad")?)?.name("sink").build();
    let src = gst::GhostPad::builder_with_target(&second.static_pad("src").context("no src pad")?)?.name("src").build();
    bin.add_pad(&sink)?;
    bin.add_pad(&src)?;
    Ok(Some(bin.upcast()))
}

impl Engine {
    fn build(control: Sender<AudioEvent>, telemetry: Sender<AudioTelemetry>, main_loop: glib::MainLoop) -> anyhow::Result<Self> {
        let playbin = gst::ElementFactory::make("playbin").name("player").build()?;

        // Audio only: clear the video flag so no window ever pops up.
        let flags = playbin.property_value("flags");
        if let Some(class) = glib::FlagsClass::with_type(flags.type_()) {
            if let Some(value) = class.builder_with_value(flags).and_then(|b| b.unset_by_nick("video").unset_by_nick("text").build()) {
                playbin.set_property_from_value("flags", &value);
            }
        }

        // Passthrough spectrum analyzer feeding the visualizer. It sits in front of
        // the normalizer so the bars do not shrink on a song that is turned down.
        let spectrum = match gst::ElementFactory::make("spectrum")
            .name("visualizer-spectrum")
            .property("post-messages", true)
            .property("message-magnitude", true)
            .property("message-phase", false)
            .property("interval", SPECTRUM_INTERVAL_NS)
            .property("bands", SPECTRUM_BANDS)
            .property("threshold", SPECTRUM_THRESHOLD_DB)
            .property("multi-channel", false)
            .build()
        {
            Ok(spectrum) => Some(spectrum),
            Err(err) => {
                tracing::warn!(%err, "spectrum element unavailable; visualizer stays inert");
                None
            }
        };
        let normalizer = gst::ElementFactory::make("volume").name("normalizer").build().inspect_err(|err| tracing::warn!(%err, "volume element unavailable; songs play as they are")).ok();
        match audio_filter(spectrum.as_ref(), normalizer.as_ref()) {
            Ok(Some(filter)) => playbin.set_property("audio-filter", &filter),
            Ok(None) => {}
            Err(err) => tracing::warn!(%err, "audio filter not built"),
        }

        // Our own sink, so `clear_remembered_device` has something to reach.
        // What playbin would have built on its own is this same element.
        // A demo run can play into nothing, at the real pace, for measuring with the speakers off.
        let silent = std::env::var("MIXTAPES_DEMO_SILENT").ok().as_deref() == Some("1");
        let sink = if silent { gst::ElementFactory::make("fakesink").name("audio-sink").property("sync", true).build() } else { gst::ElementFactory::make("autoaudiosink").name("audio-sink").build() };
        let audio_sink = match sink {
            Ok(sink) => {
                playbin.set_property("audio-sink", &sink);
                Some(sink)
            }
            Err(err) => {
                tracing::warn!(%err, "no autoaudiosink; playbin picks its own and the output device cannot be reset");
                None
            }
        };

        let shared = Arc::new(Shared {
            generation: AtomicU64::new(0),
            armed_next: Mutex::new(None),
            pending_gapless: Mutex::new(None),
            http_auth: Mutex::new(None),
            live: std::sync::atomic::AtomicBool::new(false),
            levels_settling: std::sync::atomic::AtomicBool::new(false),
        });

        // Streaming thread: push cookies and UA onto every HTTP request the source makes.
        {
            let shared = shared.clone();
            playbin.connect("source-setup", false, move |values| {
                if let Ok(source) = values[1].get::<gst::Element>() {
                    apply_http_auth(&source, shared.http_auth.lock().unwrap().as_ref());
                    request_range_from_start(&source);
                }
                None
            });
        }

        leave_pictures_undecoded(&playbin);

        // Streaming thread: hand playbin the armed URI so the switch is gapless.
        {
            let shared = shared.clone();
            playbin.connect("about-to-finish", false, move |values| {
                let Ok(playbin) = values[0].get::<gst::Element>() else { return None };
                if shared.live.load(Ordering::Acquire) {
                    return None;
                }
                let armed = shared.armed_next.lock().unwrap().take();
                if let Some((uri, generation)) = armed {
                    // The pipeline plays the tail of the current stream for about
                    // a second after this fires. Reporting Loading here froze the
                    // slider and stopped the visualizer for that whole stretch,
                    // with audio still running. The switch reports itself through
                    // StreamStart instead.
                    set_download_buffering(&playbin, &uri);
                    playbin.set_property("uri", &uri);
                    *shared.pending_gapless.lock().unwrap() = Some(generation);
                    tracing::debug!(generation, "gapless uri handed to playbin");
                }
                None
            });
        }

        // Volume changes from the system mixer arrive here on arbitrary threads.
        {
            let control = control.clone();
            let shared = shared.clone();
            let notify = move |obj: &gst::Element, _: &glib::ParamSpec| {
                if shared.levels_settling.load(Ordering::Acquire) {
                    return;
                }
                let _ = control.send_blocking(AudioEvent::VolumeChanged { volume: cubic_volume(obj), muted: obj.property::<bool>("mute") });
            };
            playbin.connect_notify(Some("volume"), notify.clone());
            playbin.connect_notify(Some("mute"), notify);
        }

        Ok(Self {
            playbin,
            normalizer,
            audio_sink,
            shared,
            control,
            telemetry,
            loading: Cell::new(false),
            moved: Cell::new(None),
            refill_until: Cell::new(None),
            settles_at: Cell::new(Instant::now()),
            last_status: Cell::new(PlaybackStatus::Stopped),
            main_loop,
            wanted_mute: Cell::new(None),
            wanted_volume: Cell::new(None),
        })
    }

    /// Put back the mute and volume the listener chose, where the sink a load
    /// just built came up with its own. Only a difference is written, so a
    /// sink that kept them sees nothing.
    fn restore_levels(&self) {
        if let Some(muted) = self.wanted_mute.get() {
            if self.playbin.property::<bool>("mute") != muted {
                tracing::debug!(muted, "new sink came up with another mute, restoring");
                self.playbin.set_property("mute", muted);
            }
        }
        if let (Some(volume), Some(sv)) = (self.wanted_volume.get(), self.playbin.dynamic_cast_ref::<gst_audio::StreamVolume>()) {
            if (sv.volume(gst_audio::StreamVolumeFormat::Cubic) - volume).abs() > 1e-3 {
                tracing::debug!(volume, "new sink came up with another volume, restoring");
                sv.set_volume(gst_audio::StreamVolumeFormat::Cubic, volume);
            }
        }
        self.release_levels();
    }

    /// End the hold a load put on volume reports, and send the level that
    /// stands now, so the slider moves once, to the right place.
    fn release_levels(&self) {
        if self.shared.levels_settling.swap(false, Ordering::AcqRel) {
            self.emit(AudioEvent::VolumeChanged { volume: cubic_volume(&self.playbin), muted: self.playbin.property::<bool>("mute") });
        }
    }

    fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    fn emit(&self, event: AudioEvent) {
        let _ = self.control.send_blocking(event);
    }

    fn set_status(&self, status: PlaybackStatus) {
        if self.last_status.replace(status) != status {
            self.emit(AudioEvent::StateChanged { generation: self.generation(), status });
        }
    }

    /// Live pipeline state, queried at call time.
    ///
    /// The seeking query is the telling one: when its end is below the
    /// position, or the source cannot do byte ranges, that is why a seek is
    /// refused even with seekable true.
    fn describe(&self) -> String {
        let mut lines = Vec::new();
        let (_, state, _) = self.playbin.state(gst::ClockTime::ZERO);
        lines.push(format!("State:      {state:?}"));
        let source: Option<gst::Element> = self.playbin.property("source");
        let factory = source.and_then(|s| s.factory().map(|f| f.name().to_string()));
        lines.push(format!("Src elem:   {}", factory.unwrap_or_else(|| "unknown".to_owned())));
        let position = self.playbin.query_position::<gst::ClockTime>();
        let duration = self.playbin.query_duration::<gst::ClockTime>();
        lines.push(format!("Position:   {}", clock(position)));
        lines.push(format!("Duration:   {}", clock(duration)));
        let mut seeking = gst::query::Seeking::new(gst::Format::Time);
        if self.playbin.query(&mut seeking) {
            let (seekable, start, end) = seeking.result();
            lines.push(format!("Seekable:   {seekable}"));
            let span = |value: gst::GenericFormattedValue| match value {
                gst::GenericFormattedValue::Time(t) => clock(t),
                _ => "unknown".to_owned(),
            };
            lines.push(format!("Seek range: {} to {}", span(start), span(end)));
        } else {
            lines.push("Seekable:   query failed".to_owned());
        }
        lines.join("\n")
    }

    /// Forget which output device the sink last played to, so the next stream
    /// asks for the default again.
    ///
    /// `pulsesink` fills its own `device` property in with the sink it landed
    /// on, and from then on connects there explicitly. PipeWire never moves a
    /// stream that names its device, so plugging in headphones moved every
    /// other app across and left this one on the speakers until it was
    /// restarted. A stream that asks for the default is moved with the rest.
    fn clear_remembered_device(&self) {
        if let Some(sink) = &self.audio_sink {
            clear_device(sink);
        }
    }

    fn handle(&self, cmd: AudioCommand) -> glib::ControlFlow {
        match cmd {
            AudioCommand::Load { uri, generation, auth } => {
                tracing::debug!(generation, "audio: load");
                self.shared.generation.store(generation, Ordering::Release);
                *self.shared.armed_next.lock().unwrap() = None;
                *self.shared.pending_gapless.lock().unwrap() = None;
                *self.shared.http_auth.lock().unwrap() = auth;
                self.shared.live.store(is_live_uri(&uri), Ordering::Release);
                self.loading.set(true);
                self.reset_stall();
                self.last_status.set(PlaybackStatus::Loading);
                self.emit(AudioEvent::StateChanged { generation, status: PlaybackStatus::Loading });
                self.shared.levels_settling.store(true, Ordering::Release);
                // Null flushes the bus, so no message from the old stream survives this point.
                let _ = self.playbin.set_state(gst::State::Null);
                self.clear_remembered_device();
                set_download_buffering(&self.playbin, &uri);
                self.playbin.set_property("uri", &uri);
                if let Err(err) = self.playbin.set_state(gst::State::Playing) {
                    self.release_levels();
                    self.loading.set(false);
                    self.emit(AudioEvent::Error { generation, message: format!("could not start playback: {err}"), debug: None });
                    self.set_status(PlaybackStatus::Stopped);
                }
            }
            AudioCommand::ArmNext { uri, generation, auth } => {
                if !self.shared.live.load(Ordering::Acquire) && !is_live_uri(&uri) {
                    // A downloaded file loads with no session, and the stream armed after it still needs one: googlevideo answers some URLs with 403 without the user agent.
                    if auth.is_some() {
                        *self.shared.http_auth.lock().unwrap() = auth;
                    }
                    *self.shared.armed_next.lock().unwrap() = Some((uri, generation));
                }
            }
            AudioCommand::DisarmNext => {
                *self.shared.armed_next.lock().unwrap() = None;
            }
            AudioCommand::Play => {
                self.reset_stall();
                let _ = self.playbin.set_state(gst::State::Playing);
            }
            AudioCommand::Pause => {
                self.reset_stall();
                let _ = self.playbin.set_state(gst::State::Paused);
            }
            AudioCommand::Stop => {
                tracing::debug!(generation = self.generation(), "audio: stop");
                self.reset_stall();
                *self.shared.armed_next.lock().unwrap() = None;
                *self.shared.pending_gapless.lock().unwrap() = None;
                self.loading.set(false);
                let _ = self.playbin.set_state(gst::State::Null);
                self.release_levels();
                self.set_status(PlaybackStatus::Stopped);
            }
            AudioCommand::Seek { seconds } => {
                self.reset_stall();
                let target = gst::ClockTime::from_seconds_f64(seconds.max(0.0));
                // Accurate first, like Player.seek. A key-unit seek lands on the
                // previous keyframe or cluster, which is the jump back the user sees.
                if self.playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, target).is_err() {
                    if let Err(err) = self.playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, target) {
                        tracing::warn!(%err, seconds, "seek rejected by pipeline");
                    }
                }
            }
            AudioCommand::Describe { reply } => {
                let _ = reply.send_blocking(self.describe());
            }
            AudioCommand::SetGain(gain) => {
                tracing::debug!(gain, "audio: normalizer");
                if let Some(normalizer) = &self.normalizer {
                    normalizer.set_property("volume", gain);
                }
            }
            AudioCommand::SetVolume(v) => {
                let v = v.clamp(0.0, 1.0);
                self.wanted_volume.set(Some(v));
                if let Some(sv) = self.playbin.dynamic_cast_ref::<gst_audio::StreamVolume>() {
                    sv.set_volume(gst_audio::StreamVolumeFormat::Cubic, v);
                }
            }
            AudioCommand::SetMute(m) => {
                self.wanted_mute.set(Some(m));
                self.playbin.set_property("mute", m);
            }
            AudioCommand::Shutdown => return glib::ControlFlow::Break,
        }
        glib::ControlFlow::Continue
    }

    /// Forget any stall: the listener or a new song took over.
    fn reset_stall(&self) {
        self.moved.set(None);
        self.refill_until.set(None);
        self.settles_at.set(Instant::now() + STALL_SETTLE);
    }

    /// A slow connection plays in crumbs when it just runs. Once the position stands still,
    /// hold playback for a few seconds so a stretch has arrived before it goes on.
    fn watch_for_stall(&self, state: gst::State, position: gst::ClockTime) {
        let now = Instant::now();
        if let Some(until) = self.refill_until.get() {
            if now >= until {
                tracing::debug!("audio: resuming after the wait");
                self.reset_stall();
                let _ = self.playbin.set_state(gst::State::Playing);
            }
            return;
        }
        if state != gst::State::Playing || self.loading.get() || now < self.settles_at.get() || self.shared.live.load(Ordering::Acquire) {
            self.moved.set(None);
            return;
        }
        match self.moved.get() {
            Some((last, _)) if last != position => self.moved.set(Some((position, now))),
            Some((_, since)) if now.duration_since(since) >= STALL_AFTER => {
                tracing::debug!(position = %position, "audio: stalled, waiting for the network");
                self.refill_until.set(Some(now + REFILL_WAIT));
                self.moved.set(None);
                let _ = self.playbin.set_state(gst::State::Paused);
                self.set_status(PlaybackStatus::Loading);
            }
            Some(_) => {}
            None => self.moved.set(Some((position, now))),
        }
    }

    fn on_message(&self, msg: &gst::Message) {
        use gst::MessageView;
        let from_playbin = msg.src().map(|s| s == self.playbin.upcast_ref::<gst::Object>()).unwrap_or(false);
        match msg.view() {
            MessageView::StreamStart(_) => {
                let pending = self.shared.pending_gapless.lock().unwrap().take();
                if let Some(generation) = pending {
                    self.shared.generation.store(generation, Ordering::Release);
                    self.loading.set(false);
                    self.last_status.set(PlaybackStatus::Playing);
                    self.emit(AudioEvent::StreamStarted { generation });
                    self.emit(AudioEvent::StateChanged { generation, status: PlaybackStatus::Playing });
                }
            }
            MessageView::AsyncDone(_) => {
                self.restore_levels();
                self.emit(AudioEvent::Prerolled { generation: self.generation() });
            }
            MessageView::Eos(_) => {
                if self.loading.get() {
                    tracing::debug!("EOS during load ignored");
                    return;
                }
                self.emit(AudioEvent::EndOfStream { generation: self.generation() });
            }
            MessageView::Error(err) => {
                let generation = self.generation();
                let message = err.error().to_string();
                let debug = err.debug().map(|d| d.to_string());
                tracing::warn!(generation, %message, "pipeline error");
                self.release_levels();
                self.loading.set(false);
                let _ = self.playbin.set_state(gst::State::Null);
                self.emit(AudioEvent::Error { generation, message, debug });
                self.set_status(PlaybackStatus::Stopped);
            }
            MessageView::StateChanged(s) if from_playbin => match s.current() {
                gst::State::Playing => {
                    self.restore_levels();
                    self.loading.set(false);
                    self.set_status(PlaybackStatus::Playing);
                }
                // Preroll passes through Paused; only report it once loading is over.
                gst::State::Paused if !self.loading.get() && self.refill_until.get().is_none() => self.set_status(PlaybackStatus::Paused),
                gst::State::Null | gst::State::Ready if !self.loading.get() => self.set_status(PlaybackStatus::Stopped),
                _ => {}
            },
            MessageView::Element(e) => {
                if let Some(s) = e.structure().filter(|s| s.name().as_str() == "spectrum") {
                    if let Ok(list) = s.get::<gst::List>("magnitude") {
                        let bands: Vec<f32> = list.iter().filter_map(|v| v.get::<f32>().ok()).collect();
                        let stream_time = s.get::<gst::ClockTime>("stream-time").ok().map(|t| t.nseconds() as i64).unwrap_or(-1);
                        let _ = self.telemetry.force_send(AudioTelemetry::Spectrum { generation: self.generation(), stream_time, bands });
                    }
                }
            }
            _ => {}
        }
    }

    /// 100 ms ticker: publish position and duration while a stream is up.
    fn tick(&self) {
        if self.loading.get() {
            return;
        }
        let (_, state, _) = self.playbin.state(gst::ClockTime::ZERO);
        if !matches!(state, gst::State::Playing | gst::State::Paused) {
            return;
        }
        let Some(position) = self.playbin.query_position::<gst::ClockTime>() else { return };
        self.watch_for_stall(state, position);
        // Some upload streams report a zero duration; treat that as unknown.
        let duration = self.playbin.query_duration::<gst::ClockTime>().filter(|d| !d.is_zero()).map(|d| d.seconds_f64());
        let _ = self.telemetry.force_send(AudioTelemetry::Position { generation: self.generation(), position: position.seconds_f64(), duration });
    }
}

/// Reset every string `device` property under `sink`, so the next stream asks
/// for the default output rather than the one it last used.
///
/// Only string properties: an integer `device` on some sinks names a card,
/// which is not ours to reset.
fn clear_device(sink: &gst::Element) {
    let Some(bin) = sink.dynamic_cast_ref::<gst::Bin>() else { return };
    let mut iter = bin.iterate_recurse();
    while let Ok(Some(element)) = iter.next() {
        let Some(spec) = element.find_property("device") else { continue };
        if spec.value_type() != glib::Type::STRING || !spec.flags().contains(glib::ParamFlags::WRITABLE) {
            continue;
        }
        if let Some(device) = element.property::<Option<String>>("device") {
            tracing::debug!(element = %element.name(), device, "clearing the sink's remembered device");
            element.set_property("device", None::<String>);
        }
    }
}

fn cubic_volume(playbin: &gst::Element) -> f64 {
    playbin
        .dynamic_cast_ref::<gst_audio::StreamVolume>()
        .map(|sv| sv.volume(gst_audio::StreamVolumeFormat::Cubic))
        .unwrap_or_else(|| playbin.property::<f64>("volume"))
}

/// Only HTTP sources carry these properties; filesrc has none of them.
fn apply_http_auth(source: &gst::Element, auth: Option<&HttpAuth>) {
    let Some(auth) = auth else { return };
    let factory = source.factory().map(|f| f.name().to_string()).unwrap_or_default();
    if !matches!(factory.as_str(), "souphttpsrc" | "curlhttpsrc" | "reqwesthttpsrc") {
        return;
    }
    if source.find_property("user-agent").is_some() {
        source.set_property("user-agent", &auth.user_agent);
    }
    if source.find_property("extra-headers").is_some() {
        let mut headers = gst::Structure::builder("extra-headers").field("Cookie", auth.cookie.as_str());
        if let Some(authorization) = &auth.authorization {
            headers = headers.field("Authorization", authorization.as_str());
        }
        source.set_property("extra-headers", headers.build());
    }
}

/// googlevideo throttles a request without a Range header to about the
/// stream's own bitrate, often below it, while `Range: bytes=0-` comes back
/// at full speed (#193). souphttpsrc leaves the header off at offset 0 unless
/// a stop is set, so queue a byte seek with an open-ended stop before the
/// source starts. Later seeks from the demuxer replace it as usual. The
/// patched reqwesthttpsrc on Android always sends one.
fn request_range_from_start(source: &gst::Element) {
    if source.factory().is_none_or(|f| f.name() != "souphttpsrc") {
        return;
    }
    let location = source.property::<Option<String>>("location").unwrap_or_default();
    if !is_throttled_without_range(&location) {
        return;
    }
    let seek = gst::event::Seek::new(1.0, gst::SeekFlags::empty(), gst::SeekType::Set, gst::format::Bytes::ZERO, gst::SeekType::Set, gst::format::Bytes::from_u64(1 << 62));
    if !source.send_event(seek) {
        tracing::debug!("source refused the ranged first request");
    }
}

/// A googlevideo media URL. HLS playlists and segments are left alone.
fn is_throttled_without_range(uri: &str) -> bool {
    !is_live_uri(uri) && uri.split('?').next().is_some_and(|path| path.contains(".googlevideo.com/videoplayback"))
}

/// A pipeline time as minutes and seconds, or unknown.
fn clock(time: Option<gst::ClockTime>) -> String {
    match time {
        Some(t) => {
            let seconds = t.seconds_f64();
            format!("{}:{:02} ({seconds:.1}s)", seconds as u64 / 60, seconds as u64 % 60)
        }
        None => "unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink that has played once carries the device it landed on and
    /// connects there explicitly from then on, which is what kept playback on
    /// the speakers after headphones were plugged in.
    #[test]
    fn only_googlevideo_media_asks_for_a_range() {
        assert!(is_throttled_without_range("https://rr4---sn-x.googlevideo.com/videoplayback?expire=1&mime=audio%2Fwebm"));
        assert!(!is_throttled_without_range("https://manifest.googlevideo.com/api/manifest/hls_playlist/id/x/index.m3u8"));
        assert!(!is_throttled_without_range("https://example.com/song.ogg?u=googlevideo.com/videoplayback"));
        assert!(!is_throttled_without_range("file:///home/me/Music/song.opus"));
    }

    #[test]
    fn only_picture_and_video_decoders_are_left_out() {
        assert!(decodes_pictures("Codec/Decoder/Video/Hardware"), "nvjpegdec and nvh264dec");
        assert!(decodes_pictures("Codec/Decoder/Image"), "jpegdec, pngdec");
        assert!(!decodes_pictures("Codec/Decoder/Audio"), "opusdec");
        assert!(!decodes_pictures("Codec/Demuxer"), "matroskademux, qtdemux");
        assert!(!decodes_pictures("Codec/Parser/Video"));
    }

    /// A downloaded song with embedded art must play without any NVIDIA or
    /// image decoder being created. Needs a file under the music folder.
    #[test]
    #[ignore]
    fn a_song_with_cover_art_plays_without_a_picture_decoder() {
        gst::init().unwrap();
        let music = glib::user_special_dir(glib::UserDirectory::Music).unwrap().join("Mixtapes");
        fn first_audio(dir: &std::path::Path) -> Option<std::path::PathBuf> {
            let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            entries.sort();
            entries.iter().find(|p| p.extension().is_some_and(|x| x == "mp3" || x == "opus" || x == "m4a")).cloned().or_else(|| entries.iter().filter(|p| p.is_dir() && !p.ends_with(".mixtapes")).find_map(|d| first_audio(d)))
        }
        // MIXTAPES_TEST_MEDIA points it at any file, such as one with a video track.
        let file = std::env::var_os("MIXTAPES_TEST_MEDIA").map(std::path::PathBuf::from).or_else(|| first_audio(&music)).expect("a downloaded song");
        println!("playing {}", file.display());

        let playbin = gst::ElementFactory::make("playbin").build().unwrap();
        let flags = playbin.property_value("flags");
        let class = glib::FlagsClass::with_type(flags.type_()).unwrap();
        playbin.set_property_from_value("flags", &class.builder_with_value(flags).unwrap().unset_by_nick("video").unset_by_nick("text").build().unwrap());
        playbin.set_property("audio-sink", gst::ElementFactory::make("fakesink").build().unwrap());
        leave_pictures_undecoded(&playbin);
        let created = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let created = created.clone();
            playbin.connect("element-setup", false, move |values| {
                if let Some(factory) = values[1].get::<gst::Element>().ok().and_then(|e| e.factory()) {
                    created.lock().unwrap().push(format!("{} [{}]", factory.name(), factory.metadata(gst::ELEMENT_METADATA_KLASS).unwrap_or_default()));
                }
                None
            });
        }
        playbin.set_property("uri", glib::filename_to_uri(&file, None).unwrap().as_str());
        playbin.set_state(gst::State::Playing).unwrap();
        let bus = playbin.bus().unwrap();
        let mut playing = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline && !playing {
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) {
                match message.view() {
                    gst::MessageView::Error(err) => panic!("pipeline error: {} {:?}", err.error(), err.debug()),
                    gst::MessageView::AsyncDone(_) => playing = true,
                    _ => {}
                }
            }
        }
        let elements = created.lock().unwrap().clone();
        playbin.set_state(gst::State::Null).unwrap();
        println!("elements: {elements:#?}");
        assert!(playing, "the song reached playing");
        assert!(!elements.iter().any(|e| decodes_pictures(e)), "no picture decoder: {elements:?}");
    }

    #[test]
    fn clearing_the_sink_forgets_the_device_it_last_used() {
        if gst::init().is_err() {
            println!("no gstreamer");
            return;
        }
        let Ok(sink) = gst::ElementFactory::make("autoaudiosink").build() else {
            println!("no autoaudiosink");
            return;
        };
        // READY is where autoaudiosink picks and builds the real sink.
        if sink.set_state(gst::State::Ready).is_err() {
            println!("no audio output available");
            let _ = sink.set_state(gst::State::Null);
            return;
        }
        let bin = sink.dynamic_cast_ref::<gst::Bin>().expect("autoaudiosink is a bin");
        let mut iter = bin.iterate_recurse();
        let mut pinned = Vec::new();
        while let Ok(Some(element)) = iter.next() {
            let Some(spec) = element.find_property("device") else { continue };
            if spec.value_type() == glib::Type::STRING && spec.flags().contains(glib::ParamFlags::WRITABLE) {
                element.set_property("device", "some-device-it-played-to");
                pinned.push(element);
            }
        }
        if pinned.is_empty() {
            println!("this sink names no device");
            let _ = sink.set_state(gst::State::Null);
            return;
        }

        clear_device(&sink);

        for element in &pinned {
            assert_eq!(element.property::<Option<String>>("device"), None, "{} still names a device", element.name());
        }
        let _ = sink.set_state(gst::State::Null);
    }

    #[test]
    fn a_live_playlist_is_told_by_its_address() {
        assert!(is_live_uri("https://manifest.googlevideo.com/api/manifest/hls_playlist/expire/1/itag/234/x/index.m3u8"));
        assert!(is_live_uri("https://example.com/live/stream.m3u8?token=1"));
        assert!(!is_live_uri("https://rr1.googlevideo.com/videoplayback?expire=1&mime=audio%2Fwebm"));
        assert!(!is_live_uri("file:///home/me/Music/song.opus"));
    }
}
