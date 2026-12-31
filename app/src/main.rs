//! Ember: one window, the audio engine, and the music service signed in to.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod account;
mod albums;
mod discord;
mod ear;
mod edits;
mod genres;
mod here;
mod images;
mod import;
mod library;
mod listen;
mod logos;
mod lyric_view;
mod menus;
mod nav;
mod output;
mod pages;
#[cfg(windows)]
#[path = "win.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod platform;
mod playback;
mod queue_view;
mod radio;
#[cfg(debug_assertions)]
mod rehearsal;
mod rows;
mod search;
mod settings;
mod stage;
mod stats;
mod suggest;
mod toast;
mod update;
mod video;
mod workers;

use images::Images;
use music_core::audio::{Engine, Event};
use music_core::lyrics;
use music_core::player::{Player, Repeat};
use music_core::service::{Client, LIKED, Service};
use music_core::yt::model::*;
use music_core::yt::{self, Resolver, Session};
use output::Output;
use pages::{Block, Extra, HeroPlay, Loaded, More};
use platform::Remote;
use settings::{SavedQueue, Settings};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

slint::include_modules!();

/// Sizes artwork is shown at, in logical pixels.
const BAR_ART: f32 = 52.0;
const SIDEBAR_ART: f32 = 18.0;
const ACCOUNT_ART: f32 = 28.0;
const QUEUE_ART: f32 = 36.0;
const COLLECTION_ART: f32 = 44.0;
const HEADER_ART: f32 = 300.0;
const CARD_ART: f32 = 200.0;
/// Logos are fetched up to twice this wide.
const LOGO_ART: u32 = 420;
/// The banner is blurred from a small copy of the cover, in physical pixels.
const BANNER_SOURCE: u32 = 226;

/// How long a page seen is shown again at once (while it's fetched again), and how many are kept.
const PAGE_KEPT: Duration = Duration::from_secs(20 * 60);
const PAGES_KEPT: usize = 40;

/// A page's key among those kept.
fn page_key(r: &Route) -> String {
    format!("{:?}|{}", r.kind, r.id)
}

#[derive(Clone, PartialEq)]
struct Route {
    kind: PageKind,
    id: String,
    title: String,
}

/// What a row of the page list is.
enum RowRef {
    /// A placeholder while the page loads.
    Skeleton,
    Header,
    Title,
    Footer,
    /// A heading over tracks, maybe with "See all".
    Heading(Option<BrowseRef>),
    /// Column titles over a track list.
    Columns,
    /// A song's lyrics and credits, by its video id.
    Details(String),
    /// A track, by its index in `page_tracks`.
    Track(usize),
    /// A shelf of cards, maybe with "See all".
    Shelf(Vec<Item>, Option<BrowseRef>),
    /// A grid line, by the index of its first card in `grid`.
    Grid(usize),
}

/// What the open right-click menu acts on.
enum MenuTarget {
    /// A track on the page: its index in `page_tracks`, and its row.
    Track(usize, usize),
    /// A queue position (and `menu_queue_id`, the song there when the menu opened).
    Queue(usize),
    /// A sidebar playlist, by id.
    Playlist(String),
    /// Confirming a playlist's deletion, by id.
    DeletePlaylist(String),
    /// Choosing between a song's artists.
    Artists,
    /// Choosing a playlist to add these songs to.
    AddTo(Vec<String>),
    /// A card's album, playlist, artist or song.
    Card(Box<Item>),
}

/// What to do with the tracks of something that isn't on the page yet.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Play,
    Shuffle,
    Next,
    Queue,
}

/// A queue YouTube's radio fills: the song it grows from and the choices it offers.
struct Autoplay {
    seed: String,
    chips: Vec<Chip>,
    picked: usize,
    /// The `play_seq` of the request in flight: an older one arriving later is dropped.
    seq: u64,
}

struct App {
    ui: slint::Weak<AppWindow>,
    hwnd: Option<platform::Window>,
    client: Arc<Client>,
    /// The services other than YouTube Music, for signing in to them.
    spotify: Arc<spotify::Spotify>,
    apple: Arc<apple::Apple>,
    signing_in: account::SigningIn,
    player: Player<Output>,
    media: Option<platform::Media>,
    settings: Settings,
    images: Images,
    /// Everything we know about tracks in the queue, by video id.
    known: HashMap<String, Track>,
    /// The queue is a radio growing from this song, with YouTube's choices for it.
    autoplay: Option<Autoplay>,

    history: Vec<Route>,
    /// Where each page in `history` was scrolled to when it was left, and where the one being
    /// opened by Back/Forward goes back to once its rows are in.
    scrolls: HashMap<usize, f32>,
    scroll_wanted: Option<f32>,
    at: usize,
    /// Bumped on every navigation, so late results for an old page are dropped.
    generation: u64,
    page_tracks: Vec<Track>,
    /// Tracks in one group play together: 0 is the page's own list, then each headed list.
    page_groups: Vec<usize>,
    page_rows: rows::PageRows,
    /// What each of `page_rows` is.
    rows: Vec<RowRef>,
    /// The row of the page's first own track, and how many it has.
    tracks_at: usize,
    main_len: usize,
    /// The card grid, which is always last, from row `grid_at`; laid out for (columns, cards).
    grid: Vec<Item>,
    /// Headings in the grid: the index of the card each one goes before (the Albums page,
    /// grouped).
    grid_heads: Vec<(usize, String)>,
    /// The Albums page's albums in the library's own order, which `grid` holds sorted.
    albums: Vec<Item>,
    /// Which page rows (and cards in them) show each artwork URL, so an arriving picture
    /// doesn't walk the whole page; rebuilt when its key (what it was built from) goes stale.
    art_index: HashMap<String, Vec<(usize, Option<usize>)>>,
    art_index_key: (u64, usize, usize, usize, Option<u32>, u32),
    grid_at: usize,
    grid_laid: (usize, usize),
    columns: usize,
    more: Option<More>,
    loading_more: bool,
    /// The page ends with "237 tracks, 14 hours 3 minutes".
    summary: bool,
    /// The songs recommended under a playlist.
    suggested: suggest::Suggested,
    /// The banner, which is the list's first row.
    header: Option<pages::Header>,
    /// The artist's logo on the banner, once found.
    logo_url: Option<String>,
    menu: Option<MenuTarget>,
    /// The song a queue row's menu was opened on.
    menu_queue_id: Option<String>,
    /// The song "Edit song info" is open for.
    editing: Option<Track>,
    /// The artists the open menu's "Go to" entries lead to.
    menu_artists: Vec<Named>,
    /// Where the menu opened, for a second menu in its place.
    menu_at: slint::LogicalPosition,
    /// Play counts looked up for rows that don't carry one: video id → (count, unix time).
    plays: HashMap<String, (u64, u64)>,
    plays_asked: std::collections::HashSet<String>,
    /// Songs whose stats are wanted once scrolling settles (newest last), how many requests are
    /// out, and the settle timer: a fast scroll past hundreds of rows asks for none of them.
    stats_queue: std::collections::VecDeque<String>,
    stats_in_flight: usize,
    stats_timer: Timer,
    /// Bumped by every "play this": an older click's tracks arriving late don't replace it.
    play_seq: u64,
    /// Pages seen lately (by [`page_key`]), shown at once when opened again, then fetched again
    /// to catch changes.
    page_cache: HashMap<String, (Loaded, std::time::Instant)>,
    /// What was clicked to open the page: its banner shows before the page arrives.
    opened_from: Option<Item>,
    /// More of the page was loaded below: it isn't laid out again when it changes.
    extended: bool,
    /// Song lengths the player told us, for lists that leave them out.
    lengths: HashMap<String, u64>,

