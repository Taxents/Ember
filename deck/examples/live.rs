//! Tries the browsers of a Mac for real, without the rest of Ember (muted):
//!   cargo run -p deck --example live -- youtube [video id…]
//!   cargo run -p deck --example live -- sign-in     signs in to YouTube Music, then renews that
//!   cargo run -p deck --example live -- standins    both players' pages, with stand-in players

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    mac::main();
}

#[cfg(target_os = "macos")]
mod mac {
    use music_core::audio::stream::Cancel;
    use music_core::audio::{Engine, Event, source::Source};
    use music_core::service::Songs;
    use music_core::yt::{JsSolver, Resolver};
    use music_core::{Error, Result};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Log;
    impl log::Log for Log {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Info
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
        log::set_max_level(log::LevelFilter::Info);
        let args: Vec<String> = std::env::args().skip(1).collect();
        webkit::try_out(move || match args.first().map(String::as_str) {
            Some("youtube") => youtube(&args[1..]),
            Some("sign-in") => sign_in(),
            _ => println!("youtube | sign-in"),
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
}
