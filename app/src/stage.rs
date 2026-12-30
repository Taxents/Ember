//! The stage: the playing song filling a display, for leaving up while listening.
//!
//! The window itself becomes the stage: frameless over one display's work area (the taskbar
//! stays, and nothing is exclusive full screen), and back where it was on leaving. Its room is lit
//! by the song: the artwork made into a soft
//! field of colour on a worker, a palette for the lights, and the engine's four meter bands turned
//! into slow, musical light (see [`Light`]). Lyrics are the window's own (`lyric_view`), shown
//! word by word.

use crate::{App, StageLight, StageLook, Theme, Ui, image_loaded, images, platform, with, workers};
use image::RgbaImage;
use slint::{
    Color, ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
};
use std::time::{Duration, Instant};

/// The artwork's size on the stage, logical pixels (it's shown at up to about this, alone on a
/// large display).
const STAGE_ART: f32 = 800.0;
/// The atmosphere is made this small: it's a blur, and the GPU's smooth scaling does the rest.
const BACK_W: u32 = 480;
const BACK_H: u32 = 270;
/// How many songs' looks are kept, for going back and forth in a queue.
const LOOKS_KEPT: usize = 6;
/// The cover's size the look is made from; softened as it is, more would show nothing more.
const LOOK_ART: u32 = 160;
/// The most the room is drawn a second behind the window's pages, where each frame draws them too.
const WINDOW_HZ: u32 = 60;
/// The most it's drawn on stage: twice this, on a 240 Hz display, costs far more and shows
/// little of it.
const STAGE_HZ: u32 = 120;
/// Tungsten: the room's own warm light, which every palette leans a little towards.
const TUNGSTEN: [f32; 3] = [233.0 / 255.0, 161.0 / 255.0, 95.0 / 255.0];

#[derive(Default)]
pub struct Stage {
    /// The window as it was before it became the stage; `Some` while on stage.
    windowed: Option<platform::Windowed>,
    /// The cover the look is for (or being made for); empty is Ember's own light. Songs of one
    /// album share a cover and keep their light.
    look_for: Option<String>,
    /// The large artwork asked for.
    art_url: Option<String>,
    /// Looks made lately, newest last: (cover, look).
    looks: Vec<(String, Look)>,
    light: Light,
    /// The song the light is listening to.
    light_for: Option<String>,
    last_step: Option<Instant>,
    /// Draws the room's light while the song plays: on stage once per refresh of its display,
    /// up to `STAGE_HZ`; behind the pages up to `WINDOW_HZ` (see `stage_frame`).
    frame: Timer,
    /// Its display's refresh rate.
    hz: u32,
    last_frame: Option<Instant>,
    /// The light as the meter last measured it, and as shown (catching up a frame at a time).
    measured: StageLight,
    shown: StageLight,
    /// The meter's bars as shown.
    bars: [f32; 4],
    reduced: bool,
    /// Waits for moves and display changes to settle before fitting the window again.
    refit: Timer,
}

impl Stage {
    pub fn open(&self) -> bool {
        self.windowed.is_some()
    }
}

#[derive(Clone)]
struct Look {
    back: Image,
    /// The same colours lit up: the bass's part of the room, the voice's and the treble's.
    lit: [Image; 3],
    key: Color,
    fill: Color,
    accent: Color,
    deep: Color,
    layout: i32,
    /// The app's own accent for it.
    app: [f32; 3],
}

/// What a worker makes from the artwork: the atmosphere and the palettes.
struct Made {
    back: SharedPixelBuffer<Rgba8Pixel>,
    lit: [SharedPixelBuffer<Rgba8Pixel>; 3],
    /// Key, fill, accent and deep, as 0..1 RGB.
    colors: [[f32; 3]; 4],
    layout: i32,
    app: [f32; 3],
}

impl App {
    /// The window opens: the room's lamps, and Ember's own light until a song's is made.
    pub(crate) fn room_start(&mut self) {
        self.stage.reduced = platform::reduced_motion();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_reduced_motion(self.stage.reduced);
        g.set_stage_glow(Image::from_rgba8(glow_sprite()));
        g.set_stage_grain(Image::from_rgba8(grain_tile()));
        g.set_stage_look(default_look(&ui));
        self.light_song();
    }

    pub(crate) fn stage_toggle(&mut self) {
        if self.stage.open() {
            self.stage_close();
        } else {
            self.stage_enter();
        }
    }

    fn stage_enter(&mut self) {
        let Some(h) = self.hwnd else {
            return;
        };
        let Some(d) = self.stage_target(h) else {
            return;
        };
        let Some(w) = platform::enter_stage(h, d.work) else {
            return;
        };
        self.stage.windowed = Some(w);
        self.stage.reduced = platform::reduced_motion();
        self.stage.hz = d.hz;
        // Started again by the meter, at this display's pace.
        self.stage.frame.stop();
        log::info!("stage on {} at {} Hz", d.name, d.hz);
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_stage_open(true);
        self.images.on_stage(true);
        g.set_stage_displays(platform::displays().len() > 1);
        g.set_reduced_motion(self.stage.reduced);
        // Lyrics are wanted from here on, as when the panel shows them.
        self.lyrics_opened = true;
        self.lyrics_for_current();
        self.stage_song();
        self.tick();
    }

    pub(crate) fn stage_close(&mut self) {
        let Some(w) = self.stage.windowed.take() else {
            return;
        };
        self.stage.refit.stop();
        self.stage_hold();
        if let Some(h) = self.hwnd {
            platform::leave_stage(h, &w);
        }
        log::info!("stage off");
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_stage_open(false);
        // The artwork is the big one; the rest is small and makes a return instant.
        g.set_stage_art(Image::default());
        self.images.on_stage(false);
        self.light_song();
        self.tick();
    }

    /// The display the stage goes on: the one the window is on.
    fn stage_target(&self, h: platform::Window) -> Option<platform::Display> {
        platform::display_of_window(h)
    }

    pub(crate) fn stage_next_display(&mut self) {
        let (Some(h), true) = (self.hwnd, self.stage.open()) else {
            return;
        };
        let all = platform::displays();
        let here = platform::display_of_window(h)
            .map(|d| d.name)
            .unwrap_or_default();
        let at = all.iter().position(|d| d.name == here).unwrap_or(0);
        if let Some(d) = all.get((at + 1) % all.len().max(1)) {
            platform::fit_stage(h, d.work);
            // Moving between displays of different scale resizes the window once more.
            self.stage_displays_changed();
        }
    }