    queue_rows: Rc<VecModel<TrackRow>>,
    queue_ids: Vec<String>,
    /// Play-order position of the queue panel's first row (the song after the current one).
    queue_from: usize,
    /// The playing song's lyrics (empty while they load) and where the singing is.
    lyrics: Option<lyric_view::Follow>,
    playlists: Vec<PlaylistCard>,
    /// Your playlists hidden from the sidebar (Settings lists them).
    hidden_lists: Vec<PlaylistCard>,
    /// Songs for the playlist being named in the sidebar.
    naming_ids: Vec<String>,
    /// Bumped each time the sidebar's playlists are asked for: only the latest answer shows.
    playlists_seq: u64,
    /// Playlists just saved to (`Some`) or removed from (`None`) your library, shown so until
    /// YouTube's list (which lags a little) agrees.
    library_wish: Vec<(String, Option<PlaylistCard>)>,
    playlist_rows: Rc<VecModel<SidebarPlaylist>>,
    account: Option<Account>,
    /// Bumped when the account in use changes: what was asked for the one before is ignored.
    account_seq: u64,
    /// The sign-in browser is renewing a session YouTube turned away.
    renewing: bool,
    /// Bumped on signing in to or out of YouTube Music: a renewal finishing after is ignored.
    renew_seq: u64,

    /// Seek to this once the restored track starts.
    resume_at: Option<u64>,
    minimized: bool,
    /// The display scale artwork was last asked for at, and whether it has changed since the
    /// visible artwork was.
    art_scale: Cell<(f32, bool)>,
    /// A pause (`false`) or resume (`true`) asked of the engine and when, shown until it's taken.
    toggled: Option<(bool, std::time::Instant)>,
    /// Runs while skips come quickly; when it ends, the song they stopped at plays.
    skip_timer: Timer,
    /// Skips moved past songs without playing them (see [`App::skip`]).
    skip_pending: bool,
    /// What the media flyout and taskbar were last told (playing or not); `None` after a new
    /// song, so the next tick tells them again.
    reported_playing: Option<bool>,
    /// The flyout's timeline was last set at this second of the song (and for this length).
    reported_timeline: (u64, u64),
    /// Since when the current song has had no audible position (see [`App::tick`]).
    waiting_since: Option<std::time::Instant>,
    /// Reads the band levels for the visualizer while playing (about 30 times a second).
    meter_timer: Timer,
    /// Meter ticks so far: the clock moves every 8th, levels every 2nd (see [`App::meter_tick`]).
    meter_ticks: u32,
    /// Per band: the recent peak (for scale) and the shown level.
    meter: [(f32, f32); 4],
    levels: Rc<VecModel<f32>>,
    save_timer: Timer,
    plays_timer: Timer,
    /// Sizes the page list waits to lay out at (see [`App::page_metrics`]).
    metrics: Option<rows::Metrics>,
    metrics_timer: Timer,
    /// Listen Along, while in a session.
    together: Option<listen::Session>,
    together_timer: Timer,
    toast: toast::Toast,
    /// The song playing and its length, until it's been heard long enough to count as played.
    play_report: Option<(String, Option<u64>)>,
    /// What you've listened to in Ember (see `stats`), shared with the worker that builds the
    /// Artists page.
    listens: Arc<stats::Log>,
    /// How long of the song playing has been heard so far, for the log.
    hearing: Option<playback::Hearing>,
    /// Lyrics were shown this session (see [`App::lyrics_wanted`]).
    lyrics_opened: bool,
    /// A song without lyrics moved the panel from Lyrics to the queue; the next song with lyrics
    /// moves it back (unless the panel was changed by hand since).
    lyrics_moved_aside: bool,
    accent: stage::Accent,
    /// A request failed on the network; `offline_timer` checks until one gets through.
    offline: bool,
    offline_timer: Timer,
    /// The stage (the song full screen), and what it needs while it's up.
    stage: stage::Stage,
    search: search::Field,
    import: import::Import,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// The page on screen (its generation), for workers to drop look-ups for pages since left.
static PAGE: AtomicU64 = AtomicU64::new(0);

/// Runs `f` with the app state (UI thread only).
fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.borrow_mut().as_mut().map(f))
}

struct WebSolver(signin::Solver);

impl music_core::yt::JsSolver for WebSolver {
    fn bg_snapshot(
        &self,
        interpreter_js: &str,
        program: &str,
        global_name: &str,
    ) -> music_core::Result<String> {
        self.0
            .bg_snapshot(interpreter_js, program, global_name)
            .map_err(music_core::Error::Net)
    }

