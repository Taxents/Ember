//! The solver's browser on a Mac: WebKit, unseen.

use super::{Job, SOLVER_ORIGIN_URL, js};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use webkit::{Event, Options, View};

/// With nothing asked of it this long, its page is suspended: it's needed for a moment per song.
const REST_AFTER: Duration = Duration::from_secs(15);
const START: Duration = Duration::from_secs(25);

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>>;

/// Its thread waits on the jobs themselves, which end with the handle.
pub fn wake(_: isize) {}

pub fn quit(_: isize) {}

pub fn run(
    profile: PathBuf,
    jobs: mpsc::Receiver<Job>,
    ready: mpsc::Sender<Result<isize, String>>,
) {
    let pending = Pending::default();
    let (up_tx, up) = mpsc::channel();
    let answers = pending.clone();
    let view = View::new(
        Options {
            profile,
            title: "Ember Solver".into(),
            size: (800.0, 600.0),
            ours: true,
        },
        move |view, e| match e {
            Event::Loaded(_) => view.run(webkit::page(&js::bootstrap())),
            Event::Said(s) => {
                let Ok(v) = serde_json::from_str::<Value>(&s) else {
                    return;
                };
                let r = if v["ok"] == true {
                    Ok(v["value"].clone())
                } else {
                    Err(v["error"].as_str().unwrap_or("solver JS error").to_string())
                };
                match v["id"].as_u64().unwrap_or(0) {
                    0 => {
                        let _ = up_tx.send(r.map(|_| ()));
                    }
                    id => {
                        if let Some(tx) = answers.lock().unwrap().remove(&id) {
                            let _ = tx.send(r);
                        }
                    }
                }
            }
            Event::Failed(why) => {
                let _ = up_tx.send(Err(why));
            }
            Event::Crashed => {
                let _ = up_tx.send(Err("the solver's browser stopped".into()));
                // Whoever waits hears it now rather than when they give up.
                for (_, tx) in answers.lock().unwrap().drain() {
                    let _ = tx.send(Err("the solver's browser stopped".into()));
                }
            }
            _ => {}
        },
    );
    view.show_page(
        SOLVER_ORIGIN_URL,
        "<!doctype html><title>Ember</title>".into(),
    );
    match up.recv_timeout(START) {
        Ok(Ok(())) => {
            let _ = ready.send(Ok(0));
        }
        r => {
            let why = r.map_or("the solver didn't start".into(), |r| {
                r.err().unwrap_or_default()
            });
            let _ = ready.send(Err(why));
            return;
        }
    }
    let mut resting = false;
    loop {
        let job = match jobs.recv_timeout(REST_AFTER) {
            Ok(j) => j,
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                if !pending.lock().unwrap().is_empty() {
                    continue;
                }
                resting = true;
                view.rest(true);
                match jobs.recv() {
                    Ok(j) => j,
                    Err(_) => return,
                }
            }
        };
        if std::mem::take(&mut resting) {
            view.rest(false);
        }
        // Its page is gone: say so, and the next one starts another (see `Solver::call`).
        if up.try_recv().is_ok() {
            let _ = job.reply.send(Err("the solver's browser stopped".into()));
            return;
        }
        pending.lock().unwrap().insert(job.id, job.reply);
        view.post(&job.payload);
    }
}
