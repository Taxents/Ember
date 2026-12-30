//! Tries the browsers of a Mac for real, without the rest of Ember (muted):
//!   cargo run -p deck --example live -- youtube [video id…]
//!   cargo run -p deck --example live -- sign-in     signs in to YouTube Music, then renews that
//!   cargo run -p deck --example live -- standins    both players' pages, with stand-in players
//!   cargo run -p deck --example live -- sdks        what the real players say to a made-up sign-in

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use deck::{Deck, Kind};
    use music_core::audio::stream::Cancel;
    use music_core::audio::{Engine, Event, source::Source};
    use music_core::service::Songs;
    use music_core::yt::{JsSolver, Resolver};
    use music_core::{Error, Result};
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Log;
    impl log::Log for Log {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Debug && m.target().starts_with("webkit")
                || m.level() <= log::Level::Info
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("  [{}] {}", r.level(), r.args());
            }
        }
        fn flush(&self) {}
    }

    struct Js(signin::Solver);
    impl JsSolver for Js {
        fn bg_snapshot(&self, js: &str, program: &str, name: &str) -> Result<String> {
            self.0.bg_snapshot(js, program, name).map_err(Error::Net)
        }
        fn bg_mint(&self, token: &str, binding: &str) -> Result<String> {
            self.0.bg_mint(token, binding).map_err(Error::Net)
        }
        fn load_player(&self, id: &str, js: &str) -> Result<()> {
            self.0.load_player(id, js).map_err(Error::Net)
        }
        fn decipher(
            &self,
            id: &str,
            sigs: &[String],
            ns: &[String],
        ) -> Result<(Vec<String>, Vec<String>)> {
            self.0.decipher(id, sigs, ns).map_err(Error::Net)
        }
    }

    struct None_;
    impl Songs for None_ {
        fn open(&self, _: &str, _: &Cancel) -> Result<(Box<dyn Source>, Option<u64>)> {
            Err(Error::Unavailable("no such songs here".into()))
        }
    }

    fn dir() -> PathBuf {
        std::env::temp_dir().join("ember-live")
    }

    pub fn main() {
        log::set_logger(&Log).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
        let args: Vec<String> = std::env::args().skip(1).collect();
        webkit::try_out(move || match args.first().map(String::as_str) {
            Some("youtube") => youtube(&args[1..]),
            Some("sign-in") => sign_in(),
            Some("standins") => {
                // Beside each other, to be done sooner.
                let apple = std::thread::spawn(|| standin("apple"));
                let ok = std::panic::catch_unwind(|| standin("spotify")).is_ok();
                assert!(apple.join().is_ok() && ok, "a player isn't in step");
            }
            Some("sdks") => {
                sdk("apple");
                sdk("spotify");
            }
            _ => println!("youtube | sign-in | standins | sdks"),
        })
    }

    fn youtube(ids: &[String]) {
        let ids = match ids {
            [] => vec!["DglBWLAXRFE".to_string(), "fJ9rUzIMcZQ".to_string()],
            ids => ids.to_vec(),
        };
        let solver = Arc::new(Js(signin::Solver::new(dir())));
        let resolver = Arc::new(Resolver::new().with_solver(solver));
        for id in &ids {
            let t = Instant::now();
            let r = resolver.refresh(id);
            let ms = t.elapsed().as_millis();
            match r {
                Ok(i) => println!(
                    "{id}: itag {} {:?} bytes, {ms} ms",
                    i.itag, i.content_length
                ),
                Err(e) => panic!("{id}: {e} ({ms} ms)"),
            }
        }
        println!("resting the solver");
        std::thread::sleep(Duration::from_secs(18));
        let t = Instant::now();
        resolver.refresh(&ids[0]).expect("after a rest");
        println!("after a rest: {} ms", t.elapsed().as_millis());

        let e = Engine::new(resolver, Arc::new(None_)).expect("a sound device");
        e.set_volume(0.0);
        for (id, at) in ids.iter().zip([30_000, 60_000].into_iter().cycle()) {
            let t = Instant::now();
            e.play(id);
            loop {
                match e.events().recv_timeout(Duration::from_secs(20)) {
                    Ok(Event::Started { duration_ms, .. }) => {
                        println!("{id}: starts after {:?}, {duration_ms:?} ms", t.elapsed());
                        break;
                    }
                    Ok(x) => println!("{x:?}"),
                    Err(_) => panic!("{id}: never started"),
                }
            }
            for s in 1..=4 {
                std::thread::sleep(Duration::from_secs(2));
                println!("{id}: {} s in, dropouts {}", 2 * s, e.underruns());
            }
            e.seek(at);
            std::thread::sleep(Duration::from_secs(4));
            let p = e.position().expect("a position");
            println!(
                "{id}: at {} ms, levels {:?}, dropouts {}",
                p.ms,
                e.levels(),
                e.underruns()
            );
            assert!(
                (at..at + 4_500).contains(&p.ms),
                "it isn't where it should be"
            );
        }
        e.stop();
    }

    fn sign_in() {
        // Only names: what's in them is nobody's business.
        let has = |c: &signin::Cookies| c.iter().any(|(k, _)| k == "SAPISID");
        match signin::sign_in(&dir().join("webview")) {
            Ok(c) => println!("signed in: {} cookies, SAPISID {}", c.len(), has(&c)),
            Err(e) => return println!("sign-in: {e}"),
        }
        match signin::renew(&dir().join("webview")) {
            Ok(c) => println!("renewed: {} cookies, SAPISID {}", c.len(), has(&c)),
            Err(e) => println!("renewal: {e}"),
        }
        signin::forget(&dir().join("webview"));
        println!("forgotten");
    }

    fn page(of: &str) -> &'static str {
        match of {
            "apple" => include_str!("../../apple/src/page.html"),
            _ => include_str!("../../spotify/src/page.html"),
        }
    }

    fn deck_of(name: &str, page: String, address: &'static str) -> Deck {
        let kind: &'static Kind = Box::leak(Box::new(Kind {
            name: Box::leak(name.to_string().into_boxed_str()),
            page: Box::leak(page.into_boxed_str()),
            address,
            profile: Box::leak(format!("try-{name}").into_boxed_str()),
            failure: |e| Error::Unavailable(e.into()),
            outside: false,
        }));
        let d = Deck::new(kind, dir());
        d.set_login(Box::new(|_| Ok(json!({"token": "t", "user": "u"}))));
        d
    }

    /// The page with a stand-in for the service: starts on time, moves, the next song.
    fn standin(name: &'static str) {
        let (begin, prefix) = match name {
            "apple" => ("standInApple();", "apple:song:"),
            _ => ("standInSpotify();", "spotify:track:"),
        };
        let page = page(name)
            .replacen(
                "<script>",
                &format!(
                    "<script>{}</script><script>",
                    include_str!("../src/standin.js")
                ),
                1,
            )
            .replace("document.head.append(s);", begin);
        let d = deck_of(name, page, "https://ember.invalid/");
        d.set_volume(0.0);
        let id = |s: &str| format!("{prefix}{s}");
        let wait = |what: fn(&Event) -> bool| {
            let until = Instant::now() + Duration::from_secs(20);
            while let Ok(e) = d.events().recv_deadline(until) {
                assert!(!matches!(e, Event::Failed { .. }), "{name}: {e:?}");
                if what(&e) {
                    return;
                }
            }
            panic!("{name}: it never came");
        };
        let nap = |ms| std::thread::sleep(Duration::from_millis(ms));
        let off = |ms: f64, at: Instant| {
            let now = Instant::now();
            d.timing().unwrap().ms_at(now) - (ms + (now - at).as_secs_f64() * 1000.0)
        };
        d.play(&id("a"));
        wait(|e| matches!(e, Event::Started { .. }));
        nap(1000);
        let p = d.position().unwrap();
        println!("{name}: plays, at {} ms", p.ms);
        d.pause();
        nap(300);
        let (p, q) = (d.position().unwrap(), {
            nap(400);
            d.position().unwrap()
        });
        assert!(p.paused && p.ms == q.ms, "{name}: it doesn't pause");
        d.resume();
        d.set_synced(true);
        let mut starts = Vec::new();
        for n in 0..3u64 {
            d.cue(&id("a"), 3000 * n, None);
            wait(|e| matches!(e, Event::Cued { .. }));
            let at = Instant::now() + Duration::from_millis(400);
            d.start_at(at);
            nap(1900);
            starts.push(off(3000.0 * n as f64, at).round());
        }
        let mut moved = Vec::new();
        for by in [40.0, -400.0, 700.0] {
            let at = Instant::now();
            let ms = d.timing().unwrap().ms_at(at) + by;
            d.nudge(by);
            nap(300);
            while d.nudging() && at.elapsed() < Duration::from_secs(9) {
                nap(50);
            }
            nap(500);
            moved.push(off(ms, at).round());
        }
        println!("{name}: starts off by {starts:?} ms, moves by {moved:?} ms");
        d.stop();
        d.forget();
        assert!(starts[1..].iter().all(|o| o.abs() < 60.0));
        assert!(moved.iter().all(|m| m.abs() < 80.0));
    }

    /// The service's real player, given a sign-in that's no good: how far it gets says whether
    /// it runs in this browser at all.
    fn sdk(name: &'static str) {
        let address = match name {
            "apple" => "https://ember.apple.com/",
            _ => "https://ember.invalid/",
        };
        let d = deck_of(name, page(name).into(), address);
        d.play("x:y:1");
        println!(
            "{name}: {:?}",
            d.events().recv_timeout(Duration::from_secs(25))
        );
        d.stop();
        d.forget();
    }
}