    /// The window moved (dragged to another display with Win+Shift+Arrow, say) or the displays
    /// changed: once things settle, the stage fills its display's work area again.
    pub(crate) fn stage_displays_changed(&mut self) {
        if !self.stage.open() {
            return;
        }
        self.stage
            .refit
            .start(TimerMode::SingleShot, Duration::from_millis(150), || {
                with(|a| a.stage_fit());
            });
    }

    fn stage_fit(&mut self) {
        // Minimized it has no place to keep: it's fitted again when it's back (moving it would
        // only announce another move).
        let (Some(h), true, false) = (self.hwnd, self.stage.open(), self.minimized) else {
            return;
        };
        let Some(d) = platform::display_of_window(h) else {
            return;
        };
        if platform::window_rect(h) != Some(d.work) {
            platform::fit_stage(h, d.work);
        }
        if self.stage.hz != d.hz {
            self.stage.hz = d.hz;
            if self.stage.frame.running() {
                self.stage.frame.stop();
                self.stage_frames();
            }
        }
        self.ui()
            .global::<Ui>()
            .set_stage_displays(platform::displays().len() > 1);
        // A display of another scale wants the artwork at another size.
        self.stage_song();
    }

    /// A new song (or the stage just opened): its artwork.
    pub(crate) fn stage_song(&mut self) {
        let song = self.player.current();
        if self.stage.light_for.as_deref() != song {
            self.stage.light_for = song.map(str::to_string);
            self.stage.light.new_song();
        }
        self.light_song();
        if !self.stage.open() {
            return;
        }
        let Some(t) = self
            .player
            .current()
            .and_then(|id| self.known.get(id))
            .cloned()
        else {
            return;
        };
        let px = self.px(STAGE_ART);
        let url = images::url_for(&t.thumbs, px);
        // Remembered, so it's known when it arrives even if the scale has changed since.
        self.stage.art_url = url.clone();
        let art = url
            .as_deref()
            .and_then(|u| self.images.get_urgent(u, px, image_loaded));
        let ui = self.ui();
        let g = ui.global::<Ui>();
        // The bar's smaller copy stands in until the large one arrives.
        g.set_stage_art(art.unwrap_or_else(|| g.get_np().art));
    }

    /// Lights the room and sets the accent for the playing song's cover, when Settings says so
    /// (the stage always is); otherwise, and with nothing playing, in Ember's own amber. The last
    /// song's stay until the new one's are made.
    pub(crate) fn light_song(&mut self) {
        let cover = self
            .player
            .current()
            .filter(|_| self.settings.song_accent || self.stage.open())
            .and_then(|id| self.known.get(id))
            .and_then(|t| images::url_for(&t.thumbs, LOOK_ART))
            .unwrap_or_default();
        if self.stage.look_for.as_ref() == Some(&cover) {
            return;
        }
        self.stage.look_for = Some(cover.clone());
        if let Some(i) = self.stage.looks.iter().position(|l| l.0 == cover) {
            let (cover, look) = self.stage.looks.remove(i);
            self.stage_show(&look);
            self.stage.looks.push((cover, look));
            return;
        }
        workers::spawn_art(
            move || {
                let made = make((!cover.is_empty()).then_some(cover.as_str()));
                let _ = slint::invoke_from_event_loop(move || {
                    with(|a| a.stage_made(cover, made));
                });
            },
            true,
        );
    }

    fn stage_made(&mut self, cover: String, made: Made) {
        let c = |k: usize| {
            let [r, g, b] = made.colors[k].map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8);
            Color::from_rgb_u8(r, g, b)
        };
        let look = Look {
            back: Image::from_rgba8(made.back),
            lit: made.lit.map(Image::from_rgba8),
            key: c(0),
            fill: c(1),
            accent: c(2),
            deep: c(3),
            layout: made.layout,
            app: made.app,
        };
        let wanted = self.stage.look_for.as_ref() == Some(&cover);
        self.stage.looks.retain(|l| l.0 != cover);
        self.stage.looks.push((cover, look.clone()));
        if self.stage.looks.len() > LOOKS_KEPT {
            self.stage.looks.remove(0);
        }
        if wanted {
            self.stage_show(&look);
        }
    }

    /// Fades the look in over the one showing (the other slot).
    fn stage_show(&mut self, look: &Look) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        let mut s = g.get_stage_look();
        s.slot = 1 - s.slot;
        if s.slot == 0 {
            s.back_a = look.back.clone();
            [s.bass_a, s.voice_a, s.air_a] = look.lit.clone();
        } else {
            s.back_b = look.back.clone();
            [s.bass_b, s.voice_b, s.air_b] = look.lit.clone();
        }
        s.key = look.key;
        s.fill = look.fill;
        s.accent = look.accent;
        s.deep = look.deep;
        s.layout = look.layout;
        g.set_stage_look(s);
        self.set_accent(if self.settings.song_accent {
            look.app
        } else {
            TUNGSTEN
        });
    }

    /// An image arrived: the stage's artwork, if it's the one.
    pub(crate) fn stage_image(&mut self, url: &str, img: &Image) {
        if !self.stage.open() {
            return;
        }
        if self.stage.art_url.as_deref() == Some(url) {
            self.ui().global::<Ui>().set_stage_art(img.clone());
        }
    }

    /// The meter's levels as light (from the meter's ~30 Hz timer while playing). The music is
    /// measured at that pace and drawn at `stage_frames`'.
    pub(crate) fn stage_meter(&mut self, raw: [f32; 4]) {
        let now = Instant::now();
        let dt = self
            .stage
            .last_step
            .map_or(0.033, |t| (now - t).as_secs_f32().min(0.1));
        self.stage.last_step = Some(now);
        self.stage.measured = self.stage.light.step(raw, dt, self.stage.reduced);
        if !self.stage.frame.running() {
            self.stage_frames();
        }
    }

    /// The light is being drawn (the meter's bars are then shown from here).
    pub(crate) fn stage_drawing(&self) -> bool {
        self.stage.frame.running()
    }

    fn stage_frames(&mut self) {
        self.stage.last_frame = None;
        let hz = if self.stage.open() {
            self.stage.hz.clamp(30, STAGE_HZ)
        } else {
            WINDOW_HZ
        };
        let every = Duration::from_secs_f64(1.0 / hz as f64);
        self.stage.frame.start(TimerMode::Repeated, every, || {
            with(|a| a.stage_frame());
        });
    }

    /// One frame: the light and bars glide to what the meter last measured, and on stage the
    /// words fill to where the song is heard right now.
    fn stage_frame(&mut self) {
        let now = Instant::now();
        let dt = self
            .stage
            .last_frame
            .map_or(0.0, |t| (now - t).as_secs_f32().min(0.1));
        self.stage.last_frame = Some(now);
        // Catches up in ~25 ms: smooth between measurements, never a beat behind.
        let k = 1.0 - (-dt / 0.025).exp();
        let (to, s) = (&self.stage.measured, &mut self.stage.shown);
        for (v, t) in [
            (&mut s.bloom, to.bloom),
            (&mut s.body, to.body),
            (&mut s.low, to.low),
            (&mut s.voice, to.voice),
            (&mut s.high, to.high),
            (&mut s.level, to.level),
            (&mut s.beat, to.beat),
            (&mut s.air, to.air),
            (&mut s.pulse, to.pulse),
            (&mut s.loud, to.loud),
            (&mut s.energy, to.energy),
        ] {
            *v += (t - *v) * k;
        }
        if !self.stage.reduced {
            s.phase += dt * (0.35 + 1.1 * to.energy);
        }
        let light = s.clone();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_stage_light(light);
        if self.stage.open()
            && let Some(p) = self.player.engine.position()
        {
            g.set_stage_ms((p.ms + crate::lyric_view::LEAD_MS).min(i32::MAX as u64) as i32);
        }
        for (i, b) in self.stage.bars.iter_mut().enumerate() {
            *b += (self.meter[i].1 - *b) * k;
            self.levels.set_row_data(i, *b);
        }
    }

    /// Playback stopped moving (paused, between songs): the light holds where it is, and the
    /// next step doesn't count the wait as time passed.
    pub(crate) fn stage_hold(&mut self) {
        self.stage.last_step = None;
        self.stage.frame.stop();
    }
}

