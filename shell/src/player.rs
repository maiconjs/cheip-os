//! Lettore audio/video su GStreamer (playbin). I fotogrammi video escono da
//! un appsink in RGBA e arrivano alla UI tramite la callback `on_frame`.
//! Sul Lumia non c'è decodifica hardware in mainline: meglio restare sul 480p.

#[cfg(not(feature = "native"))]
#[allow(unused_imports)]
use std::path::Path;

pub enum Event {
    None,
    Eos,
    Error(String),
}

#[cfg(feature = "native")]
pub use real::{set_media_gain, Player};
#[cfg(not(feature = "native"))]
pub fn set_media_gain(_g: f32) {}
#[cfg(not(feature = "native"))]
pub use stub::Player;

/// Demo web: niente decodifica, il tempo avanza a ogni controllo del timer (250 ms)
#[cfg(not(feature = "native"))]
mod stub {
    use super::Event;
    use std::cell::Cell;
    use std::path::Path;

    pub struct Player {
        playing: bool,
        pos: Cell<f64>,
        dur: u64,
    }

    impl Player {
        pub fn new<F>(_max_width: u32, _on_frame: F) -> Result<Self, String>
        where
            F: Fn(u32, u32, Vec<u8>) + Send + Sync + 'static,
        {
            Ok(Player { playing: false, pos: Cell::new(0.0), dur: 0 })
        }
        pub fn load(&mut self, path: &Path) -> Result<(), String> {
            #[cfg(target_arch = "wasm32")]
            let secs = crate::vfs::find(path).map(|e| e.secs).unwrap_or(0);
            #[cfg(not(target_arch = "wasm32"))]
            let secs = {
                let _ = path;
                0
            };
            self.dur = if secs > 0 { secs } else { 180 };
            self.pos.set(0.0);
            self.playing = true;
            Ok(())
        }
        pub fn load_uri(&mut self, _uri: &str) -> Result<(), String> {
            self.dur = 0;
            self.pos.set(0.0);
            self.playing = true;
            Ok(())
        }
        pub fn is_playing(&self) -> bool {
            self.playing
        }
        pub fn set_playing(&mut self, play: bool) {
            self.playing = play;
        }
        pub fn stop(&mut self) {
            self.playing = false;
            self.pos.set(0.0);
        }
        pub fn position(&self) -> u64 {
            self.pos.get() as u64
        }
        pub fn duration(&self) -> u64 {
            self.dur
        }
        pub fn seek_fraction(&self, f: f32) {
            self.pos.set(self.dur as f64 * f.clamp(0.0, 1.0) as f64);
        }
        pub fn poll(&self) -> Event {
            if self.playing {
                self.pos.set(self.pos.get() + 0.25);
            }
            if self.dur > 0 && self.pos.get() >= self.dur as f64 {
                return Event::Eos;
            }
            Event::None
        }
    }
}

#[cfg(feature = "native")]
mod real {
use super::Event;
use crate::media;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::path::Path;

pub struct Player {
    playbin: gst::Element,
    _sink: gst_app::AppSink,
    playing: bool,
}

/// Media volume of the players, against the hardware level (the system
/// sounds have their own): every player follows it at once
static GAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000); // 1.0
static PLAYBINS: std::sync::Mutex<Vec<gst::glib::WeakRef<gst::Element>>> = std::sync::Mutex::new(Vec::new());

fn gain() -> f64 {
    f32::from_bits(GAIN.load(std::sync::atomic::Ordering::Relaxed)) as f64
}

