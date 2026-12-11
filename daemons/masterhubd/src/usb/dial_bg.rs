//! Looping background on the 1xDial screen.
//!
//! `tools/dial-bg` renders a still image, GIF, or video once into 240×240
//! JPEG frames under the background directory, then writes `meta.json`, which
//! names that render. A watcher thread looks at `meta.json`'s modification time
//! every two seconds, which reads nothing from the drive, and loads the frames
//! into memory when it changes. Nothing here writes to disk. Removing
//! `meta.json` turns the background off.
//!
//! While a background is loaded the dial plays its frames in a loop. A screen
//! image sent with `overlay` is drawn on every frame, and its near-black pixels
//! show the background through. Any other screen image is kept and shown again
//! when the background is turned off.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use image::RgbImage;
use serde::Deserialize;

use super::dial::{fit_on_square, screen_jpeg, SCREEN_PX};

/// Frames held in memory. 240×240 frames are about 10 KiB each.
pub const MAX_FRAMES: usize = 3000;
const POLL: Duration = Duration::from_secs(2);
/// How long a background plays before the measured frame rate is logged.
const RATE_WINDOW: Duration = Duration::from_secs(10);
const DEFAULT_KEY_LO: u8 = 24;
const DEFAULT_KEY_HI: u8 = 64;

#[derive(Deserialize)]
struct Meta {
    fps: f32,
    count: usize,
    /// Directory that holds `f00000.jpg` onward, relative to the background
    /// directory, such as `renders/0123abcd`. Empty means the background
    /// directory itself.
    #[serde(default)]
    frames: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default = "default_key_lo")]
    key_lo: u8,
    #[serde(default = "default_key_hi")]
    key_hi: u8,
}

fn default_key_lo() -> u8 {
    DEFAULT_KEY_LO
}

fn default_key_hi() -> u8 {
    DEFAULT_KEY_HI
}

pub struct Background {
    /// JPEG bytes, each already 240×240.
    frames: Vec<Vec<u8>>,
    interval: Duration,
    fps: f32,
    source: String,
    key_lo: u8,
    key_hi: u8,
}

impl Background {
    fn is_still(&self) -> bool {
        self.frames.len() == 1
    }
}

/// Where `tools/dial-bg` keeps its renders and `meta.json`.
/// `MASTERHUBD_DIAL_BACKGROUND` overrides it. Otherwise
/// `$XDG_DATA_HOME/openmasterhub/dial`, falling back to `~/.local/share` and
/// then `%APPDATA%`.
pub fn directory() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = var("MASTERHUBD_DIAL_BACKGROUND") {
        return Some(dir.into());
    }
    let data = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local").join("share")))
        .or_else(|| var("APPDATA").map(PathBuf::from))?;
    Some(data.join("openmasterhub").join("dial"))
}

/// Read `meta.json` and every frame it names.
pub fn load(dir: &Path) -> Result<Background, String> {
    let text = std::fs::read_to_string(dir.join("meta.json"))
        .map_err(|err| format!("meta.json: {err}"))?;
    let meta: Meta = serde_json::from_str(&text).map_err(|err| format!("meta.json: {err}"))?;
    if meta.count == 0 || meta.count > MAX_FRAMES {
        return Err(format!(
            "{} frames (1 to {MAX_FRAMES} are allowed)",
            meta.count
        ));
    }
    if !(meta.fps.is_finite() && meta.fps > 0.0) {
        return Err(format!("fps {} is not a positive number", meta.fps));
    }
    let fps = meta.fps.clamp(0.1, 60.0);
    let frames_dir = if meta.frames.is_empty() {
        dir.to_path_buf()
    } else {
        let name = Path::new(&meta.frames);
        let inside = name
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
        if !inside {
            return Err(format!(
                "frames {:?} is not a path inside {}",
                meta.frames,
                dir.display()
            ));
        }
        dir.join(name)
    };
    let mut frames = Vec::with_capacity(meta.count);
    for index in 0..meta.count {
        let path = frames_dir.join(format!("f{index:05}.jpg"));
        let bytes = std::fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        let fitted = screen_jpeg(&bytes)
            .ok_or_else(|| format!("{} is not a decodable JPEG", path.display()))?;
        frames.push(fitted.into_owned());
    }
    Ok(Background {
        frames,
        interval: interval(fps),
        fps,
        source: meta.source.unwrap_or_else(|| "?".to_string()),
        key_lo: meta.key_lo,
        key_hi: meta.key_hi.max(meta.key_lo.saturating_add(1)),
    })
}