    fn bg_mint(&self, integrity_token: &str, content_binding: &str) -> music_core::Result<String> {
        self.0
            .bg_mint(integrity_token, content_binding)
            .map_err(music_core::Error::Net)
    }

    fn load_player(&self, player_id: &str, base_js: &str) -> music_core::Result<()> {
        self.0
            .load_player(player_id, base_js)
            .map_err(music_core::Error::Net)
    }

    fn decipher(
        &self,
        player_id: &str,
        sigs: &[String],
        ns: &[String],
    ) -> music_core::Result<(Vec<String>, Vec<String>)> {
        self.0
            .decipher(player_id, sigs, ns)
            .map_err(music_core::Error::Net)
    }
}

fn main() {
    #[cfg(debug_assertions)]
    if let Ok(role) = std::env::var("EMBER_REHEARSE") {
        return rehearsal::run(&role);
    }
    let restarted = std::env::args().any(|a| a == update::RESTARTED);
    let show = || {
        let _ = slint::invoke_from_event_loop(|| {
            // Outside `with`: showing the window sends it messages at once.
            if let Some(h) = with(|a| a.hwnd).flatten() {
                platform::show_window(h);
            }
        });
    };
    if !platform::only_one(restarted, show) {
        return;
    }
    logger::init();
    platform::dpi_aware();
    log::info!("starting {}", env!("CARGO_PKG_VERSION"));
    let settings = Settings::load();
    let youtube = Arc::new(yt::Client::from_disk());
    let deck = |kind| Arc::new(deck::Deck::new(kind, account::players_dir()));
    let decks = [deck(&spotify::PLAYER), deck(&apple::PLAYER)];
    let spotify = spotify::Spotify::from_disk(decks[0].clone());
    let apple = apple::Apple::from_disk(decks[1].clone());
    let client = Arc::new(Client::new(
        youtube.clone(),
        spotify.clone(),
        apple.clone(),
        settings.service,
    ));
    let solver = Arc::new(WebSolver(signin::Solver::new(
        music_core::paths::cache_dir(),
    )));
    let resolver = Arc::new(Resolver::new().with_client(youtube).with_solver(solver));
    video::init(resolver.clone());
    let engine = match Engine::new(resolver, spotify.clone()) {
        Ok(e) => e,
        Err(e) => {
            log::error!("audio: {e}");
            return;
        }
    };
    let ui = AppWindow::new().expect("window");
    ui.window().set_size(slint::LogicalSize::new(
        settings.window.0,
        settings.window.1,
    ));

    let app = new_app(
        &ui,
        client,
        (spotify, apple),
        Output::new(engine, decks),
        settings,
    );
    APP.with(|a| *a.borrow_mut() = Some(app));

    wire(&ui);
    with(|a| a.start());
    forward_engine_events();
    workers::spawn(images::prune_disk);
    update::clean_up();
    update::watch(update::show);
    // Browser profiles hold Google cookies: only the one kept to renew a stored session stays
    // (crashed sign-ins and earlier versions leave others).
    let signed_in = with(|a| a.client.yt.signed_in()).unwrap_or(false);
    workers::spawn(move || match signed_in {
        true => signin::clean_up(&webview_dir()),
        false => signin::forget(&webview_dir()),
    });

    // Window handle work needs the native window, which exists once the event loop runs.
    let _ = slint::invoke_from_event_loop(|| {
        with(|a| a.attach_window());
    });
    ui.run().expect("event loop");
    with(|a| a.shutdown());
    // Drop the app (and the engine's threads) here, not during thread-local teardown.
    let app = APP.with(|a| a.borrow_mut().take());
    drop(app);
    if update::RESTART.load(std::sync::atomic::Ordering::Relaxed) {
        update::restart();
    }
}

/// The app as it starts, nothing loaded yet.
fn new_app(
    ui: &AppWindow,
    client: Arc<Client>,
    (spotify, apple): (Arc<spotify::Spotify>, Arc<apple::Apple>),
    output: Output,
    settings: Settings,
) -> App {
    App {
        ui: ui.as_weak(),
        hwnd: None,
        client,
        spotify,
        apple,
        signing_in: Default::default(),
        player: Player::new(output),
        media: None,
        settings,
        images: Images::new(),
        known: HashMap::new(),
        history: Vec::new(),
        scrolls: HashMap::new(),
        scroll_wanted: None,
        at: 0,
        generation: 0,
        art_index: HashMap::new(),
        art_index_key: Default::default(),
        page_tracks: Vec::new(),
        page_groups: Vec::new(),
        page_rows: rows::PageRows::new(),
        rows: Vec::new(),
        tracks_at: 0,
        main_len: 0,
        grid: Vec::new(),
        grid_heads: Vec::new(),
        albums: Vec::new(),
        grid_at: 0,
        grid_laid: (0, 0),
        columns: 5,
        more: None,
        loading_more: false,
        summary: false,
        suggested: Default::default(),
        header: None,
        logo_url: None,
        menu: None,
        menu_queue_id: None,
        editing: None,
        menu_artists: Vec::new(),
        menu_at: Default::default(),
        autoplay: None,
        plays: settings::load_plays(),
        plays_asked: Default::default(),
        stats_queue: Default::default(),
        stats_in_flight: 0,
        stats_timer: Timer::default(),
        play_seq: 0,
        playlists_seq: 0,
        account_seq: 0,
        renewing: false,
        renew_seq: 0,
        library_wish: Vec::new(),
        page_cache: HashMap::new(),
        opened_from: None,
        extended: false,
        lengths: HashMap::new(),
        queue_rows: Rc::new(VecModel::default()),
        queue_ids: Vec::new(),
        queue_from: 0,
        lyrics: None,
        playlists: Vec::new(),
        hidden_lists: Vec::new(),
        naming_ids: Vec::new(),
        playlist_rows: Rc::new(VecModel::default()),
        account: None,
        resume_at: None,
        minimized: false,
        art_scale: Cell::new((1.0, false)),
        toggled: None,
        skip_timer: Timer::default(),
        skip_pending: false,
        waiting_since: None,
        reported_playing: None,
        reported_timeline: (u64::MAX, 0),
        together: None,
        together_timer: Timer::default(),
        meter_timer: Timer::default(),
        meter_ticks: 0,
        meter: [(0.0, 0.0); 4],
        levels: Rc::new(VecModel::from(vec![0.0; 4])),
        save_timer: Timer::default(),
        plays_timer: Timer::default(),
        metrics: None,
        metrics_timer: Timer::default(),
        toast: Default::default(),
        play_report: None,
        listens: Default::default(),
        hearing: None,
        lyrics_opened: false,
        lyrics_moved_aside: false,
        accent: Default::default(),
        offline: false,
        offline_timer: Timer::default(),
        stage: Default::default(),
        search: Default::default(),
        import: Default::default(),
    }
}

