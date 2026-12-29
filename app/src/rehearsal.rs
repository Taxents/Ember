//! Listen Along rehearsed, in debug builds only: two copies of the app on this computer, each
//! with a service of its own that plays a faint tone (`deck/src/standin.js`), one hosting and one
//! listening along. No window, no network, a folder of their own.
//!
//! `EMBER_HOME=<folder> EMBER_REHEARSE=host:apple ember` and `…=guest:spotify`; the invite code
//! goes through `EMBER_CODE=<file>`. `EMBER_PLAY=late`: joining during a song the listener's
//! service doesn't have. `EMBER_PLAY=real`: one side is YouTube Music itself, signed out. Each says four times a second what it plays, and where.

use crate::*;
use music_core::service::Provider;
use music_core::yt::model::*;
use music_core::{Error, Result};
use serde_json::json;
use std::time::Instant;

pub(crate) fn on() -> bool {
    std::env::var_os("EMBER_REHEARSE").is_some()
}

/// Id (as the stand-in knows it), title and length on a service.
fn shelf(s: Service) -> &'static [(&'static str, &'static str, u64)] {
    match s {
        // This one has the first song a little longer, and one that others don't.
        Service::Spotify => &[
            ("longer", "Song One", 15_200),
            ("b", "Song Two", 40_000),
            ("extra", "Song Three", 30_000),
            ("a", "Only Here", 40_000),
            ("real", "Blinding Lights", 200_000),
        ],
        _ => &[
            ("short", "Song One", 14_000),
            ("b", "Song Two", 40_000),
            ("extra", "Song Three", 30_000),
            ("real", "Blinding Lights", 200_000),
        ],
    }
}

fn songs(s: Service) -> Vec<Track> {
    let kind = match s {
        Service::Spotify => "spotify:track:",
        _ => "apple:song:",
    };
    shelf(s)
        .iter()
        .map(|(id, title, ms)| Track {
            video_id: format!("{kind}{id}"),
            title: title.to_string(),
            artists: vec![Named {
                name: match *id {
                    "real" => "The Weeknd",
                    _ => "The Tones",
                }
                .into(),
                id: None,
            }],
            duration_ms: Some(*ms),
            ..Default::default()
        })
        .collect()
}

struct Shelf(Service);

fn no<T>() -> Result<T> {
    Err(Error::Unavailable("not in a rehearsal".into()))
}

impl Provider for Shelf {
    fn signed_in(&self) -> bool {
        true
    }
    fn expired(&self) -> bool {
        false
    }
    fn sign_out(&self) {}
    fn account(&self) -> Result<Account> {
        no()
    }
    fn home(&self) -> Result<Feed> {
        no()
    }
    fn feed(&self, _: &BrowseRef) -> Result<Feed> {
        no()
    }
    fn feed_more(&self, _: &str) -> Result<Feed> {
        no()
    }
    fn search(&self, q: &str, _: Option<SearchFilter>) -> Result<SearchResults> {
        std::thread::sleep(Duration::from_millis(300));
        let items = songs(self.0)
            .into_iter()
            .filter(|t| q.contains(&t.title))
            .map(Item::Track)
            .collect();
        Ok(SearchResults {
            items,
            ..Default::default()
        })
    }
    fn album(&self, _: &str) -> Result<AlbumPage> {
        no()
    }
    fn artist(&self, _: &str) -> Result<ArtistPage> {
        no()
    }
    fn playlist(&self, _: &str) -> Result<PlaylistPage> {
        no()
    }
    fn playlist_more(&self, _: &str) -> Result<(Vec<Track>, Option<Continuation>)> {
        no()
    }
    fn track(&self, _: &str) -> Result<Track> {
        no()
    }
    fn radio(&self, _: &str) -> Result<Vec<Track>> {
        no()
    }
    fn library_playlists(&self) -> Result<Feed> {
        no()
    }
    fn library_albums(&self) -> Result<Feed> {
        no()
    }
    fn library_artists(&self) -> Result<Feed> {
        no()
    }
    fn history(&self) -> Result<Feed> {
        no()
    }
    fn rate(&self, _: &str, _: Like) -> Result<()> {
        no()
    }
    fn save(&self, _: &str, _: bool) -> Result<()> {
        no()
    }
    fn create_playlist(&self, _: &str, _: &str, _: &[String]) -> Result<String> {
        no()
    }
    fn add_to_playlist(&self, _: &str, _: &[String]) -> Result<()> {
        no()
    }
}

