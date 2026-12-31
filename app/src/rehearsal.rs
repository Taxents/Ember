//! Listen Along rehearsed, in debug builds only: two copies of the app on this computer, each
//! with a service of its own that plays a faint tone (`deck/src/standin.js`), one hosting and one
//! listening along. No window, no network, a folder of their own.
//!
//! `EMBER_HOME=<folder> EMBER_REHEARSE=host:apple ember` and `…=guest:spotify`; the invite code
//! goes through `EMBER_CODE=<file>`. `EMBER_PLAY=late`: joining during a song the listener's
//! service doesn't have. `EMBER_PLAY=real`: one side is YouTube Music itself, signed out.
//! `EMBER_PLAY=tune`: one song with notes, that starts 180 ms later in Spotify's copy.
//! `EMBER_DUMP=<file>` keeps what was heard; `EMBER_SONG=<wav>`: the other side's real song. Each
//! says four times a second what it plays, and where.
//!
//! `EMBER_SHOW=1` shows the window. `EMBER_PLAY=switch`: switching accounts.
//! `EMBER_REHEARSE=host:apple EMBER_PLAY=history`: one copy alone, with a history from YouTube
//! Music, clicking through the Artists page.

use crate::*;
use music_core::service::Provider;
use music_core::yt::model::{Shelf as Shelf_, *};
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
            ("tune2", "The Tune", 60_000),
            ("real", "Blinding Lights", 200_000),
        ],
        _ => &[
            ("short", "Song One", 14_000),
            ("b", "Song Two", 40_000),
            ("extra", "Song Three", 30_000),
            ("tune", "The Tune", 60_000),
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

struct Shelf(Service, std::sync::atomic::AtomicBool);

fn no<T>() -> Result<T> {
    Err(Error::Unavailable("not in a rehearsal".into()))
}

impl Provider for Shelf {
    fn signed_in(&self) -> bool {
        !self.1.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn expired(&self) -> bool {
        false
    }
    fn sign_out(&self) {
        self.1.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    fn account(&self) -> Result<Account> {
        Ok(Account {
            name: "Robin Vale".into(),
            ..Default::default()
        })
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
    fn search(&self, q: &str, f: Option<SearchFilter>) -> Result<SearchResults> {
        std::thread::sleep(Duration::from_millis(300));
        let one = match f {
            Some(SearchFilter::Artists) => Some(Item::Artist(ArtistCard {
                id: "apple:artist:tones".into(),
                name: "The Tones".into(),
                ..Default::default()
            })),
            Some(SearchFilter::Albums) => Some(Item::Album(AlbumCard {
                id: "apple:album:tones".into(),
                title: "All Tones - Single".into(),
                artists: vec![Named {
                    name: "The Tones".into(),
                    id: None,
                }],
                ..Default::default()
            })),
            _ => None,
        };
        if one.is_some() {
            return Ok(SearchResults {
                items: one.into_iter().collect(),
                ..Default::default()
            });
        }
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
    fn album(&self, id: &str) -> Result<AlbumPage> {
        if id != "apple:album:tones" {
            return no();
        }
        Ok(AlbumPage {
            title: "All Tones".into(),
            tracks: songs(self.0),
            ..Default::default()
        })
    }
    fn artist(&self, id: &str) -> Result<ArtistPage> {
        if id != "apple:artist:tones" {
            return no();
        }
        Ok(ArtistPage {
            id: id.into(),
            name: "The Tones".into(),
            shelves: vec![Shelf_ {
                title: "Songs".into(),
                items: songs(self.0).into_iter().map(Item::Track).collect(),
                more: None,
            }],
            ..Default::default()
        })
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
                "<script>{}</script><script>{}</script><script>",
                include_str!("../../deck/src/standin.js"),
                std::env::var("EMBER_SONG")
                    .ok()
                    .and_then(|f| std::fs::read_to_string(f).ok())
                    .unwrap_or_default()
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
        Arc::new(Shelf(Service::Spotify, Default::default())),
        Arc::new(Shelf(Service::Apple, Default::default())),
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
    // Next to nothing, but there: what is heard is compared.
    settings.volume = 0.05;
    settings.listening_history = false;
    settings.together_name = if host { "Host" } else { "Guest" }.into();
    let ui = AppWindow::new().expect("window");
    let output = Output::new(engine, decks);
    let app = new_app(&ui, client, (spotify, apple), output, settings);
    APP.with(|a| *a.borrow_mut() = Some(app));
    wire(&ui);
    with(|a| a.start());
    forward_engine_events();
    // To be looked at.
    if std::env::var_os("EMBER_SHOW").is_some() {
        ui.show().expect("window");
    }

    let play = std::env::var("EMBER_PLAY").unwrap_or_default();
    let code = std::env::var("EMBER_CODE").unwrap_or_default();
    let long = match play.as_str() {
        "" => 62,
        "history" => 20,
        "switch" => 15,
        _ => 40,
    };
    let mut act = match play.as_str() {
        "" => script(host, service, code),
        "history" => history_script(),
        "switch" => switch_script(),
        "tune" => short_script(host, service, code, false, Some("The Tune")),
        p => short_script(host, service, code, p == "late", None),
    };
    let dump = std::env::var("EMBER_DUMP").ok().map(|f| {
        let kept = Arc::new(std::sync::Mutex::new(Vec::<(Instant, Vec<f32>)>::new()));
        let keeps = kept.clone();
        let on = deck::meter::hear(std::process::id(), move |s, at| {
            let v = match s {
                deck::meter::Sound::Of(b) => b.iter().step_by(2).copied().collect(),
                deck::meter::Sound::Silence(n) => vec![0.0; n],
            };
            keeps.lock().unwrap().push((at, v));
        });
        (f, kept, on)
    });
    let (timer, begun) = (Timer::default(), Instant::now());
    timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
        with(|a| act(a));
        with(tell);
        if begun.elapsed() > Duration::from_secs(long) {
            if let Some((f, kept, _)) = &dump {
                let t = APP.with_borrow(|a| a.as_ref().and_then(|a| a.player.engine.timing()));
                let kept = kept.lock().unwrap();
                if let (Some(t), Some((first, _))) = (t, kept.first()) {
                    println!("DUMP from {:.1} ms in the song", t.ms_at(*first));
                }
                let all = kept
                    .iter()
                    .flat_map(|(_, v)| v)
                    .flat_map(|x| x.to_le_bytes());
                let _ = std::fs::write(f, all.collect::<Vec<u8>>());
            }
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
    song: Option<&'static str>,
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
                    _ => mine
                        .iter()
                        .rfind(|t| song.is_none_or(|s| t.title == s))
                        .cloned()
                        .into_iter()
                        .collect(),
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

/// Switches between Apple Music and Spotify while each has a queue, then signs out.
/// `EMBER_REHEARSE=host:apple EMBER_PLAY=switch`.
fn switch_script() -> Box<dyn FnMut(&mut App)> {
    let mut step = 0;
    let mut since = Instant::now();
    let queue = |a: &App| a.player.queue().to_vec();
    Box::new(move |a| {
        if since.elapsed() < Duration::from_millis(700) {
            return;
        }
        since = Instant::now();
        let g = |a: &App| a.ui().global::<Ui>().get_service();
        match step {
            0 => a.play_list(songs(Service::Apple), Some(1), Some(false)),
            1 => {
                let old = a.client.clone();
                a.sign_in_with(1, "");
                assert_eq!(
                    old.service(),
                    Service::Apple,
                    "what's under way keeps its service"
                );
                assert_eq!((a.client.service(), g(a)), (Service::Spotify, 1));
                assert!(queue(a).is_empty(), "Spotify had no queue");
                println!("OK switched; Apple Music's queue is put by");
                // Songs fetched for the service just left.
                let seq = a.play_seq;
                a.use_tracks(songs(Service::Apple), Mode::Queue, seq);
                assert!(queue(a).is_empty(), "late songs are dropped");
                println!("OK songs that come late aren't mixed in");
            }
            2 => a.play_list(songs(Service::Spotify), Some(0), Some(true)),
            3 => {
                a.sign_in_with(2, "");
                let want: Vec<String> = songs(Service::Apple)
                    .into_iter()
                    .map(|t| t.video_id)
                    .collect();
                assert_eq!(queue(a), want);
                assert_eq!(a.player.current(), Some(want[1].as_str()));
                assert!(!a.player.shuffle());
                println!("OK back, with its queue at the song it was at");
            }
            4 => {
                a.sign_in_with(1, "");
                assert!(!queue(a).is_empty() && a.player.shuffle());
                assert!(queue(a).iter().all(|i| Service::of(i) == Service::Spotify));
                println!("OK Spotify's is back, shuffled still");
                a.sign_in_with(1, "");
                assert!(!queue(a).is_empty());
                println!("OK picking the one in use changes nothing");
            }
            5 => {
                a.sign_out(1);
                assert_eq!(a.client.service(), Service::Apple);
                assert!(a.client.signed_in() && !queue(a).is_empty());
                println!("OK signed out of one, the other takes over");
            }
            6 => {
                a.sign_out(2);
                assert!(!a.client.signed_in() && queue(a).is_empty());
                assert!(!a.ui().global::<Ui>().get_signed_in());
                println!("OK signed out of all; done");
            }
            _ => {}
        }
        step += 1;
    })
}

/// Clicks on what was only ever played on YouTube Music, from another service.
fn history_script() -> Box<dyn FnMut(&mut App)> {
    let named = |name: &str, id: &str| Named {
        name: name.into(),
        id: Some(id.into()),
    };
    let mut log = stats::Log::on(Service::YouTube);
    for (i, title) in ["Song Two", "Song Three", "Nowhere"].iter().enumerate() {
        let t = Track {
            video_id: format!("yt{i}"),
            title: title.to_string(),
            artists: vec![named("The Tones", "UCtones")],
            album: Some(named("All Tones", "MPREtones")),
            duration_ms: Some(40_000),
            ..Default::default()
        };
        let at = music_core::paths::unix_now() - 1000 * (i as u64 + 1);
        log.record(&t, at, 40);
    }
    let mut step = 0;
    let row = |a: &App, id: &str| {
        (0..a.rows.len()).find(|&r| {
            a.track_at(r)
                .is_some_and(|i| a.page_tracks[i].video_id == id)
        })
    };
    let page = |a: &App, kind| {
        let p = a.ui().global::<Ui>().get_page();
        (p.kind == kind && !p.loading).then_some(p.id.to_string())
    };
    let open = |a: &mut App, kind, id: &str, title: &str| {
        a.navigate(Route {
            kind,
            id: id.into(),
            title: title.into(),
        })
    };
    Box::new(move |a| {
        let next = match step {
            0 => {
                a.listens = Arc::new(stats::Log::load(Service::Apple));
                open(a, PageKind::Artists, "all", "Artists");
                true
            }
            1 => match row(a, "yt0") {
                Some(r) => {
                    println!("OK the page lists what YouTube Music played");
                    a.play_page(r as i32);
                    true
                }
                None => false,
            },
            2 if a.player.current() == Some("apple:song:b") => {
                println!("OK a click plays it here; its row is it: {}", {
                    row(a, "apple:song:b").is_some() && row(a, "yt0").is_none()
                });
                let r = row(a, "yt1").expect("song three");
                a.menu = Some(MenuTarget::Track(a.track_at(r).unwrap(), r));
                a.menu_chosen("queue");
                true
            }
            3 if a.player.queue().iter().any(|q| q == "apple:song:extra") => {
                println!("OK the menu queues it here: {:?}", a.player.queue());
                a.play_page(row(a, "yt2").expect("nowhere") as i32);
                true
            }
            4 => {
                let said = a.ui().global::<Ui>().get_toast_text();
                let done = !said.is_empty();
                if done {
                    println!(
                        "OK a song that isn't here: {said}; still {:?}",
                        a.player.current()
                    );
                    open(a, PageKind::Artist, "UCtones", "The Tones");
                }
                done
            }
            5 | 6 => {
                let kind = [PageKind::Artist, PageKind::Album][step - 5];
                let id = page(a, kind);
                if let Some(id) = &id {
                    let e = a.ui().global::<Ui>().get_page().error;
                    println!("OK {kind:?} is {id} ({} rows, error {e:?})", a.rows.len());
                    if step == 5 {
                        open(a, PageKind::Album, "MPREtones", "All Tones");
                    } else {
                        open(a, PageKind::Song, "yt2", "Nowhere");
                    }
                }
                id.is_some()
            }
            7 if page(a, PageKind::Song).is_some() => {
                println!("OK its page: {}", a.ui().global::<Ui>().get_page().error);
                a.go(-1);
                true
            }
            8 if page(a, PageKind::Album).is_some_and(|id| id == "apple:album:tones") => {
                println!("OK back to the album; done");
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