fn forward_engine_events() {
    let all = with(|a| {
        let o = &a.player.engine;
        let [spotify, apple] = o.decks();
        [
            o.events().clone(),
            spotify.events().clone(),
            apple.events().clone(),
        ]
    });
    for rx in all.expect("app") {
        std::thread::Builder::new()
            .name("engine-events".into())
            .spawn(move || {
                for e in rx {
                    let _ = slint::invoke_from_event_loop(move || {
                        with(|a| a.on_engine(e));
                    });
                }
            })
            .expect("spawn");
    }
}

/// Connects every UI callback to the app.
fn wire(ui: &AppWindow) {
    let g = ui.global::<Ui>();
    toast::wire(&g);
    g.on_retry_page(|| {
        with(|a| a.reload());
    });
    g.on_navigate(|kind, id, title| {
        with(|a| {
            a.navigate(Route {
                kind,
                id: id.into(),
                title: title.into(),
            })
        });
    });
    g.on_back(|| {
        with(|a| a.go(-1));
    });
    g.on_forward(|| {
        with(|a| a.go(1));
    });
    g.on_search(|q| {
        with(|a| a.search_for(&q));
    });
    g.on_search_typed(|q| {
        with(|a| a.search_typed(&q));
    });
    g.on_suggestion_picked(|i| {
        with(|a| a.suggestion_picked(i.max(0) as usize));
    });
    g.on_suggestion_removed(|i| {
        with(|a| a.suggestion_removed(i.max(0) as usize));
    });
    g.on_sign_in(|service, id| {
        with(|a| a.sign_in_with(service, &id));
    });
    g.on_sign_in_cancel(|| {
        with(|a| a.sign_in_cancel());
    });
    g.on_copy_redirect(|| {
        with(|a| {
            if let Some(h) = a.hwnd {
                platform::copy_text(h, spotify::REDIRECT);
            }
        });
    });
    g.on_open_spotify_dashboard(|| platform::open_url(spotify::DASHBOARD));
    g.on_context(|what, row, id, at| {
        with(|a| a.context(&what, row.max(0) as usize, id.to_string(), at));
    });
    g.on_toggle_saved(|| {
        with(|a| a.toggle_saved());
    });
    g.on_toggle_follow(|| {
        with(|a| a.toggle_follow());
    });
    g.on_open_artist(|row, at| {
        with(|a| a.open_artist(row, at));
    });
    g.on_menu_chosen(|choice| {
        with(|a| a.menu_chosen(&choice));
    });
    g.on_sign_out(|service| {
        with(|a| a.sign_out(service));
    });
    g.on_restart_to_update(|| {
        update::RESTART.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = slint::quit_event_loop();
    });
    g.on_np_open(|what| {
        with(|a| a.np_open(&what));
    });
    g.on_check_updates(|| update::check_now(update::show));
    update::wire(&g);
    g.on_clear_cache(|| {
        workers::run(
            || {
                clear_dir(&music_core::paths::cache_dir());
                dir_size(&music_core::paths::cache_dir())
            },
            |size| {
                with(|a| a.ui().global::<Ui>().set_cache_size(fmt_bytes(size).into()));
            },
        );
    });
    g.on_together_opened(|| {
        with(|a| a.together_opened());
    });
    g.on_together_start(|| {
        with(|a| a.together_start());
    });
    g.on_together_join(|code| {
        with(|a| a.together_join(&code));
    });
    g.on_together_copy(|| {
        with(|a| a.together_copy());
    });
    g.on_together_leave(|| {
        with(|a| a.together_leave(""));
    });
    g.on_together_resync(|| {
        with(|a| a.together_resync());
    });
    g.on_together_name_changed(|name| {
        with(|a| {
            a.settings.together_name = name.trim().to_string();
            a.save_later();
        });
    });
    g.on_move_playlist(|from, to| {
        with(|a| a.move_playlist(from.max(0) as usize, to.max(0) as usize));
    });
    g.on_unhide_playlist(|id| {
        with(|a| {
            a.settings
                .hidden_playlists
                .retain(|h| h.as_str() != id.as_str());
            a.settings.save();
            a.forget_pages(PageKind::AllPlaylists);
            a.load_playlists();
        });
    });
    g.on_lyrics_third_party_changed(|on| {
        pages::THIRD_PARTY_LYRICS.store(on, std::sync::atomic::Ordering::Relaxed);
        with(|a| {
            a.settings.lyrics_third_party = on;
            a.save_later();
        });
    });
    g.on_discord_changed(|on| {
        discord::set_enabled(on);
        with(|a| {
            a.settings.discord = on;
            a.save_later();
            a.tick();
        });
    });
    g.on_song_accent_changed(|on| {
        with(|a| {
            a.settings.song_accent = on;
            a.save_later();
            a.light_song();
        });
    });
    g.on_listening_history_changed(|on| {
        with(|a| {
            a.settings.listening_history = on;
            if !on {
                a.hearing = None;
            }
            a.forget_pages(PageKind::Artists);
            a.save_later();
        });
    });
    g.on_clear_history(|| {
        with(|a| {
            a.listens = Arc::new(stats::Log::on(a.client.service()));
            stats::Log::clear();
            a.settings.recent_searches.clear();
            a.save_later();
            a.forget_pages(PageKind::Artists);
        });
    });
    g.on_open_data_folder(|| {
        platform::open_folder(&music_core::paths::config_dir());
    });
    g.on_create_playlist(|name| {
        with(|a| a.create_playlist(name.to_string()));
    });
    g.on_edit_save(|title, artists, channel| {
        with(|a| a.edit_saved(title.to_string(), artists.to_string(), channel));
    });
    g.on_edit_reset(|| {
        with(|a| a.edit_reset());
    });
    import::wire(&g);
    g.on_new_playlist(|| {
        with(|a| a.new_playlist(Vec::new()));
    });
    g.on_rename(|name| {
        with(|a| a.rename_playlist(name.to_string()));
    });
    g.on_album_sort_picked(|i| {
        with(|a| a.album_sort_picked(i as usize));
    });
    g.on_autoplay_chip(|i| {
        with(|a| a.autoplay_chip(i as usize));
    });
    g.on_radio_from_current(|| {
        with(|a| {
            let current = a.player.current().and_then(|id| a.known.get(id)).cloned();
            if let Some(t) = current {
                a.autoplay_from(t, None);
            }
        });
    });
    g.on_play_tracks(|i| {
        with(|a| a.play_page(i));
    });
    g.on_open_album(|i| {
        with(|a| a.open_album(i.max(0) as usize));
    });
    g.on_track_move(|from, to| {
        with(|a| a.track_move(from.max(0) as usize, to.max(0) as usize));
    });
    g.on_page_metrics(|banner_h, grid_card, view_h, view_w| {
        with(|a| {
            let ui = a.ui();
            let g = ui.global::<Ui>();
            a.page_metrics(rows::Metrics {
                banner_h,
                grid_card,
                shelf_card: 176.0,
                view_h,
                view_w,
                playable: g.get_page().playable,
                video: g.get_video_on(),
            })
        });
    });
    g.on_page_scrolled(|top| {
        with(|a| a.page_rows.scrolled(top));
    });
    g.on_row_measured(|i, h| {
        with(|a| a.page_rows.set_measured(i.max(0) as usize, h));
    });
    g.on_near_end(|| {
        with(|a| a.load_more());
    });
    g.on_row_shown(|list, i| {
        with(|a| a.row_shown(list, i as usize));
    });
    g.on_columns_changed(|n| {
        with(|a| a.columns_changed(n.max(1) as usize));
    });
    g.on_card_clicked(|row, i| {
        with(|a| a.card_clicked(row.max(0) as usize, i.max(0) as usize));
    });
    g.on_card_play(|row, i| {
        with(|a| a.card_play(row.max(0) as usize, i.max(0) as usize));
    });
    g.on_card_shown(|row, i| {
        with(|a| a.card_shown(row.max(0) as usize, i.max(0) as usize));
    });
    g.on_suggestion_add(|row| {
        with(|a| a.suggestion_add(row.max(0) as usize));
    });
    g.on_suggestions_refresh(|| {
        with(|a| a.suggestions_refresh());
    });
    g.on_see_all(|row| {
        with(|a| a.see_all(row.max(0) as usize));
    });
    g.on_play_pause(|| {
        with(|a| a.play_pause());
    });
    g.on_next(|| {
        with(|a| a.skip(1));
    });
    g.on_previous(|| {
        with(|a| a.skip(-1));
    });
    g.on_seek(|ms| {
        with(|a| a.seek(ms.max(0) as u64));
    });
    g.on_set_volume(|v| {
        with(|a| a.set_volume(v));
    });
    g.on_toggle_shuffle(|| {
        with(|a| {
            let on = !a.player.shuffle();
            if !a.ask_host(listen::Req::Shuffle(on)) {
                a.player.set_shuffle(on);
                a.queue_changed();
            }
        });
    });
    g.on_cycle_repeat(|| {
        with(|a| {
            let r = match a.player.repeat {
                Repeat::Off => Repeat::All,
                Repeat::All => Repeat::One,
                Repeat::One => Repeat::Off,
            };
            let code = match r {
                Repeat::Off => 0,
                Repeat::All => 1,
                Repeat::One => 2,
            };
            if !a.ask_host(listen::Req::Repeat(code)) {
                a.player.set_repeat(r);
                a.queue_changed();
            }
        });
    });
    g.on_toggle_like(|| {
        with(|a| a.toggle_like());
    });
    g.on_panel_changed(|| {
        with(|a| a.panel_changed());
    });
    g.on_queue_jump(|i| {
        with(|a| {
            let pos = a.queue_from + i as usize;
            if !a.ask_host(listen::Req::Jump(pos)) {
                a.cancel_skip();
                a.player.jump(pos);
            }
        });
    });
    g.on_queue_remove(|i| {
        with(|a| {
            let pos = a.queue_from + i as usize;
            if !a.ask_host(listen::Req::Remove(pos)) {
                a.player.remove(pos);
                a.queue_changed();
            }
        });
    });
    g.on_queue_move(|from, to| {
        with(|a| {
            let (from, to) = (a.queue_from + from as usize, a.queue_from + to as usize);
            if !a.ask_host(listen::Req::Move(from, to)) {
                a.player.move_item(from, to);
                a.queue_changed();
            }
        });
    });
    g.on_eq_toggle(|| {
        with(|a| {
            a.settings.eq.enabled = !a.settings.eq.enabled;
            a.eq_changed();
        });
    });
    g.on_eq_set(|band, gain| {
        with(|a| {
            if let Some(g) = a.settings.eq.gains.get_mut(band as usize) {
                *g = gain;
            }
            a.settings.eq.enabled = true;
            a.settings.eq_preset.clear();
            a.eq_changed();
        });
    });
    g.on_eq_choose(|name| {
        with(|a| {
            if let Some(gains) = music_core::audio::EqSettings::preset(&name.to_lowercase()) {
                a.settings.eq.gains = gains;
                a.settings.eq.enabled = name != "Flat";
                a.settings.eq_preset = name.to_string();
                a.eq_changed();
            }
        });
    });
    g.on_stage_toggle(|| {
        with(|a| a.stage_toggle());
    });
    g.on_stage_next_display(|| {
        with(|a| a.stage_next_display());
    });
    g.on_sidebar_changed(|| {
        with(|a| {
            a.settings.sidebar_collapsed = a.ui().global::<Ui>().get_sidebar_collapsed();
            a.save_later();
        });
    });
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window")
    }

    fn scale(&self) -> f32 {
        self.ui().window().scale_factor()
    }

    fn px(&self, logical: f32) -> u32 {
        let scale = self.scale();
        if self.art_scale.get().0 != scale {
            self.art_scale.set((scale, true));
        }
        (logical * scale).ceil() as u32
    }

    fn start(&mut self) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_tracks(self.page_rows.model());
        g.set_app_version(env!("CARGO_PKG_VERSION").into());
        let weak = ui.as_weak();
        self.page_rows.on_size(move |h, n| {
            if let Some(ui) = weak.upgrade() {
                let g = ui.global::<Ui>();
                g.set_page_height(h);
                g.set_page_count(n as i32);
            }
        });
        g.set_queue(ModelRc::from(self.queue_rows.clone()));
        g.set_playlists(ModelRc::from(self.playlist_rows.clone()));
        g.set_volume(self.settings.volume);
        g.set_sidebar_collapsed(self.settings.sidebar_collapsed);
        g.set_lyrics_third_party(self.settings.lyrics_third_party);
        g.set_listening_history(self.settings.listening_history);
        pages::THIRD_PARTY_LYRICS.store(
            self.settings.lyrics_third_party,
            std::sync::atomic::Ordering::Relaxed,
        );
        g.set_discord(self.settings.discord);
        g.set_song_accent(self.settings.song_accent);
        self.room_start();
        discord::set_enabled(self.settings.discord);
        g.set_panel_open(self.settings.panel_open);
        g.set_panel_tab(self.settings.panel_tab);
        g.set_album_sorts(ModelRc::new(VecModel::from(
            albums::SORTS
                .iter()
                .map(|(_, l)| SharedString::from(*l))
                .collect::<Vec<_>>(),
        )));
        g.set_album_sort(self.album_sort_index());
        self.set_volume(self.settings.volume);
        self.eq_changed();

        self.use_service(self.settings.service);
        self.restore_queue(SavedQueue::load());
        self.account_changed();
        self.navigate(Route {
            kind: PageKind::Home,
            id: String::new(),
            title: "Home".into(),
        });
    }

    /// Takes up a queue where it was left, not playing yet.
    pub(crate) fn restore_queue(&mut self, q: SavedQueue) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        let service = self.client.service();
        let ours =
            |t: &Track| radio::is_station(&t.video_id) || Service::of(&t.video_id) == service;
        if !q.tracks.is_empty() && q.tracks.iter().all(ours) {
            // The order it had, not one shuffled since.
            self.player.set_shuffle(false);
            let ids: Vec<String> = q.tracks.iter().map(|t| t.video_id.clone()).collect();
            for t in q.tracks {
                self.known
                    .insert(t.video_id.clone(), crate::edits::applied(t));
            }
            // Shuffled: the queue's own order back from where each song came from, so it plays
            // on in the same order and shuffle off goes back to the one before.
            let mut queue = vec![String::new(); ids.len()];
            let exact = q.shuffle
                && q.shuffled_from.len() == ids.len()
                && q.shuffled_from.iter().all(|&i| i < ids.len())
                && {
                    for (k, &i) in q.shuffled_from.iter().enumerate() {
                        queue[i] = ids[k].clone();
                    }
                    self.player
                        .restore_shuffled(queue, q.shuffled_from.clone(), q.at)
                };
            if !exact {
                self.player.restore(ids, q.at);
                if q.shuffle {
                    self.player.set_shuffle(true);
                }
            }
            self.player.set_repeat(q.repeat);
            self.resume_at = Some(q.position_ms);
            // Still a radio: its choices show, and it isn't started again from scratch.
            self.autoplay = q.autoplay.map(|(seed, chips, picked)| Autoplay {
                seed,
                chips,
                picked,
                seq: 0,
            });
            self.show_autoplay();
            self.queue_changed();
            self.show_now_playing(false);
            // The panel showing lyrics shows the restored song's, not an empty page.
            if self.lyrics_wanted() {
                self.lyrics_for_current();
            }
        } else {
            g.set_lyrics_note("Play something to see its lyrics here.".into());
        }
    }

    fn attach_window(&mut self) {
        use raw_window_handle::HasWindowHandle;
        let ui = self.ui();
        // The shortcuts (F11 and the rest) have the keys from the start; focus given before the
        // window existed doesn't hold.
        ui.invoke_focus_keys();
        let handle = ui.window().window_handle();
        let Ok(h) = handle.window_handle() else {
            return;
        };
        let Some(hwnd) = platform::window_of(h.as_raw()) else {
            return;
        };
        self.hwnd = Some(hwnd);
        log::info!("window {:#x}", hwnd.0 as usize);
        platform::dark_title_bar(hwnd);
        // Where it was, or (a first start, or an older version's size only) where Windows put
        // it, moved and shrunk to fit the screen.
        if let Some((x, y, w, h, maximized)) =
            self.settings.place.or_else(|| platform::placement(hwnd))
        {
            platform::place(hwnd, x, y, w, h, maximized);
        }
        platform::install(hwnd, |r| {
            with(|a| a.remote(r));
        });
        match platform::Media::new(hwnd) {
            Ok(m) => self.media = Some(m),
            Err(e) => log::warn!("media controls unavailable: {e}"),
        }
        self.show_now_playing(false);
    }

    fn shutdown(&mut self) {
        // Back to the window first: its place is what's remembered.
        self.stage_close();
        self.finish_hearing();
        // A change waiting on its toast's Undo goes through.
        self.close_toast();
        workers::finish_ordered(Duration::from_secs(3));
        let size = self.ui().window().size().to_logical(self.scale());
        self.settings.window = (size.width, size.height);
        if let Some(h) = self.hwnd
            && let Some(p) = platform::placement(h)
        {
            self.settings.place = Some(p);
        }
        self.settings.save();
        self.save_queue();
        self.player.engine.stop();
    }

    /// A request failed on the network: says so, and checks every 10 s until it's back.
    fn went_offline(&mut self) {
        if self.offline {
            return;
        }
        self.offline = true;
        self.ui().global::<Ui>().set_offline(true);
        self.offline_timer
            .start(TimerMode::Repeated, Duration::from_secs(10), || {
                let site = with(|a| match a.client.service() {
                    Service::YouTube => "https://music.youtube.com/",
                    Service::Spotify => "https://open.spotify.com/",
                    Service::Apple => "https://music.apple.com/",
                });
                let Some(site) = site else { return };
                workers::run(
                    move || music_core::net::agent().head(site).call().is_ok(),
                    |ok| {
                        if ok {
                            with(|a| a.back_online());
                        }
                    },
                );
            });
    }

    fn back_online(&mut self) {
        if !self.offline {
            return;
        }
        self.offline = false;
        self.offline_timer.stop();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_offline(false);
        // A page that failed loads now.
        if !g.get_page().error.is_empty() {
            self.reload();
        }
    }

    // ---- minimize ---------------------------------------------------------------------------

    /// While minimized nothing is drawn: drop every decoded image and give memory back.
    fn minimize(&mut self) {
        if self.minimized {
            return;
        }
        self.minimized = true;
        self.video_sync();
        self.meter_timer.stop();
        self.stage_hold();
        self.images.clear();
        let blank = |rows: &dyn rows::RowStore| {
            for i in 0..rows.count() {
                let Some(mut r) = rows.get(i) else {
                    continue;
                };
                for j in 0..r.cards.row_count() {
                    if let Some(mut c) = r.cards.row_data(j)
                        && c.art.size().width > 0
                    {
                        c.art = Image::default();
                        r.cards.set_row_data(j, c);
                    }
                }
                if r.art.size().width > 0 {
                    r.art = Image::default();
                    rows.put(i, r);
                }
            }
        };
        blank(&self.page_rows);
        blank(&*self.queue_rows);
        for i in 0..self.playlist_rows.row_count() {
            if let Some(mut r) = self.playlist_rows.row_data(i) {
                r.cover = Image::default();
                self.playlist_rows.set_row_data(i, r);
            }
        }
        let ui = self.ui();
        let g = ui.global::<Ui>();
        let mut np = g.get_np();
        np.art = Image::default();
        g.set_np(np);
        self.show_accounts();
        let mut c = g.get_collection();
        c.cover = Image::default();
        c.banner = Image::default();
        c.logo = Image::default();
        g.set_collection(c);
        // Let the renderer release its textures first.
        Timer::single_shot(Duration::from_millis(300), platform::trim_working_set);
    }

    fn restore(&mut self) {
        if !self.minimized {
            return;
        }
        self.minimized = false;
        self.video_sync();
        self.show_now_playing(self.player.engine.position().is_some_and(|p| !p.paused));
        self.reload_art();
    }

    /// Asks for the visible artwork again: after it was dropped, or when the display's scale
    /// changed while it was on its way (at startup, or between two screens) and what comes no
    /// longer matches.
    pub(crate) fn reload_art(&mut self) {
        let px = self.px(BAR_ART);
        if let Some(url) = self
            .player
            .current()
            .and_then(|id| self.known.get(id))
            .and_then(|t| images::url_for(&t.thumbs, px))
            && let Some(img) = self.images.get(&url, px, image_loaded)
        {
            let ui = self.ui();
            let g = ui.global::<Ui>();
            let mut np = g.get_np();
            np.art = img;
            g.set_np(np);
        }
        self.show_accounts();
        for i in 0..self.playlists.len() {
            self.sidebar_cover(i);
        }
        self.header_images();
        // Visible rows ask again as they're drawn; reload the first screenful now.
        for i in 0..self.page_rows.row_count().min(30) {
            self.row_shown(0, i);
            let cards = self
                .page_rows
                .row_data(i)
                .map_or(0, |r| r.cards.row_count());
            for j in 0..cards {
                self.card_shown(i, j);
            }
        }
        for i in 0..self.queue_rows.row_count().min(30) {
            self.row_shown(1, i);
        }
    }

    /// Settings opened: what it shows that isn't kept up to date anyway.
    fn settings_opened(&mut self) {
        self.show_hidden_lists();
        workers::run(
            || dir_size(&music_core::paths::cache_dir()),
            |size| {
                with(|a| a.ui().global::<Ui>().set_cache_size(fmt_bytes(size).into()));
            },
        );
    }
}