fn interval(fps: f32) -> Duration {
    Duration::from_nanos((1e9 / fps as f64).round() as u64)
}

/// The loaded background, swapped by the watcher and read by the dial thread.
pub struct BackgroundSlot {
    current: RwLock<Option<Arc<Background>>>,
}

impl BackgroundSlot {
    pub fn new() -> Self {
        Self {
            current: RwLock::new(None),
        }
    }

    pub fn current(&self) -> Option<Arc<Background>> {
        self.current.read().expect("dial background").clone()
    }

    fn set(&self, background: Option<Arc<Background>>) {
        *self.current.write().expect("dial background") = background;
    }
}

/// Poll `meta.json` and reload on every change. Runs for the life of the
/// daemon.
pub fn watch(slot: Arc<BackgroundSlot>) {
    let Some(dir) = directory() else {
        eprintln!("masterhubd: no config directory; dial background disabled");
        return;
    };
    let meta = dir.join("meta.json");
    let mut seen: Option<SystemTime> = None;
    loop {
        let stamp = std::fs::metadata(&meta)
            .and_then(|metadata| metadata.modified())
            .ok();
        if stamp != seen {
            seen = stamp;
            if stamp.is_none() {
                if slot.current().is_some() {
                    eprintln!("masterhubd: 1xDial background off");
                }
                slot.set(None);
            } else {
                match load(&dir) {
                    Ok(background) => {
                        eprintln!(
                            "masterhubd: 1xDial background {} ({} frames at {} fps)",
                            background.source,
                            background.frames.len(),
                            background.fps
                        );
                        slot.set(Some(Arc::new(background)));
                    }
                    Err(err) => {
                        eprintln!("masterhubd: 1xDial background not loaded: {err}");
                        slot.set(None);
                    }
                }
            }
        }
        thread::sleep(POLL);
    }
}

/// A screen image from `set_screen_image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialImage {
    pub jpeg: Vec<u8>,
    /// Drawn over a background instead of hidden by it.
    pub overlay: bool,
}

/// Decides which JPEG the dial shows next.
///
/// With no background, the latest screen image is shown once. With a
/// background, frames are due every `interval`; an overlay image is keyed onto
/// each one. A still background is sent once, and again only when the overlay
/// changes.
pub struct DialPlayer {
    picture: Option<DialImage>,
    overlay: Option<RgbImage>,
    shown: Option<Vec<u8>>,
    background: Option<Arc<Background>>,
    frame: usize,
    due: Option<Instant>,
    dirty: bool,
    rate: Option<(Instant, u32)>,
}

impl DialPlayer {
    pub fn new() -> Self {
        Self {
            picture: None,
            overlay: None,
            shown: None,
            background: None,
            frame: 0,
            due: None,
            dirty: false,
            rate: None,
        }
    }

    /// A new screen image replaces the previous one, overlay or not.
    pub fn set_picture(&mut self, picture: DialImage) {
        self.overlay = if picture.overlay {
            image::load_from_memory_with_format(&picture.jpeg, image::ImageFormat::Jpeg)
                .ok()
                .map(|decoded| fit_on_square(&decoded, SCREEN_PX))
        } else {
            None
        };
        self.picture = Some(picture);
        self.dirty = true;
    }

    /// Follow the watcher's background. A change restarts playback.
    pub fn set_background(&mut self, background: Option<Arc<Background>>) {
        let same = match (&self.background, &background) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.background = background;
        self.frame = 0;
        self.due = None;
        self.shown = None;
        self.dirty = true;
        self.rate = self.background.as_ref().map(|_| (Instant::now(), 0));
    }