/// The look before any song's is made: the room's own tungsten and oxide.
fn default_look(ui: &crate::AppWindow) -> StageLook {
    let t = ui.global::<Theme>();
    StageLook {
        back_a: Image::default(),
        back_b: Image::default(),
        bass_a: Image::default(),
        bass_b: Image::default(),
        voice_a: Image::default(),
        voice_b: Image::default(),
        air_a: Image::default(),
        air_b: Image::default(),
        slot: 0,
        key: t.get_amber(),
        fill: t.get_oxide(),
        accent: t.get_amber(),
        deep: t.get_carbon(),
        layout: 0,
    }
}

// ---- the app's accent ------------------------------------------------------------------------

/// How long the accent takes to fade from one song's to the next.
const ACCENT_FADE: Duration = Duration::from_millis(600);

#[derive(Default)]
pub(crate) struct Accent {
    /// The fade: from, to, and when it began.
    from: [f32; 3],
    to: [f32; 3],
    began: Option<Instant>,
    timer: Timer,
}

impl App {
    /// Fades the accent to `c` (at once, with reduced motion).
    fn set_accent(&mut self, c: [f32; 3]) {
        let now = self.ui().global::<Theme>().get_amber();
        let now = [now.red(), now.green(), now.blue()].map(|x| x as f32 / 255.0);
        if now == c.map(|x| (x.clamp(0.0, 1.0) * 255.0).round() / 255.0) {
            return;
        }
        if platform::reduced_motion() {
            self.accent.timer.stop();
            self.show_accent(c);
            return;
        }
        self.accent.from = now;
        self.accent.to = c;
        self.accent.began = Some(Instant::now());
        if !self.accent.timer.running() {
            self.accent
                .timer
                .start(TimerMode::Repeated, Duration::from_millis(16), || {
                    with(|a| a.accent_step());
                });
        }
    }

    fn accent_step(&mut self) {
        let t = self
            .accent
            .began
            .map_or(1.0, |b| {
                b.elapsed().as_secs_f32() / ACCENT_FADE.as_secs_f32()
            })
            .min(1.0);
        if t >= 1.0 {
            self.accent.timer.stop();
        }
        // Ease in and out.
        let e = t * t * (3.0 - 2.0 * t);
        self.show_accent(mix(self.accent.from, self.accent.to, e));
    }

    fn show_accent(&mut self, c: [f32; 3]) {
        let [r, g, b] = c.map(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8);
        self.ui()
            .global::<Theme>()
            .set_amber(Color::from_rgb_u8(r, g, b));
        // The sung words are written in it, and nothing else rewrites them while paused.
        self.lyrics_tick();
    }
}

/// The hue of the danger colour (#E8806A), which the accent keeps clear of.
const DANGER_HUE: f32 = 10.0;

/// The cover's accent made fit for the app: the stage's accent, kept off the danger colour's
/// red and bright enough to read as text on the dark page.
fn app_accent(accent: [f32; 3]) -> [f32; 3] {
    let (h, s, v) = hsv(accent);
    let mut c = if s > 0.15 && hue_apart(h, DANGER_HUE) < 22.0 {
        // Reds go rose or amber, whichever they're nearer.
        let away = if (h - DANGER_HUE).rem_euclid(360.0) > 180.0 {
            340.0
        } else {
            32.0
        };
        from_hsv(away, s, v)
    } else {
        accent
    };
    let ivory = [241.0 / 255.0, 229.0 / 255.0, 210.0 / 255.0];
    for _ in 0..10 {
        if lum(c) >= 0.55 {
            break;
        }
        c = mix(c, ivory, 0.15);
    }
    c
}

// ---- light ------------------------------------------------------------------------------------