fn image_loaded(url: String, img: Image) {
    with(|a| a.image_arrived(url, img));
}

/// "Like", or "Remove from liked" when it already is.
fn menu_entry(id: &str, label: &str, icon: &str, danger: bool) -> MenuEntry {
    MenuEntry {
        id: id.into(),
        label: label.into(),
        icon: icon.into(),
        danger,
    }
}

/// "237 tracks, 14 hours 3 minutes" / "12 tracks, 48 minutes".
fn summary_line(tracks: &[Track]) -> String {
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mins = tracks.iter().filter_map(|t| t.duration_ms).sum::<u64>() / 60_000;
    let time = match (mins / 60, mins % 60) {
        (0, m) => plural(m, "minute", "minutes"),
        (h, 0) => plural(h, "hour", "hours"),
        (h, m) => format!(
            "{} {}",
            plural(h, "hour", "hours"),
            plural(m, "minute", "minutes")
        ),
    };
    format!("{}, {time}", plural(tracks.len() as u64, "track", "tracks"))
}

/// A new page: the page view goes back to the top.
/// Where sign-in's browser keeps its profile while it runs.
fn webview_dir() -> std::path::PathBuf {
    music_core::paths::cache_dir()
        .parent()
        .expect("cache dir")
        .join("webview")
}