pub fn set_media_gain(g: f32) {
    GAIN.store(g.clamp(0.0, 1.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
    let mut list = PLAYBINS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|w| match w.upgrade() {
        Some(pb) => {
            pb.set_property("volume", gain());
            true
        }
        None => false,
    });
}

impl Player {
    pub fn new<F>(max_width: u32, on_frame: F) -> Result<Self, String>
    where
        F: Fn(u32, u32, Vec<u8>) + Send + Sync + 'static,
    {
        if !media::gst_ready() {
            return Err("GStreamer non disponibile".into());
        }
        let playbin = gst::ElementFactory::make("playbin").build().map_err(|e| e.to_string())?;
        let (bin, sink) = media::video_branch(None)?;
        // HW decoder (CODA): the GSP converter takes its frames as dma-buf, no
        // CPU copy (720p: 33 -> 42 fps, CPU 76% -> 17%). A software decoder
        // gives plain memory, which dma-buf import refuses: auto again
        if let (Some(conv), Some(pb)) = (bin.by_name("hwconv"), playbin.downcast_ref::<gst::Bin>()) {
            pb.connect_deep_element_added(move |_, _, el| {
                if el.factory().is_some_and(|f| f.has_type(gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO)) {
                    let v4l2 = el.factory().is_some_and(|f| f.name().starts_with("v4l2"));
                    conv.set_property_from_str("output-io-mode", if v4l2 { "dmabuf-import" } else { "auto" });
                }
            });
        }
        // Il limite di larghezza lo mette videoscale tramite le caps dell'appsink
        sink.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .field("width", gst::IntRange::new(16, max_width as i32))
                .build(),
        ));
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some((w, h, data)) = media::sample_rgba(&sample) {
                        on_frame(w, h, data);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        playbin.set_property("video-sink", &bin);
        if let Ok(name) = std::env::var("CHEIP_AUDIO_SINK") {
            if let Ok(a) = gst::ElementFactory::make(&name).build() {
                playbin.set_property("audio-sink", &a);
            }
        }
        playbin.set_property("volume", gain());
        PLAYBINS.lock().unwrap_or_else(|e| e.into_inner()).push(playbin.downgrade());
        Ok(Player { playbin, _sink: sink, playing: false })
    }

    pub fn load(&mut self, path: &Path) -> Result<(), String> {
        let uri = media::file_uri(path).ok_or("percorso non valido")?;
        let _ = self.playbin.set_state(gst::State::Null);
        self.playbin.set_property("uri", &uri);
        self.playbin.set_state(gst::State::Playing).map_err(|e| e.to_string())?;
        self.playing = true;
        Ok(())
    }

    /// A stream or a podcast episode on the network (http, https)
    pub fn load_uri(&mut self, uri: &str) -> Result<(), String> {
        let _ = self.playbin.set_state(gst::State::Null);
        self.playbin.set_property("uri", uri);
        self.playbin.set_state(gst::State::Playing).map_err(|e| e.to_string())?;
        self.playing = true;
        Ok(())
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn set_playing(&mut self, play: bool) {
        let _ = self.playbin.set_state(if play { gst::State::Playing } else { gst::State::Paused });
        self.playing = play;
    }

    pub fn stop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
        self.playing = false;
    }

    pub fn position(&self) -> u64 {
        self.playbin.query_position::<gst::ClockTime>().map(|t| t.seconds()).unwrap_or(0)
    }

    pub fn duration(&self) -> u64 {
        self.playbin.query_duration::<gst::ClockTime>().map(|t| t.seconds()).unwrap_or(0)
    }

    pub fn seek_fraction(&self, f: f32) {
        let d = self.playbin.query_duration::<gst::ClockTime>().unwrap_or(gst::ClockTime::ZERO);
        let t = gst::ClockTime::from_nseconds((d.nseconds() as f64 * f.clamp(0.0, 1.0) as f64) as u64);
        let _ = self.playbin.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, t);
    }

    /// Da chiamare ogni tanto dal thread della UI
    pub fn poll(&self) -> Event {
        let Some(bus) = self.playbin.bus() else { return Event::None };
        while let Some(msg) = bus.pop() {
            match msg.view() {
                gst::MessageView::Eos(_) => return Event::Eos,
                gst::MessageView::Error(e) => return Event::Error(e.error().to_string()),
                _ => {}
            }
        }
        Event::None
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.playbin.set_state(gst::State::Null);
    }
}

}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::media;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn plays_video_frames_and_reaches_eos() {
        let dir = std::env::temp_dir().join(format!("cheip-player-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mp4");
        let ok = Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=640x360:rate=25:duration=1", "-c:v", "mpeg4"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok || !media::gst_ready() {
            return;
        }
        std::env::set_var("CHEIP_AUDIO_SINK", "fakesink");
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let mut p = Player::new(480, move |w, h, data| {
            let _ = tx.lock().unwrap().send((w, h, data.len()));
        })
        .unwrap();
        p.load(&src).unwrap();
        let (w, h, len) = rx.recv_timeout(Duration::from_secs(10)).expect("nessun fotogramma");
        assert_eq!((w, h), (480, 270), "ridimensionato a 480 mantenendo le proporzioni");
        assert_eq!(len, 480 * 270 * 4);
        let mut eos = false;
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(100));
            if let Event::Eos = p.poll() {
                eos = true;
                break;
            }
        }
        assert!(eos, "il video da 1 s deve finire");
    }
}