/// The music as light. Each band is measured against its own recent peak (so quiet songs light
/// up too), then eased: the bass swells quickly and fades slowly (`bloom`), the midrange drifts
/// (`body`), the treble flickers a little faster (`air`). On stage the rhythm lights the whole
/// room (`beat`; see `Beat`) with how loud it is now (`level`) behind it, and the bass, voices and
/// treble a part of it each (`low`, `voice`, `high`; see `Follow`). A beat is a jump in bass and midrange well above their
/// recent movement (`pulse`, at most ~5 a second, decaying in ~200 ms), as strong as it's heard.
/// `energy` follows how loud and busy the song has been over ~15 s, and sets the pace: the lights
/// drift slowly for ambient music and more briskly, with stronger beats, for lively music.
///
/// `loud` is this part against the rest of the song so far: about 0 in its verses, 1 when a
/// chorus lifts well above them. It follows sections, not hits.
#[derive(Default)]
struct Light {
    peak: [f32; 4],
    bloom: f32,
    body: f32,
    /// The bass, voice, treble and everything together, as the stage shows them.
    parts: [Follow; 4],
    beat: Beat,
    air: f32,
    pulse: f32,
    loud: f32,
    energy: f32,
    phase: f32,
    prev: [f32; 2],
    flux_avg: f32,
    since_beat: u32,
    started: bool,
    /// Loudness of the last tenth of a second, dB.
    near: f32,
    /// Loudness of the last few seconds, of the song so far, and how much it varies, dB.
    db: f32,
    usual: f32,
    spread: f32,
    /// How long the song has been listened to, seconds.
    heard: f32,
}

/// One part of the sound as it's heard: 0 when it's far below its recent peak, 1 at it. Falling,
/// it's followed slowly enough that the waves of a held bass note don't show.
#[derive(Default)]
struct Follow {
    env: f32,
    peak: f32,
    shown: f32,
    started: bool,
}

impl Follow {
    /// How far below the peak nothing shows, dB.
    const SPAN: f32 = 14.0;

    fn step(&mut self, db: f32, heard: f32, up: f32, down: f32) {
        if !self.started {
            (self.env, self.peak, self.started) = (db, db, true);
        }
        self.env = db.max(self.env - 1.7);
        // The peak forgets about 1 dB a second.
        self.peak = self.env.max(self.peak - 0.03);
        let x = ((self.env - self.peak) / Self::SPAN + 1.0).clamp(0.0, 1.0);
        let to = x * x * heard;
        self.shown += (to - self.shown) * if to > self.shown { up } else { down };
    }
}

/// The rhythm, whatever carries it: a kick, or drums, a guitar or a piano where there's little
/// bass. Each band is measured against its own last second or so and by how much it usually moves
/// in this song, so a steady loud song beats as clearly as one that jumps about.
#[derive(Default)]
struct Beat {
    env: [f32; 4],
    /// Where each band has been this last second, and how far it usually strays from it, dB.
    mean: [f32; 4],
    moves: [f32; 4],
    /// How much each band leads (1 in all).
    leads: [f32; 4],
    steps: u32,
    shown: f32,
}

impl Beat {
    /// The bass is what one feels as the beat; the treble the least.
    const FELT: [f32; 4] = [1.8, 1.0, 1.0, 0.6];

    fn step(&mut self, raw: [f32; 4], all: f32) {
        let mut to = 0.0;
        if all > SILENCE_DB {
            let db = raw.map(|x| 20.0 * x.max(1e-6).log10());
            if self.steps == 0 {
                (self.env, self.mean, self.moves) = (db, db, [1.5; 4]);
                self.leads = Self::FELT.map(|f| f / Self::FELT.iter().sum::<f32>());
            }
            // Learned over ~8 s, quicker as a song starts.
            let learn = (1.0 / (self.steps + 20) as f32).max(1.0 / 240.0);
            self.steps = self.steps.saturating_add(1);
            let (mut says, mut hit) = ([0.0f32; 4], 0.0);
            for i in 0..4 {
                self.env[i] = db[i].max(self.env[i] - 2.5);
                self.mean[i] += (self.env[i] - self.mean[i]) / 35.0;
                let off = self.env[i] - self.mean[i];
                self.moves[i] += (off.abs().min(12.0) - self.moves[i]) * learn;
                hit += self.leads[i] * (0.5 + off / (4.0 * self.moves[i].max(0.9))).clamp(0.0, 1.0);
                // What's heard and moves, leads.
                says[i] = Self::FELT[i]
                    * ((self.env[i] - all + 22.0) / 12.0).clamp(0.0, 1.0)
                    * (self.moves[i] / 2.0).clamp(0.1, 1.5);
            }
            let sum = says.iter().sum::<f32>().max(1e-6);
            for (lead, s) in self.leads.iter_mut().zip(says) {
                *lead += (s / sum - *lead) * learn;
            }
            to = ((hit - 0.35) / 0.6).clamp(0.0, 1.0);
        }
        self.shown += (to - self.shown) * if to > self.shown { 0.42 } else { 0.16 };
    }
}

/// All four bands together, dB.
fn loudness(raw: [f32; 4]) -> f32 {
    let rms = raw.iter().map(|x| x * x).sum::<f32>().sqrt();
    20.0 * rms.max(1e-6).log10()
}

/// Quieter than this is a gap, not music.
const SILENCE_DB: f32 = -60.0;

impl Light {
    /// Another song: how loud it usually is has to be learned afresh.
    fn new_song(&mut self) {
        self.heard = 0.0;
        self.beat.steps = 0;
    }

    /// Listens to how loud this part is for this song.
    fn listen(&mut self, raw: [f32; 4], dt: f32) {
        let db = loudness(raw);
        let mut to = 0.0;
        if db > SILENCE_DB {
            if self.heard == 0.0 {
                (self.db, self.usual, self.spread) = (db, db, 2.0);
            }
            self.heard += dt;
            self.db += (db - self.db) * if db > self.db { 0.04 } else { 0.02 };
            // The song so far, forgetting over a minute.
            let k = dt / self.heard.clamp(2.0, 60.0);
            self.usual += (self.db - self.usual) * k;
            let off = self.db - self.usual;
            self.spread += (off.abs() - self.spread) * k;
            let x = (off / (1.6 * self.spread.max(1.2))).clamp(0.0, 1.0);
            to = x * x * (3.0 - 2.0 * x);
        }
        self.loud += (to - self.loud) * if to > self.loud { 0.05 } else { 0.025 };
    }