    /// The JPEG to write now, if any.
    pub fn next(&mut self, now: Instant) -> Option<Cow<'static, [u8]>> {
        let Some(background) = self.background.clone() else {
            return self.next_picture();
        };
        let due = self.due.is_none_or(|due| now >= due);
        if !self.dirty && (background.is_still() || !due) {
            return None;
        }
        self.dirty = false;
        let frame = &background.frames[self.frame % background.frames.len()];
        let jpeg = match &self.overlay {
            Some(overlay) => {
                compose(frame, overlay, background.key_lo, background.key_hi).map(Cow::Owned)
            }
            None => Some(Cow::Owned(frame.clone())),
        };
        if !background.is_still() {
            self.frame = (self.frame + 1) % background.frames.len();
            let next = self.due.unwrap_or(now) + background.interval;
            self.due = Some(if next <= now { now + background.interval } else { next });
        }
        self.count_frame(&background, now);
        jpeg
    }

    /// How long the dial thread may wait for input before a frame is due.
    pub fn wait(&self, now: Instant, longest: Duration) -> Duration {
        match (&self.background, self.due) {
            (Some(background), Some(due)) if !background.is_still() => {
                due.saturating_duration_since(now).min(longest)
            }
            _ => longest,
        }
    }

    fn next_picture(&mut self) -> Option<Cow<'static, [u8]>> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        let Some(picture) = &self.picture else {
            // The background was turned off and OpenDeck never sent an image.
            self.shown = None;
            return Some(Cow::Borrowed(black_jpeg()));
        };
        if self.shown.as_deref() == Some(picture.jpeg.as_slice()) {
            return None;
        }
        let Some(fitted) = screen_jpeg(&picture.jpeg) else {
            eprintln!("masterhubd: skipping 1xDial screen: jpeg could not be decoded");
            return None;
        };
        let fitted = fitted.into_owned();
        self.shown = Some(picture.jpeg.clone());
        Some(Cow::Owned(fitted))
    }

    /// Log the frame rate the dial actually reached, once per background.
    fn count_frame(&mut self, background: &Background, now: Instant) {
        let Some((started, frames)) = self.rate.as_mut() else {
            return;
        };
        *frames += 1;
        let elapsed = now.duration_since(*started);
        if background.is_still() || elapsed >= RATE_WINDOW {
            if !background.is_still() {
                eprintln!(
                    "masterhubd: 1xDial background playing at {:.1} fps (target {} fps)",
                    *frames as f32 / elapsed.as_secs_f32(),
                    background.fps
                );
            }
            self.rate = None;
        }
    }
}

/// Key `overlay` onto a background frame. Overlay pixels darker than `lo` are
/// transparent, brighter than `hi` opaque, and blended in between.
fn compose(frame: &[u8], overlay: &RgbImage, lo: u8, hi: u8) -> Option<Vec<u8>> {
    let mut base = image::load_from_memory_with_format(frame, image::ImageFormat::Jpeg)
        .ok()?
        .to_rgb8();
    if base.dimensions() != overlay.dimensions() {
        return None;
    }
    let (lo, hi) = (lo as u32, hi as u32);
    for (dst, src) in base.pixels_mut().zip(overlay.pixels()) {
        let [r, g, b] = src.0;
        let luma = (299 * r as u32 + 587 * g as u32 + 114 * b as u32) / 1000;
        if luma <= lo {
            continue;
        }
        if luma >= hi {
            dst.0 = src.0;
            continue;
        }
        let alpha = luma - lo;
        let span = hi - lo;
        for channel in 0..3 {
            dst.0[channel] = ((src.0[channel] as u32 * alpha
                + dst.0[channel] as u32 * (span - alpha))
                / span) as u8;
        }
    }
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(base)
        .write_to(&mut encoded, image::ImageFormat::Jpeg)
        .ok()?;
    Some(encoded.into_inner())
}