/// How many square cards' widths a card takes.
fn card_units(video: bool) -> f32 {
    if video { 16.0 / 9.0 } else { 1.0 }
}

/// Sets where each card in a row starts, in card widths.
fn place_cards(cards: &mut [Card]) {
    let mut at = 0.0;
    for c in cards {
        c.at = at;
        at += card_units(c.video);
    }
}

/// How much a folder holds, all the way down.
fn dir_size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Empties a folder; files in use stay.
fn clear_dir(dir: &std::path::Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let _ = if p.is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
    }
}

fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{} MB", n >> 20),
        n => format!("{} KB", n.div_ceil(1024)),
    }
}

/// A small file logger: `app.log` in the local app folder, the previous run kept as `app.1.log`.
mod logger {
    use std::io::Write;
    use std::sync::Mutex;

    struct FileLog(Mutex<std::fs::File>);

    impl log::Log for FileLog {
        fn enabled(&self, m: &log::Metadata) -> bool {
            // Our own crates: the `ember` binary and `music_core`.
            // Of the network below Listen Along only what went wrong: it narrates every packet.
            let quiet = ["iroh", "noq", "net", "portmapper", "swarm", "tracing"];
            let most = match quiet.iter().any(|t| m.target().starts_with(t)) {
                true => log::Level::Warn,
                false => log::Level::Info,
            };
            m.level() <= most || m.target().starts_with("ember") || m.target().starts_with("music")
        }
        fn log(&self, r: &log::Record) {
            if !self.enabled(r.metadata()) {
                return;
            }
            let line = format!(
                "{} [{:5}] {}\n",
                music_core::paths::unix_now(),
                r.level(),
                r.args()
            );
            if cfg!(debug_assertions) {
                eprint!("{line}");
            }
            let _ = self.0.lock().unwrap().write_all(line.as_bytes());
        }
        fn flush(&self) {}
    }