    fn step(&mut self, raw: [f32; 4], dt: f32, still: bool) -> StageLight {
        if !self.started {
            self.started = true;
            self.energy = 0.35;
        }
        let mut n = [0.0f32; 4];
        for i in 0..4 {
            // Peaks forget over ~20 s, so the scale follows the song.
            self.peak[i] = raw[i].max(self.peak[i] * 0.9985).max(1e-4);
            n[i] = (raw[i] / self.peak[i]).clamp(0.0, 1.0);
        }
        let ease = |v: &mut f32, to: f32, up: f32, down: f32| {
            *v += (to - *v) * if to > *v { up } else { down };
        };
        let lively = self.energy;
        ease(&mut self.bloom, n[0].powf(1.3), 0.08 + 0.12 * lively, 0.035);
        ease(&mut self.body, (n[1] + n[2]) * 0.5, 0.06, 0.025);
        ease(&mut self.air, n[3].powf(1.2), 0.25, 0.07);

        let (low, mid) = (n[0], (n[1] + n[2]) * 0.5);
        let flux = (low - self.prev[0]).max(0.0) * 0.65 + (mid - self.prev[1]).max(0.0) * 0.35;
        self.prev = [low, mid];
        self.flux_avg += (flux - self.flux_avg) * 0.03;
        self.since_beat = self.since_beat.saturating_add(1);
        self.pulse *= 0.86;
        if flux > self.flux_avg * 2.4 + 0.06 && self.since_beat > 6 {
            self.since_beat = 0;
        }
        // As strong as it's heard: by how much louder than the moment before everything
        // together gets (a band's own jump may be lost among the others). The meter may take
        // a hit in over two or three steps.
        let db = loudness(raw);
        if self.since_beat < 3 {
            let x = ((db - self.near - 2.0) / 5.0).clamp(0.0, 1.0);
            self.pulse = self.pulse.max((0.5 + 0.5 * self.energy) * x);
        }
        self.near += (db - self.near) * 0.25;
        self.listen(raw, dt);
        for (k, (band, up, down)) in [(0, 0.25, 0.08), (2, 0.18, 0.06), (3, 0.22, 0.08)]
            .into_iter()
            .enumerate()
        {
            let own = 20.0 * raw[band].max(1e-6).log10();
            // Buried under the rest, it isn't heard.
            let heard = ((own - db + 26.0) / 12.0).clamp(0.0, 1.0);
            self.parts[k].step(own, heard, up, down);
        }
        self.parts[3].step(db, if db > SILENCE_DB { 1.0 } else { 0.0 }, 0.2, 0.06);
        self.beat.step(raw, db);
        let busy = (0.6 * (low + mid) * 0.5 + 2.5 * flux).min(1.0);
        self.energy += (busy - self.energy) * 0.0025;
        if !still {
            self.phase += dt * (0.35 + 1.1 * self.energy);
        }
        StageLight {
            bloom: self.bloom,
            body: self.body,
            low: self.parts[0].shown,
            voice: self.parts[1].shown,
            high: self.parts[2].shown,
            level: self.parts[3].shown,
            beat: if still { 0.0 } else { self.beat.shown },
            air: self.air,
            // A pulse is motion of a kind; with animations off the light only breathes.
            pulse: if still { 0.0 } else { self.pulse },
            loud: self.loud,
            energy: self.energy,
            phase: self.phase,
        }
    }
}

// ---- the look -------------------------------------------------------------------------------

/// The atmosphere and palette from the cover at `cover`.
/// Without a cover (none, or it didn't load) the room is made from Ember's own colours.
fn make(cover: Option<&str>) -> Made {
    let cover = cover.and_then(images::decoded);
    let (colors, layout) = match &cover {
        Some(c) => palette(c),
        None => (
            [TUNGSTEN, [0.46, 0.16, 0.12], TUNGSTEN, [0.09, 0.07, 0.06]],
            0,
        ),
    };
    let room = atmosphere(cover.as_ref(), &colors, layout);
    Made {
        back: paint(&room, 1, |_, _| 1.0),
        // A blur of a blur: half the size shows no less.
        // The bass in the cover's main colour, the voice in its accent, the treble in its second.
        lit: [(0, colors[0]), (1, colors[2]), (2, colors[1])]
            .map(|(k, light)| paint(&lit(&room, light), 2, |x, y| shares(x, y)[k])),
        colors,
        layout,
        app: if cover.is_some() {
            app_accent(colors[2])
        } else {
            TUNGSTEN
        },
    }
}