fn black_jpeg() -> &'static [u8] {
    static BLACK: OnceLock<Vec<u8>> = OnceLock::new();
    BLACK.get_or_init(|| {
        let image = RgbImage::from_pixel(SCREEN_PX, SCREEN_PX, image::Rgb([0, 0, 0]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .expect("black jpeg");
        encoded.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(rgb: [u8; 3]) -> Vec<u8> {
        let image = RgbImage::from_pixel(SCREEN_PX, SCREEN_PX, image::Rgb(rgb));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        encoded.into_inner()
    }

    fn background(frames: Vec<Vec<u8>>, fps: f32) -> Arc<Background> {
        Arc::new(Background {
            frames,
            interval: interval(fps),
            fps,
            source: "test".to_string(),
            key_lo: DEFAULT_KEY_LO,
            key_hi: DEFAULT_KEY_HI,
        })
    }

    fn decode(jpeg: &[u8]) -> RgbImage {
        image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "masterhubd-dial-bg-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn frames_play_in_a_loop_on_their_interval() {
        let red = solid([220, 20, 20]);
        let blue = solid([20, 20, 220]);
        let mut player = DialPlayer::new();
        player.set_background(Some(background(vec![red.clone(), blue.clone()], 10.0)));
        let start = Instant::now();
        assert_eq!(player.next(start).as_deref(), Some(red.as_slice()));
        assert!(player.next(start + Duration::from_millis(50)).is_none());
        assert_eq!(
            player.wait(start + Duration::from_millis(50), Duration::from_secs(1)),
            Duration::from_millis(50)
        );
        assert_eq!(
            player.next(start + Duration::from_millis(100)).as_deref(),
            Some(blue.as_slice())
        );
        assert_eq!(
            player.next(start + Duration::from_millis(200)).as_deref(),
            Some(red.as_slice())
        );
    }

    #[test]
    fn a_still_background_is_sent_once() {
        let red = solid([220, 20, 20]);
        let mut player = DialPlayer::new();
        player.set_background(Some(background(vec![red.clone()], 1.0)));
        let start = Instant::now();
        assert!(player.next(start).is_some());
        assert!(player.next(start + Duration::from_secs(5)).is_none());
    }

    #[test]
    fn a_plain_picture_waits_under_the_background_and_returns_after_it() {
        let red = solid([220, 20, 20]);
        let white = solid([240, 240, 240]);
        let mut player = DialPlayer::new();
        let start = Instant::now();
        player.set_background(Some(background(vec![red.clone()], 1.0)));
        assert!(player.next(start).is_some());
        player.set_picture(DialImage {
            jpeg: white.clone(),
            overlay: false,
        });
        let frame = player.next(start).unwrap();
        assert_eq!(&*frame, red.as_slice());

        player.set_background(None);
        let shown = decode(&player.next(start).unwrap());
        assert!(shown.get_pixel(120, 120)[2] > 200);
        assert!(player.next(start).is_none());
    }

    #[test]
    fn turning_the_background_off_without_a_picture_shows_black() {
        let mut player = DialPlayer::new();
        player.set_background(Some(background(vec![solid([220, 20, 20])], 1.0)));
        assert!(player.next(Instant::now()).is_some());
        player.set_background(None);
        let shown = decode(&player.next(Instant::now()).unwrap());
        let pixel = shown.get_pixel(120, 120);
        assert!(pixel[0] < 20 && pixel[1] < 20 && pixel[2] < 20);
    }

    #[test]
    fn an_overlay_is_keyed_onto_each_frame() {
        let mut ring = RgbImage::from_pixel(SCREEN_PX, SCREEN_PX, image::Rgb([0, 0, 0]));
        for y in 100..140 {
            for x in 100..140 {
                ring.put_pixel(x, y, image::Rgb([255, 255, 255]));
            }
        }
        let mut overlay = Vec::new();
        image::DynamicImage::ImageRgb8(ring)
            .write_to(
                &mut std::io::Cursor::new(&mut overlay),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let mut player = DialPlayer::new();
        player.set_background(Some(background(vec![solid([20, 20, 220])], 1.0)));
        player.set_picture(DialImage {
            jpeg: overlay,
            overlay: true,
        });
        let shown = decode(&player.next(Instant::now()).unwrap());
        let center = shown.get_pixel(120, 120);
        let edge = shown.get_pixel(20, 20);
        assert!(center[0] > 200 && center[1] > 200, "{center:?}");
        assert!(edge[2] > 180 && edge[0] < 60, "{edge:?}");
    }

    #[test]
    fn load_reads_the_frames_named_by_meta() {
        let dir = scratch("load");
        std::fs::create_dir_all(dir.join("renders/r1")).unwrap();
        std::fs::write(dir.join("renders/r1/f00000.jpg"), solid([1, 2, 3])).unwrap();
        std::fs::write(dir.join("renders/r1/f00001.jpg"), solid([4, 5, 6])).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            r#"{"fps": 12.5, "count": 2, "frames": "renders/r1", "source": "clip.gif"}"#,
        )
        .unwrap();
        let background = load(&dir).unwrap();
        assert_eq!(background.frames.len(), 2);
        assert_eq!(background.source, "clip.gif");
        assert_eq!(background.interval, Duration::from_millis(80));

        std::fs::write(
            dir.join("meta.json"),
            r#"{"fps": 10, "count": 3, "frames": "renders/r1"}"#,
        )
        .unwrap();
        assert!(matches!(load(&dir), Err(err) if err.contains("f00002.jpg")));
        for outside in ["../r1", "renders/../../r1", "/tmp/r1"] {
            std::fs::write(
                dir.join("meta.json"),
                format!(r#"{{"fps": 10, "count": 1, "frames": "{outside}"}}"#),
            )
            .unwrap();
            assert!(load(&dir).is_err(), "{outside}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