/// A service's page with the stand-in for its script.
fn kind(of: &'static deck::Kind, begin: &str) -> &'static deck::Kind {
    let page = of
        .page
        .replacen(
            "<script>",
            &format!(
                "<script>{}</script><script>",
                include_str!("../../deck/src/standin.js")
            ),
            1,
        )
        .replace("document.head.append(s);", begin);
    Box::leak(Box::new(deck::Kind {
        name: of.name,
        page: Box::leak(page.into_boxed_str()),
        address: "https://ember.invalid/",
        profile: of.profile,
        failure: of.failure,
        outside: of.outside,
    }))
}

pub(crate) fn run(role: &str) {
    logger::init();
    let host = role.starts_with("host");
    let service = match role.split_once(':').map(|r| r.1) {
        Some("spotify") => Service::Spotify,
        Some("youtube") => Service::YouTube,
        _ => Service::Apple,
    };
    let deck = |k| {
        let d = deck::Deck::new(k, account::players_dir());
        d.set_login(Box::new(|_| Ok(json!({"token": "t", "user": "u"}))));
        Arc::new(d)
    };
    let decks = [
        deck(kind(&spotify::PLAYER, "standInSpotify();")),
        deck(kind(&apple::PLAYER, "standInApple();")),
    ];
    let youtube = Arc::new(yt::Client::new(None));
    let client = Arc::new(Client::new(
        youtube.clone(),
        Arc::new(Shelf(Service::Spotify)),
        Arc::new(Shelf(Service::Apple)),
        service,
    ));
    // Signed out, and never asked anything.
    let none = |k| Arc::new(deck::Deck::new(k, account::players_dir().join("none")));
    let spotify = spotify::Spotify::from_disk(none(&spotify::PLAYER));
    let apple = apple::Apple::from_disk(none(&apple::PLAYER));
    let solver = Arc::new(WebSolver(signin::Solver::new(
        music_core::paths::cache_dir(),
    )));
    let resolver = Arc::new(Resolver::new().with_client(youtube).with_solver(solver));
    let engine = Engine::new(resolver, spotify.clone()).expect("audio");
    let mut settings = Settings::load();
    settings.service = service;
    settings.discord = false;
    settings.volume = 0.0;
    settings.listening_history = false;
    settings.together_name = if host { "Host" } else { "Guest" }.into();
    let ui = AppWindow::new().expect("window");
    let output = Output::new(engine, decks);
    let app = new_app(&ui, client, (spotify, apple), output, settings);
    APP.with(|a| *a.borrow_mut() = Some(app));
    wire(&ui);
    with(|a| a.start());
    forward_engine_events();

    let code = std::env::var("EMBER_CODE").expect("EMBER_CODE");
    let play = std::env::var("EMBER_PLAY").unwrap_or_default();
    let long = if play.is_empty() { 62 } else { 40 };
    let mut act = match play.as_str() {
        "" => script(host, service, code),
        p => short_script(host, service, code, p == "late"),
    };
    let (timer, begun) = (Timer::default(), Instant::now());
    timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
        with(|a| act(a));
        with(tell);
        if begun.elapsed() > Duration::from_secs(long) {
            with(|a| a.together_leave(""));
            let _ = slint::quit_event_loop();
        }
    });
    slint::run_event_loop_until_quit().expect("event loop");
    let app = APP.with(|a| a.borrow_mut().take());
    drop(app);
}

/// What is played, and where in it, at which time.
fn tell(a: &mut App) {
    thread_local!(static LAST: Cell<Option<Instant>> = const { Cell::new(None) });
    if LAST
        .get()
        .is_some_and(|t| t.elapsed() < Duration::from_millis(250))
    {
        return;
    }
    LAST.set(Some(Instant::now()));
    if let Some(t) = a.player.engine.timing().filter(|t| !t.held && !t.paused) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let title = a.known.get(&t.id).map(|t| t.title.clone());
        println!(
            "AT {:.1} {:.1} {}",
            now.as_secs_f64() * 1000.0,
            t.ms_at(Instant::now()),
            title.unwrap_or_default()
        );
    }
}