fn lum(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// Hue (degrees), saturation and value.
fn hsv(c: [f32; 3]) -> (f32, f32, f32) {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    let d = max - min;
    let h = if d < 1e-5 {
        0.0
    } else if max == c[0] {
        60.0 * ((c[1] - c[2]) / d).rem_euclid(6.0)
    } else if max == c[1] {
        60.0 * ((c[2] - c[0]) / d + 2.0)
    } else {
        60.0 * ((c[0] - c[1]) / d + 4.0)
    };
    (h, if max > 0.0 { d / max } else { 0.0 }, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> [f32; 3] {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match (h.rem_euclid(360.0) / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [r + m, g + m, b + m]
}

fn mix(a: [f32; 3], b: [f32; 3], f: f32) -> [f32; 3] {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * f)
}

fn hue_apart(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(360.0);
    d.min(360.0 - d)
}

/// The cover's lights: `key` (its strongest colour, as a light), `fill` (another hue from it),
/// `accent` (its most vivid colour, lifted to glow) and `deep` (its shadow). Also which way the
/// room is lit: from the side the artwork itself is brightest on.
fn palette(img: &RgbaImage) -> ([[f32; 3]; 4], i32) {
    let small = image::imageops::resize(img, 40, 40, image::imageops::FilterType::Triangle);
    let px: Vec<[f32; 3]> = small
        .pixels()
        .filter(|p| p.0[3] > 127)
        .map(|p| [0, 1, 2].map(|i| p.0[i] as f32 / 255.0))
        .collect();
    if px.is_empty() {
        return (
            [TUNGSTEN, [0.46, 0.16, 0.12], TUNGSTEN, [0.09, 0.07, 0.06]],
            0,
        );
    }
    // k-means from evenly spread brightnesses: the same cover always gives the same palette.
    const K: usize = 6;
    let mut sorted = px.clone();
    sorted.sort_by(|a, b| lum(*a).total_cmp(&lum(*b)));
    let mut centres: Vec<[f32; 3]> = (0..K)
        .map(|k| sorted[(k * 2 + 1) * sorted.len() / (2 * K)])
        .collect();
    let mut counts = [0usize; K];
    for _ in 0..8 {
        let mut sums = [[0.0f32; 3]; K];
        counts = [0; K];
        for p in &px {
            let k = (0..K)
                .min_by(|&a, &b| {
                    let d = |c: [f32; 3]| (0..3).map(|i| (c[i] - p[i]).powi(2)).sum::<f32>();
                    d(centres[a]).total_cmp(&d(centres[b]))
                })
                .unwrap_or(0);
            counts[k] += 1;
            for i in 0..3 {
                sums[k][i] += p[i];
            }
        }
        for k in 0..K {
            if counts[k] > 0 {
                centres[k] = sums[k].map(|s| s / counts[k] as f32);
            }
        }
    }
    let total = px.len() as f32;
    let score = |k: usize| {
        let (_, s, v) = hsv(centres[k]);
        let dark = if v < 0.1 { 0.05 } else { 1.0 };
        (counts[k] as f32 / total).sqrt() * (0.2 + s) * (0.25 + v) * dark
    };
    let mut order: Vec<usize> = (0..K).filter(|&k| counts[k] > 0).collect();
    order.sort_by(|&a, &b| score(b).total_cmp(&score(a)));
    let key = centres[order[0]];
    let (kh, ks, _) = hsv(key);
    let fill = order
        .iter()
        .skip(1)
        .map(|&k| centres[k])
        .find(|&c| {
            let (h, s, v) = hsv(c);
            s > 0.12 && v > 0.12 && hue_apart(h, kh) > 35.0
        })
        // One colour only: its neighbour on the warm side.
        .unwrap_or_else(|| from_hsv(kh - 28.0, ks.max(0.4), 0.8));
    let vivid = order
        .iter()
        .map(|&k| centres[k])
        .max_by(|&a, &b| {
            let w = |c: [f32; 3]| {
                let (_, s, v) = hsv(c);
                s * v.powf(1.5)
            };
            w(a).total_cmp(&w(b))
        })
        .unwrap_or(key);

    // As lights: full brightness, saturation kept between washed out and neon. A grey cover's
    // lights are tungsten. Every colour leans a little warm, like glass in this room.
    let light = |c: [f32; 3]| {
        let (h, s, _) = hsv(c);
        let lit = from_hsv(h, s.clamp(0.3, 0.82), 1.0);
        let lit = if s < 0.1 {
            mix(lit, TUNGSTEN, 0.7)
        } else {
            lit
        };
        mix(lit, TUNGSTEN, 0.12)
    };
    let accent = {
        let (h, s, v) = hsv(vivid);
        let a = from_hsv(h, s.clamp(0.25, 0.62), v.max(0.94));
        if s < 0.1 {
            mix(a, TUNGSTEN, 0.6)
        } else {
            mix(a, TUNGSTEN, 0.1)
        }
    };
    let deep = {
        let (h, s, _) = hsv(key);
        from_hsv(h, s.clamp(0.2, 0.7), 0.16)
    };

    // The brightest quarter of the artwork: the main light comes from there.
    let quarter = |x0: u32, y0: u32| {
        let mut sum = 0.0;
        for y in y0..y0 + 20 {
            for x in x0..x0 + 20 {
                let p = small.get_pixel(x, y).0;
                sum += lum([p[0] as f32, p[1] as f32, p[2] as f32]);
            }
        }
        sum
    };
    // Layouts: 0 lower left, 1 upper right, 2 left, 3 lower right.
    let quarters = [
        (quarter(0, 20), 0),
        (quarter(20, 0), 1),
        (quarter(0, 0), 2),
        (quarter(20, 20), 3),
    ];
    let layout = quarters
        .iter()
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map_or(0, |q| q.1);
    ([light(key), light(fill), accent, deep], layout)
}

/// How much brighter the room's own colours get when the music lights them.
const LIT: f32 = 2.5;
/// Where the bass, the voice and the treble light the room (0..1 across and down).
const PARTS: [(f32, f32); 3] = [(0.12, 0.95), (0.8, 0.6), (0.4, 0.0)];

/// How much of the light at a place is each part's: 1 in all, blending over most of the room, so
/// none has an edge or a place it comes from.
fn shares(x: f32, y: f32) -> [f32; 3] {
    let near = PARTS.map(|(px, py)| (-((x - px).powi(2) + (y - py).powi(2) * 0.8) / 0.16).exp());
    let all: f32 = near.iter().sum();
    near.map(|n| n / all)
}

/// The room's colours lit by a part of the music: brighter, leaning towards its own `light`, and
/// a little of that light where the cover is black, or nothing would show there.
fn lit(room: &[[f32; 3]], light: [f32; 3]) -> Vec<[f32; 3]> {
    let light = light.map(|x| x / lum(light).max(0.05));
    room.iter()
        .map(|&c| {
            let c = c.map(|x| x * LIT);
            let own = light.map(|x| x * (lum(c) + 0.03));
            mix(c, own, 0.5)
        })
        .collect()
}

/// The room's colours, one pixel of `step`, as opaque at each place as
/// `alpha` says; dithered, so their gradients don't band.
fn paint(
    room: &[[f32; 3]],
    step: u32,
    alpha: impl Fn(f32, f32) -> f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (BACK_W / step, BACK_H / step);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let mut seed = 0x2545_F491u32;
    for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let mut dot = |v: f32| (v * 255.0 + noise(&mut seed)).clamp(0.0, 255.0) as u8;
        // Never so bright that the words over it are hard to read.
        let c = room[(y * step * BACK_W + x * step) as usize];
        let [r, g, b] = c.map(|v| dot(v.min(0.56)));
        let a = alpha(x as f32 / (w - 1) as f32, y as f32 / (h - 1) as f32);
        *p = Rgba8Pixel {
            r,
            g,
            b,
            a: if a >= 1.0 { 255 } else { dot(a) },
        };
    }
    buf
}

/// The cover as a dark room's worth of soft colour, 16:9. Dark enough that white words
/// always read over it, and vignetted.
fn atmosphere(cover: Option<&RgbaImage>, colors: &[[f32; 3]; 4], layout: i32) -> Vec<[f32; 3]> {
    use image::imageops::{FilterType, blur, crop_imm, resize};
    let n = (BACK_W * BACK_H) as usize;
    let mut out: Vec<[f32; 3]> = match cover {
        Some(c) => {
            let (w, h) = c.dimensions();
            // The middle band of a square cover; a wide one (a video's) as it is.
            let band = (w * 9 / 16).clamp(1, h);
            let crop = crop_imm(c, 0, (h - band) / 2, w, band).to_image();
            let tiny = blur(&resize(&crop, 64, 36, FilterType::Triangle), 2.5);
            let soft = blur(&resize(&tiny, BACK_W, BACK_H, FilterType::Triangle), 6.0);
            soft.pixels()
                .map(|p| [0, 1, 2].map(|i| p.0[i] as f32 / 255.0))
                .collect()
        }
        None => {
            // A glow of the key colour from its corner, over the deep one.
            let (kx, ky) =
                [(0.1, 0.92), (0.92, 0.08), (0.04, 0.42), (0.9, 0.88)][layout as usize % 4];
            (0..n)
                .map(|i| {
                    let x = (i as u32 % BACK_W) as f32 / BACK_W as f32;
                    let y = (i as u32 / BACK_W) as f32 / BACK_H as f32;
                    let d = ((x - kx).powi(2) + (y - ky).powi(2) * 0.6).sqrt();
                    mix(colors[3], colors[0], (1.0 - d * 1.3).clamp(0.0, 1.0) * 0.5)
                })
                .collect()
        }
    };
    // A little richer, then down to a dim room: its average brightness about 15%, nothing
    // brighter than 50%.
    let mean = out.iter().map(|&c| lum(c)).sum::<f32>() / n as f32;
    let gain = (0.125 / mean.max(0.02)).clamp(0.25, 1.6);
    for c in &mut out {
        let l = lum(*c);
        *c = [0, 1, 2].map(|i| ((l + (c[i] - l) * 1.3) * gain).clamp(0.0, 0.5));
    }
    for (i, c) in out.iter_mut().enumerate() {
        let x = (i as u32 % BACK_W) as f32 / BACK_W as f32 - 0.5;
        let y = (i as u32 / BACK_W) as f32 / BACK_H as f32 - 0.5;
        let v = 1.0 - 0.55 * (x * x + y * y * 1.4);
        *c = c.map(|x| x * v);
    }
    out
}

/// -1..1, from a small LCG (dithering only needs it to look random).
fn noise(seed: &mut u32) -> f32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    (*seed >> 8) as f32 / (1u32 << 23) as f32 - 1.0
}

/// A soft white disc fading to nothing at its edge: each light is this, tinted and stretched.
fn glow_sprite() -> SharedPixelBuffer<Rgba8Pixel> {
    const N: u32 = 256;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(N, N);
    let mut seed = 7u32;
    for (i, p) in buf.make_mut_slice().iter_mut().enumerate() {
        let x = (i as u32 % N) as f32 / (N / 2) as f32 - 1.0;
        let y = (i as u32 / N) as f32 / (N / 2) as f32 - 1.0;
        let r2 = x * x + y * y;
        let a = (-r2 * 3.2).exp() * (1.0 - r2).max(0.0).powf(1.5);
        *p = Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: (a * 255.0 + noise(&mut seed) * 0.6).clamp(0.0, 255.0) as u8,
        };
    }
    buf
}

