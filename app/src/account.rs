//! Signing in and out: YouTube Music, Spotify or Apple Music, one at a time.

use crate::*;
use music_core::audio::stream::Cancel;

/// Spotify's name for Ember, compiled in from the gitignored secrets.toml. Without one, whoever
/// signs in gives their own.
const SPOTIFY_ID: &str = env!("SPOTIFY_CLIENT_ID");

/// A sign-in under way.
#[derive(Default)]
pub struct SigningIn(Option<Cancel>);

/// The services as the UI numbers them.
pub fn number(s: Service) -> i32 {
    Service::ALL.iter().position(|x| *x == s).unwrap_or(0) as i32
}

fn service(n: i32) -> Option<Service> {
    Service::ALL.get(usize::try_from(n).ok()?).copied()
}

/// Where the services' own players keep their things: beside the sign-in profiles and the cache,
/// which are cleared.
pub fn players_dir() -> std::path::PathBuf {
    let mut dir = webview_dir();
    dir.pop();
    dir
}

impl App {
    /// One of the three was picked. Spotify may want a Client ID first (`id`: the one typed).
    pub(crate) fn sign_in_with(&mut self, n: i32, id: &str) {
        let Some(to) = service(n) else { return };
        if self.signing_in.0.is_some() {
            return;
        }
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_sign_in_error(SharedString::new());
        let spotify_id = [
            SPOTIFY_ID,
            id.trim(),
            self.settings.spotify_client_id.trim(),
        ]
        .into_iter()
        .find(|i| !i.is_empty())
        .unwrap_or_default()
        .to_string();
        if to == Service::Spotify && (spotify_id.is_empty() || g.get_spotify_id_wanted()) {
            if id.trim().is_empty() {
                g.set_spotify_id_wanted(true);
                return;
            }
            if !spotify::is_client_id(&spotify_id) {
                g.set_sign_in_error("A Client ID is 32 letters and digits".into());
                return;
            }
        }
        g.set_signing_in(n);
        self.account_seq += 1;
        self.renewing = false;
        let cancel = Cancel::new();
        self.signing_in.0 = Some(cancel.clone());
        let seq = self.account_seq;
        let (client, spotify, apple) = (
            self.client.clone(),
            self.spotify.clone(),
            self.apple.clone(),
        );
        let used = spotify_id.clone();
        // Takes as long as the person does, and some of it needs a message loop of its own.
        std::thread::spawn(move || {
            let r = match to {
                Service::YouTube => youtube(&client, &cancel),
                Service::Spotify => spotify.sign_in(&used, &win::open_url, &cancel),
                Service::Apple => apple.sign_in(&|| cancel.is_cancelled()),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| a.signed_in(seq, to, &spotify_id, r));
            });
        });
    }

    fn signed_in(&mut self, seq: u64, to: Service, spotify_id: &str, r: music_core::Result<()>) {
        if seq != self.account_seq {
            return;
        }
        self.signing_in.0 = None;
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_signing_in(-1);
        if let Err(e) = r {
            if !matches!(e, music_core::Error::Cancelled) {
                log::warn!("sign-in to {}: {e}", to.name());
                g.set_sign_in_error(
                    match &e {
                        music_core::Error::Net(_) => {
                            "Couldn't sign in. Check your connection.".to_string()
                        }
                        // These say what to do about it (no Premium, not on the app's list).
                        music_core::Error::Unavailable(why) | music_core::Error::Refused(why)
                            if to != Service::YouTube =>
                        {
                            format!("Couldn't sign in: {why}")
                        }
                        _ => "Sign-in didn't finish".to_string(),
                    }
                    .into(),
                );
            }
            return;
        }
        if to == Service::Spotify {
            self.settings.spotify_client_id = spotify_id.to_string();
        }
        g.set_spotify_id_wanted(false);
        // Songs of another service can't play any more.
        if self.player.queue().iter().any(|id| {
            let s = Service::of(id);
            !radio::is_station(id) && s != to
        }) {
            self.empty_queue();
        }
        self.use_service(to);
        self.settings.save();
        self.account_changed();
        self.go_home();
    }

    /// Stops waiting for a sign-in, or goes back from Spotify's Client ID.
    pub(crate) fn sign_in_cancel(&mut self) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_sign_in_error(SharedString::new());
        match self.signing_in.0.take() {
            Some(c) => {
                c.cancel();
                self.account_seq += 1;
                g.set_signing_in(-1);
            }
            None => g.set_spotify_id_wanted(false),
        }
    }

    /// Everything from here on is this service's.
    pub(crate) fn use_service(&mut self, s: Service) {
        self.client.use_service(s);
        self.settings.service = s;
        self.listens = Arc::new(stats::Log::load().only(s));
        let can = s.can();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_service(number(s));
        g.set_service_name(s.name().into());
        g.set_can_explore(can.explore);
        g.set_can_equalize(can.equalizer);
        // A session's songs were found on the one before.
        if self.together.is_some() {
            self.together_leave("");
        }
    }

    pub(crate) fn sign_out(&mut self) {
        let s = self.client.service();
        self.client.sign_out();
        self.account_seq += 1;
        self.renewing = false;
        if s == Service::YouTube {
            workers::spawn(|| signin::forget(&webview_dir()));
        }
        // What's playing was that account's.
        self.together_leave("");
        self.empty_queue();
        self.account_changed();
        self.go_home();
    }

    fn go_home(&mut self) {
        // Pages opened before belong to another account: Back doesn't lead to them.
        self.history.clear();
        self.scrolls.clear();
        self.at = 0;
        self.navigate(Route {
            kind: PageKind::Home,
            id: String::new(),
            title: "Home".into(),
        });
    }

    fn empty_queue(&mut self) {
        self.finish_hearing();
        self.cancel_skip();
        self.player.engine.stop();
        self.player.restore(Vec::new(), 0);
        self.autoplay = None;
        self.resume_at = None;
        self.play_report = None;
        self.play_seq += 1;
        self.forget_lyrics();
        self.queue_changed();
        self.show_now_playing(false);
    }

    /// The service has turned this sign-in away. YouTube's (its cookies expired) is renewed
    /// unseen by the sign-in browser; the others renew themselves, so they are signed out for
    /// good. True when the session is out of use.
    pub(crate) fn session_check(&mut self) -> bool {
        if !self.client.session_expired() {
            return false;
        }
        if self.client.service() != Service::YouTube {
            self.signed_out_by_service();
        } else if !self.renewing {
            self.renew_session();
        }
        true
    }

    fn signed_out_by_service(&mut self) {
        let name = self.client.service().name();
        // Nothing wrong with it: it's from before songs played in Spotify's web player.
        let old = self.client.service() == Service::Spotify && self.spotify.outdated();
        self.client.sign_out();
        self.account_seq += 1;
        // The queue stays for signing in again.
        self.player.engine.stop();
        self.account_changed();
        self.ui().global::<Ui>().set_sign_in_error(
            if old {
                format!("Sign in to {name} again to play songs")
            } else {
                format!("{name} signed you out")
            }
            .into(),
        );
    }

    /// Has the browser kept from signing in renew the session's cookies, and takes them once
    /// YouTube accepts them (showing your account and the page again). When it can't, the
    /// session is forgotten, so the app shows you signed out rather than signed in with nothing
    /// to show.
    fn renew_session(&mut self) {
        self.renewing = true;
        let seq = self.account_seq;
        let client = self.client.yt.clone();
        // The browser runs its own message loop on its own thread.
        std::thread::spawn(move || {
            // Your account still showing: one odd reply, not the session dying.
            let r = if client.recheck() {
                Ok(None)
            } else {
                signin::renew(&webview_dir())
                    .map_err(|e| e.to_string())
                    .and_then(|c| Session::new(c).map_err(|e| e.to_string()))
                    .and_then(|s| {
                        yt::Client::new(Some(s.clone()))
                            .account()
                            .map_err(|e| format!("still turned away: {e}"))?;
                        Ok(Some(s))
                    })
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| {
                    // Signed in or out meanwhile: that's the session now.
                    if seq != a.account_seq {
                        return;
                    }
                    a.renewing = false;
                    match r {
                        Ok(None) => {}
                        Ok(Some(s)) => {
                            log::info!("session renewed");
                            if let Err(e) = s.save() {
                                log::warn!("session: {e}");
                            }
                            a.client.yt.set_session(Some(s));
                            a.account_changed();
                            a.reload();
                        }
                        Err(e) => {
                            log::warn!("session renewal: {e}");
                            a.signed_out_by_service();
                        }
                    }
                });
            });
        });
    }
}

fn youtube(client: &Client, cancel: &Cancel) -> music_core::Result<()> {
    let failed = |e: signin::Error| match e {
        signin::Error::Cancelled => music_core::Error::Cancelled,
        e => music_core::Error::Unavailable(e.to_string()),
    };
    let s = Session::new(signin::sign_in(&webview_dir()).map_err(failed)?)?;
    if cancel.is_cancelled() {
        return Err(music_core::Error::Cancelled);
    }
    s.save()?;
    client.yt.set_session(Some(s));
    Ok(())
}