/// `late`: joining during a song that isn't on the listener's service, then one that is. If not:
/// one real song.
fn short_script(
    host: bool,
    service: Service,
    code: String,
    late: bool,
) -> Box<dyn FnMut(&mut App)> {
    let mine = songs(service);
    let (mut step, begun) = (0, Instant::now());
    let at = move |s| begun.elapsed() > Duration::from_secs(s);
    Box::new(move |a| {
        let next = match (host, step) {
            (true, 0) => {
                a.together_start();
                true
            }
            (true, 1) => a
                .rehearsal_code()
                .is_some_and(|c| std::fs::write(&code, c).is_ok()),
            (true, 2) if late || a.rehearsal_guests() > 0 => {
                println!("DO play");
                let songs = match (late, service) {
                    (true, _) => vec![mine[3].clone(), mine[1].clone()],
                    (false, Service::YouTube) => {
                        let r = a
                            .client
                            .search("Blinding Lights The Weeknd", Some(SearchFilter::Songs));
                        let found = r.expect("search").items.into_iter().find_map(|i| match i {
                            Item::Track(t) if t.title == "Blinding Lights" => Some(t),
                            _ => None,
                        });
                        vec![found.expect("the song")]
                    }
                    _ => vec![mine.last().cloned().expect("songs")],
                };
                a.play_list(songs, Some(0), None);
                true
            }
            (true, 3) if late && at(17) => {
                println!("DO skip");
                a.skip(1);
                true
            }
            (false, 0) if !late || at(10) => match std::fs::read_to_string(&code) {
                Ok(c) if c.contains('@') => {
                    a.together_join(&c);
                    true
                }
                _ => false,
            },
            // Once more, now that its song is there: in the middle of it.
            (false, 1) if late && at(26) => {
                println!("DO leave");
                a.together_leave("");
                true
            }
            (false, 2) if at(28) => {
                println!("DO join again");
                a.together_join(&std::fs::read_to_string(&code).unwrap_or_default());
                true
            }
            _ => false,
        };
        if next {
            step += 1;
        }
    })
}

/// Who does what when.
fn script(host: bool, service: Service, code: String) -> Box<dyn FnMut(&mut App)> {
    let mine = songs(service);
    let mut step = 0;
    let mut from: Option<Instant> = None;
    let mut at =
        move |ms: u64| from.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(ms);
    let say = |s: &str| println!("DO {s}");
    Box::new(move |a| {
        let next = match (host, step) {
            (true, 0) => {
                a.together_start();
                true
            }
            (true, 1) => a
                .rehearsal_code()
                .is_some_and(|c| std::fs::write(&code, c).is_ok()),
            // The first song goes over into the second by itself.
            (true, 2) if a.rehearsal_guests() > 0 => {
                say("play");
                a.play_list(mine[..2].to_vec(), Some(0), None);
                true
            }
            (true, 3) if at(30_000) => {
                say("pause");
                a.play_pause();
                true
            }
            (true, 4) if at(32_000) => {
                say("resume");
                a.play_pause();
                true
            }
            (false, 0) => match std::fs::read_to_string(&code) {
                Ok(c) if c.contains('@') => {
                    a.together_join(&c);
                    true
                }
                _ => false,
            },
            (false, 1) if a.player.engine.position().is_some() && at(22_000) => {
                say("ask for a song by name, and one the host may not have");
                let last = mine[2..mine.len() - 1].to_vec();
                a.ask_host(listen::Req::Add {
                    tracks: last,
                    next: false,
                });
                true
            }
            (false, 2) if at(38_000) => {
                say("seek near the end");
                a.seek(33_000);
                true
            }
            (false, 3) if at(56_000) => {
                let (order, now) = a.player.up_next();
                let names: Vec<_> = order
                    .iter()
                    .filter_map(|id| a.known.get(*id))
                    .map(|t| t.title.clone())
                    .collect();
                println!("QUEUE {now} {names:?}");
                true
            }
            _ => false,
        };
        if next {
            step += 1;
        }
    })
}