/// Film grain, tiled over the stage: faint specks of light and dark.
fn grain_tile() -> SharedPixelBuffer<Rgba8Pixel> {
    const N: u32 = 160;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(N, N);
    let mut seed = 99u32;
    for p in buf.make_mut_slice() {
        let v = noise(&mut seed);
        let c = if v > 0.0 { 255 } else { 0 };
        *p = Rgba8Pixel {
            r: c,
            g: c,
            b: c,
            a: (v.abs() * 9.0) as u8,
        };
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let [r, g, b] = f(x, y);
            image::Rgba([r, g, b, 255])
        })
    }

    #[test]
    fn palette_lights_from_the_bright_side() {
        // Dark blue, with a bright orange top right.
        let img = solid(120, 120, |x, y| {
            if x >= 60 && y < 60 {
                [240, 140, 40]
            } else {
                [20, 30, 90]
            }
        });
        let ([key, fill, accent, deep], layout) = palette(&img);
        assert_eq!(layout, 1);
        // Lights are bright, the shadow dark, and the two lights different hues.
        assert!(hsv(key).2 > 0.9 && hsv(fill).2 > 0.9);
        assert!(hsv(deep).2 < 0.2);
        assert!(hue_apart(hsv(key).0, hsv(fill).0) > 30.0);
        assert!(lum(accent) > 0.5);
    }

    #[test]
    fn app_accent_reads_and_keeps_off_red() {
        for rgb in [[200, 20, 20], [10, 20, 160], [30, 30, 30], [40, 200, 90]] {
            let img = solid(64, 64, |x, _| if x < 32 { rgb } else { [15, 12, 10] });
            let a = app_accent(palette(&img).0[2]);
            assert!(lum(a) >= 0.55, "{rgb:?} gave {a:?}");
            let (h, s, _) = hsv(a);
            assert!(
                s <= 0.15 || hue_apart(h, DANGER_HUE) >= 22.0,
                "{rgb:?} gave {a:?}"
            );
        }
    }

    #[test]
    fn grey_covers_light_warm() {
        let img = solid(64, 64, |x, _| {
            let v = (x * 4) as u8;
            [v, v, v]
        });
        let ([key, ..], _) = palette(&img);
        // Tungsten: red over green over blue.
        assert!(key[0] > key[1] && key[1] > key[2]);
    }

    #[test]
    fn atmosphere_stays_dark() {
        let img = solid(300, 300, |_, _| [255, 255, 255]);
        let (colors, layout) = palette(&img);
        let n = (BACK_W * BACK_H) as usize;
        let a = atmosphere(Some(&img), &colors, layout);
        assert_eq!(a.len(), n);
        assert!(a.iter().flatten().all(|&x| x <= 0.5));
        assert_eq!(atmosphere(None, &colors, layout).len(), n);
        // Lit, it's brighter, and still dark enough for white words.
        let mean = |b: &SharedPixelBuffer<Rgba8Pixel>| {
            b.as_slice().iter().map(|p| p.g as f32).sum::<f32>() / n as f32
        };
        let dim = paint(&a, 1, |_, _| 1.0);
        let lit = paint(&lit(&a, [1.0, 0.8, 0.5]), 1, |_, _| 0.5);
        assert!(mean(&lit) > mean(&dim) * 1.6);
        assert!(lit.as_slice().iter().all(|p| p.r <= 160 && p.a < 255));
    }

    #[test]
    fn light_follows_the_bass_and_finds_beats() {
        let mut l = Light::default();
        let mut s = l.step([0.0; 4], 0.033, false);
        for _ in 0..30 {
            s = l.step([0.01, 0.01, 0.01, 0.01], 0.033, false);
        }
        // A kick: the bass jumps.
        let mut beat = false;
        for k in 0..60 {
            let bass = if k % 15 == 0 { 0.2 } else { 0.01 };
            s = l.step([bass, 0.01, 0.01, 0.01], 0.033, false);
            beat |= s.pulse > 0.4;
        }
        assert!(beat);
        assert!(s.phase > 0.0);
        // With animations off, the lights hold still and don't pulse.
        let mut still = Light::default();
        let s = still.step([0.5; 4], 0.033, true);
        assert_eq!(s.phase, 0.0);
        assert_eq!(s.pulse, 0.0);
    }

    #[test]
    fn the_parts_of_the_room_add_up_to_all_of_it() {
        for (x, y) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.1, 0.9)] {
            let s = shares(x, y);
            assert!((s.iter().sum::<f32>() - 1.0).abs() < 1e-4);
        }
        // Each leads somewhere.
        assert!(shares(0.1, 0.95)[0] > 0.6);
        assert!(shares(0.9, 0.6)[1] > 0.6);
        assert!(shares(0.4, 0.0)[2] > 0.6);
    }

    /// How far the beat's light swings over the last seconds of a song that hits every half second
    /// in `band`, by `hit` over `rest`, with the other bands held at `others`.
    fn beat_swing(band: usize, hit: f32, rest: f32, others: f32) -> f32 {
        let mut l = Light::default();
        let (mut lo, mut hi) = (1.0f32, 0.0f32);
        for k in 0..600 {
            let mut raw = [others; 4];
            raw[band] = if k % 15 < 3 { hit } else { rest };
            let b = l.step(raw, 0.033, false).beat;
            if k > 450 {
                (lo, hi) = (lo.min(b), hi.max(b));
            }
        }
        hi - lo
    }

    #[test]
    fn the_beat_shows_whoever_carries_it() {
        // A kick; the same, played quietly; one in a dense, evenly loud song; and a song with
        // next to no bass, where a guitar or the drums' top keep time.
        for (band, hit, rest, others) in [
            (0, 0.3, 0.05, 0.03),
            (0, 0.03, 0.005, 0.003),
            (0, 0.3, 0.17, 0.12),
            (2, 0.1, 0.02, 0.01),
        ] {
            let s = beat_swing(band, hit, rest, others);
            assert!(s > 0.3, "band {band}, {hit} over {rest}: {s}");
        }
    }

    #[test]
    fn no_beat_no_movement() {
        assert!(beat_swing(0, 0.1, 0.1, 0.1) < 0.02);
        // A band too quiet to hear beats alone.
        assert!(beat_swing(3, 0.0004, 0.00005, 0.1) < 0.05);
    }

    #[test]
    fn a_held_bass_note_holds_its_light() {
        // Short looks at a deep note find it louder and quieter in turn, by 6 dB.
        let mut l = Light::default();
        let mut seen = Vec::new();
        for k in 0..200 {
            let bass = if k % 3 == 0 { 0.2 } else { 0.1 };
            seen.push(l.step([bass, 0.05, 0.05, 0.02], 0.033, false).low);
        }
        let late = &seen[100..];
        let (lo, hi) = late
            .iter()
            .fold((1.0f32, 0.0f32), |(a, b), &x| (a.min(x), b.max(x)));
        assert!(hi - lo < 0.15 && lo > 0.5, "{lo} to {hi}");
    }

    #[test]
    fn a_beat_no_one_hears_is_not_shown() {
        // The same jump in the bass, alone and under a loud voice.
        let strongest = |voice: f32| {
            let mut l = Light::default();
            let mut top = 0.0f32;
            for k in 0..150 {
                let bass = if k % 15 == 0 { 0.05 } else { 0.01 };
                let s = l.step([bass, 0.01, voice, 0.01], 0.033, false);
                if k > 60 {
                    top = top.max(s.pulse);
                }
            }
            top
        };
        assert!(strongest(0.01) > 0.4, "{}", strongest(0.01));
        assert!(strongest(0.3) < 0.02, "{}", strongest(0.3));
    }

    #[test]
    fn bass_voice_and_treble_have_lights_of_their_own() {
        // All four play, then only one of them goes on.
        let after = |band: usize| {
            let mut l = Light::default();
            for _ in 0..60 {
                l.step([0.2; 4], 0.033, false);
            }
            let mut raw = [0.002; 4];
            raw[band] = 0.2;
            let mut s = StageLight::default();
            for _ in 0..90 {
                s = l.step(raw, 0.033, false);
            }
            [s.low, s.voice, s.high]
        };
        for band in 0..4 {
            let lights = after(band);
            for (i, x) in [0, 2, 3].into_iter().zip(lights) {
                assert_eq!(x > 0.5, i == band, "{band}: {lights:?}");
            }
        }
    }

    #[test]
    fn a_chorus_lifts_the_room_whatever_the_volume_of_the_song() {
        for level in [0.3, 0.01] {
            let mut l = Light::default();
            let mut play = |gain: f32, secs: f32| {
                let mut s = StageLight::default();
                for _ in 0..(secs * 30.0) as u32 {
                    s = l.step([level * gain; 4], 1.0 / 30.0, false);
                }
                s.loud
            };
            let verse = play(1.0, 20.0);
            let chorus = play(2.0, 6.0);
            let again = play(1.0, 14.0);
            assert!(verse < 0.1, "verse {verse}");
            assert!(chorus > 0.8, "chorus {chorus}");
            assert!(again < 0.2, "verse again {again}");
        }
    }

    #[test]
    fn a_gap_is_not_a_quiet_part() {
        let mut l = Light::default();
        for _ in 0..600 {
            l.step([0.1; 4], 0.033, false);
        }
        for _ in 0..90 {
            l.step([0.0; 4], 0.033, false);
        }
        let mut s = StageLight::default();
        for _ in 0..60 {
            s = l.step([0.1; 4], 0.033, false);
        }
        assert!(s.loud < 0.1, "{}", s.loud);
    }
}
