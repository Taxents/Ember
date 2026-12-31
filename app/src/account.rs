//! Signing in and out, and switching: YouTube Music, Spotify and Apple Music can all be signed in
//! to, with one of them in use. Each keeps its own queue for when it's switched back to.

use crate::*;
use music_core::audio::stream::Cancel;

/// Spotify's name for Ember, compiled in from the gitignored secrets.toml. Without one, whoever
/// signs in gives their own.
const SPOTIFY_ID: &str = env!("SPOTIFY_CLIENT_ID");

/// A sign-in under way, and how many there have been: one given up on is ignored.
#[derive(Default)]
pub struct SigningIn(Option<Cancel>, u64);

/// The account's name, when it has one: services that don't tell give their own.
fn who(s: Service, a: &Account) -> &str {
    if a.name == s.name() { "" } else { &a.name }
}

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
    /// One of the three was picked: switched to when it's signed in to, else signed in to. Spotify
    /// may want a Client ID first (`id`: the one typed).
    pub(crate) fn sign_in_with(&mut self, n: i32, id: &str) {
        let Some(to) = service(n) else { return };
        let there = self.client.on(to);
        // YouTube's renews itself once in use; the others' turned away are of no use.
        if there.signed_in() && (to == Service::YouTube || !there.session_expired()) {
            return self.switch_to(to);
        }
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
        if to == Service::YouTube {
            self.renew_seq += 1;
            self.renewing = false;
        }
        let cancel = Cancel::new();
        self.signing_in.0 = Some(cancel.clone());
        self.signing_in.1 += 1;
        let seq = self.signing_in.1;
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
                Service::Spotify => spotify.sign_in(&used, &platform::open_url, &cancel),
                Service::Apple => apple.sign_in(&|| cancel.is_cancelled()),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| a.signed_in(seq, to, &spotify_id, r));
            });
        });
    }

    fn signed_in(&mut self, seq: u64, to: Service, spotify_id: &str, r: music_core::Result<()>) {
        if seq != self.signing_in.1 {
            return;
        }
        self.signing_in.0 = None;
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_signing_in(-1);
        if let Err(e) = r {
            if !matches!(e, music_core::Error::Cancelled) {
                log::warn!("sign-in to {}: {e}", to.name());
                let why = match &e {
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
                };
                // Where the start screen isn't up, a toast.
                if self.client.signed_in() && !g.get_spotify_id_wanted() {
                    self.notify(why);
                } else {
                    g.set_sign_in_error(why.into());
                }
            }
            return;
        }
        if to == Service::Spotify {
            self.settings.spotify_client_id = spotify_id.to_string();
        }
        g.set_spotify_id_wanted(false);
        self.arrive(to);
    }

    /// Puts another account that's signed in to in use.
    fn switch_to(&mut self, to: Service) {
        // Given up on, but for YouTube Music's: its window is closed by its own X.
        if self.ui().global::<Ui>().get_signing_in() != 0 {
            self.sign_in_cancel();
        }
        if to != self.client.service() {
            self.arrive(to);
        }
    }

    /// `to` is in use from here on, with the queue it had.
    fn arrive(&mut self, to: Service) {
        let from = self.client.service();
        self.account_seq += 1;
        // Changes waiting on their Undo go to the account they were made on.
        self.close_toast();
        // A session's songs were found on the one before.
        self.together_leave("");
        if from != to {
            let ui = self.ui();
            let g = ui.global::<Ui>();
            self.import_again();
            g.set_import_open(false);
            g.set_editing(false);
            g.set_menu_open(false);
            g.set_naming_playlist(false);
            self.naming_ids.clear();
            // Its songs don't play on this one: they wait for it. Radio stations play on.
            if self.player.queue().iter().any(|id| here::foreign(to, id)) {
                self.saved_queue().park(from);
                self.empty_queue();
            }
            // Songs still being fetched to play were the other's.
            self.play_seq += 1;
        }
        self.use_service(to);
        if from != to && self.player.queue().is_empty() {
            self.restore_queue(SavedQueue::parked(to));
        }
        self.save_later();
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
                self.signing_in.1 += 1;
                g.set_signing_in(-1);
            }
            None => g.set_spotify_id_wanted(false),
        }
    }

    /// Everything from here on is this service's.
    pub(crate) fn use_service(&mut self, s: Service) {
        self.client = Arc::new(self.client.on(s));
        self.settings.service = s;
        self.listens = Arc::new(stats::Log::load(s));
        let can = s.can();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_service(number(s));
        g.set_service_name(s.name().into());
        g.set_can_explore(can.explore);
        g.set_can_equalize(can.equalizer);
    }

    /// Signs out of one of the three. When it was the one in use, another that's signed in to
    /// takes over.
    pub(crate) fn sign_out(&mut self, n: i32) {
        let Some(s) = service(n) else { return };
        self.forget_account(s);
        if s != self.client.service() {
            self.settings.save();
            return self.show_accounts();
        }
        self.account_seq += 1;
        // What's playing was that account's.
        self.together_leave("");
        self.empty_queue();
        let next = Service::ALL
            .into_iter()
            .find(|s| self.client.on(*s).signed_in());
        if let Some(next) = next {
            return self.arrive(next);
        }
        self.settings.save();
        self.account_changed();
        self.go_home();
    }

    /// Forgets a sign-in and what was kept with it.
    fn forget_account(&mut self, s: Service) {
        self.client.on(s).sign_out();
        self.settings.accounts.remove(&s);
        SavedQueue::parked(s);
        if s == Service::YouTube {
            self.renew_seq += 1;
            self.renewing = false;
            workers::spawn(|| signin::forget(&webview_dir()));
        }
    }

    /// The accounts as the switcher, Settings and the start screen show them.
    pub(crate) fn show_accounts(&mut self) {
        let px = self.px(ACCOUNT_ART);
        let rows: Vec<ServiceAccount> = Service::ALL
            .into_iter()
            .map(|s| {
                let connected = self.client.on(s).signed_in();
                let known = self.settings.accounts.get(&s).filter(|_| connected);
                let photo = known
                    .and_then(|a| images::url_for(&a.photo, px))
                    .filter(|_| !self.minimized)
                    .and_then(|url| self.images.get(&url, px, image_loaded));
                ServiceAccount {
                    name: s.name().into(),
                    icon: match s {
                        Service::YouTube => "youtube",
                        Service::Spotify => "spotify",
                        Service::Apple => "notes",
                    }
                    .into(),
                    paid: s.paid(),
                    connected,
                    who: known.map(|a| who(s, a)).unwrap_or_default().into(),
                    has_photo: photo.is_some(),
                    photo: photo.unwrap_or_default(),
                }
            })
            .collect();
        self.ui()
            .global::<Ui>()
            .set_accounts(ModelRc::new(VecModel::from(rows)));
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
        self.settings.accounts.remove(&self.client.service());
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
        let seq = self.renew_seq;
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
                    if seq != a.renew_seq {
                        return;
                    }
                    a.renewing = false;
                    // Switched to another service meanwhile: nothing of it shows.
                    let showing = a.client.service() == Service::YouTube;
                    match r {
                        Ok(None) => {}
                        Ok(Some(s)) => {
                            log::info!("session renewed");
                            if let Err(e) = s.save() {
                                log::warn!("session: {e}");
                            }
                            a.client.yt.set_session(Some(s));
                            if showing {
                                a.account_changed();
                                a.reload();
                            }
                        }
                        Err(e) => {
                            log::warn!("session renewal: {e}");
                            if showing {
                                a.signed_out_by_service();
                            } else {
                                a.forget_account(Service::YouTube);
                                a.show_accounts();
                            }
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