    pub fn init() {
        let dir = music_core::paths::cache_dir()
            .parent()
            .expect("cache dir")
            .to_path_buf();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("app.log");
        let _ = std::fs::rename(&path, dir.join("app.1.log"));
        if let Ok(f) = std::fs::File::create(&path) {
            let _ = log::set_boxed_logger(Box::new(FileLog(Mutex::new(f))));
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use std::io::Read;

    /// YouTube Music, signed out.
    pub(crate) fn guest() -> Client {
        let deck = |kind| Arc::new(deck::Deck::new(kind, std::env::temp_dir()));
        Client::new(
            Arc::new(yt::Client::new(None)),
            spotify::Spotify::from_disk(deck(&spotify::PLAYER)),
            apple::Apple::from_disk(deck(&apple::PLAYER)),
            Service::YouTube,
        )
    }

    /// Signed out and knowing nothing of what you play, the song meant comes first.
    #[test]
    #[ignore]
    fn searches_find_the_song_meant() {
        let client = Arc::new(guest());
        let mut wrong = Vec::new();
        for (q, title, by) in [
            ("in the night", "In The Night", "The Weeknd"),
            ("in the night the weeknd", "In The Night", "The Weeknd"),
            ("in the night weekend", "In The Night", "The Weeknd"),
            ("often", "Often", "The Weeknd"),
            ("starboy", "Starboy", "The Weeknd"),
            ("after hours", "After Hours", "The Weeknd"),
            ("blinding lights", "Blinding Lights", "The Weeknd"),
            ("save your tears", "Save Your Tears", "The Weeknd"),
            ("bohemian rhapsody", "Bohemian Rhapsody", "Queen"),
            ("halo", "Halo", "Beyoncé"),
            ("nights frank ocean", "Nights", "Frank Ocean"),
            ("radiohead creep", "Creep", "Radiohead"),
        ] {
            let r = Route {
                kind: PageKind::Search,
                id: q.into(),
                title: q.into(),
            };
            let l =
                pages::load(&client, &r, &[], &Default::default(), &Default::default()).expect(q);
            let song = l.blocks.iter().find_map(|b| match b {
                pages::Block::Tracks { tracks, .. } => tracks.first().cloned(),
                _ => None,
            });
            let top: Vec<String> = match l.blocks.first() {
                Some(pages::Block::Shelf(s)) => s
                    .items
                    .iter()
                    .map(|i| format!("{} – {}", i.title(), pages::names(&pages::artists_of(i))))
                    .collect(),
                _ => Vec::new(),
            };
            let t = song.unwrap_or_default();
            eprintln!(
                "{q:26} | {} – {} | cards: {top:?}",
                t.title,
                t.artist_line()
            );
            if search::plain(search::base(&t.title)) != search::plain(title)
                || !t.artist_line().contains(by)
            {
                wrong.push(q);
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// Songs go on resolving after the hidden browser rested, and after it had to start over.
    #[test]
    #[ignore]
    fn resolving_survives_a_rest_and_a_restart() {
        let time = |r: &Resolver, id: &str| {
            let t = std::time::Instant::now();
            r.refresh(id).unwrap_or_else(|e| panic!("{id}: {e}"));
            eprintln!("{id}: {} ms", t.elapsed().as_millis());
        };
        let solver = Arc::new(WebSolver(signin::Solver::new(
            std::env::temp_dir().join("ember-solver-test"),
        )));
        let resolver = Resolver::new().with_solver(solver.clone());
        time(&resolver, "DglBWLAXRFE");
        time(&resolver, "fJ9rUzIMcZQ");
        std::thread::sleep(Duration::from_secs(20));
        time(&resolver, "DglBWLAXRFE");
        solver.0.stop();
        time(&resolver, "fJ9rUzIMcZQ");
    }

    #[test]
    #[ignore]
    fn resolves_and_downloads_full_track_past_1mb_cap() {
        let solver = Arc::new(WebSolver(signin::Solver::new(
            music_core::paths::cache_dir(),
        )));
        let resolver = Resolver::new().with_solver(solver);
        let info = resolver.refresh("DglBWLAXRFE").expect("resolve failed");
        eprintln!("Resolved itag={} len={:?}", info.itag, info.content_length);
        let mut stream = music_core::audio::stream::HttpStream::open(
            info.url,
            info.content_length,
            Box::new(|| Err(music_core::Error::Net("no refresh in test".into()))),
        )
        .expect("HttpStream::open failed");
        let mut total = 0usize;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = stream.read(&mut buf).expect("stream read failed");
            if n == 0 {
                break;
            }
            total += n;
        }
        eprintln!(
            "Downloaded full track: {total} bytes (expected {:?})",
            info.content_length
        );
        assert!(total > 2_000_000, "expected >2MB, got {total}");
    }
}
