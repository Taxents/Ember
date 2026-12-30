//! Persistent hidden WebView2 JavaScript solver for YouTube stream resolution.
//!
//! Runs a single STA thread hosting an invisible WebView2 navigated to `https://www.youtube.com/robots.txt`:
//! - Executes Google's BotGuard VM in a real Chromium DOM to produce attestation snapshots and mint
//!   WebPO (`poToken`) tokens.
//! - Runs `yt-dlp/ejs` (`meriyah` + `astring` + solver core) in V8 to extract and cache `sig` and `n`
//!   decipher functions from YouTube's `base.js`.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

mod js;
#[cfg(windows)]
#[path = "solver/windows.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "solver/mac.rs"]
mod system;

/// Its page: YouTube's own origin, with nothing asked of YouTube and no policy against `eval`.
const SOLVER_ORIGIN_URL: &str = "https://www.youtube.com/__ember_solver__";
const SOLVER_PROFILE: &str = "solver";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
struct Job {
    id: u64,
    payload: String,
    reply: mpsc::Sender<Result<Value, String>>,
}

struct WorkerHandle {
    hwnd: isize,
    tx: mpsc::Sender<Job>,
    next_id: AtomicU64,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        system::quit(self.hwnd);
    }
}

/// Persistent hidden WebView2 JS solver, lazily started on first use.
pub struct Solver {
    profile_root: PathBuf,
    worker: Mutex<Option<WorkerHandle>>,
}

impl Solver {
    pub fn new(profile_root: PathBuf) -> Self {
        Solver {
            profile_root,
            worker: Mutex::new(None),
        }
    }

    /// Ends the browser; the next call starts another, with nothing loaded.
    pub fn stop(&self) {
        *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn bg_snapshot(
        &self,
        interpreter_js: &str,
        program: &str,
        global_name: &str,
    ) -> Result<String, String> {
        let v = self.call(json!({
            "op": "bg_snapshot",
            "interpreter_js": interpreter_js,
            "program": program,
            "global_name": global_name,
        }))?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| "bg_snapshot: non-string response".into())
    }

    pub fn bg_mint(&self, integrity_token: &str, content_binding: &str) -> Result<String, String> {
        let v = self.call(json!({
            "op": "bg_mint",
            "integrity_token": integrity_token,
            "content_binding": content_binding,
        }))?;
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| "bg_mint: non-string response".into())
    }

    pub fn load_player(&self, player_id: &str, base_js: &str) -> Result<(), String> {
        self.call(json!({
            "op": "load_player",
            "player_id": player_id,
            "base_js": base_js,
        }))?;
        Ok(())
    }

    pub fn decipher(
        &self,
        player_id: &str,
        sigs: &[String],
        ns: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let v = self.call(json!({
            "op": "decipher",
            "player_id": player_id,
            "sigs": sigs,
            "ns": ns,
        }))?;
        let to_vec = |k: &str| -> Result<Vec<String>, String> {
            v[k].as_array()
                .ok_or_else(|| format!("decipher: missing {k}"))?
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("decipher: non-string in {k}"))
                })
                .collect()
        };
        Ok((to_vec("sigs")?, to_vec("ns")?))
    }

    fn call(&self, mut msg: Value) -> Result<Value, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(spawn_worker(self.profile_root.join(SOLVER_PROFILE))?);
            }
            let w = guard.as_ref().unwrap();
            let id = w.next_id.fetch_add(1, Ordering::Relaxed);
            msg["id"] = json!(id);
            let job = Job {
                id,
                payload: msg.to_string(),
                reply: reply_tx,
            };
            if w.tx.send(job).is_err() {
                *guard = None;
                return Err("solver worker stopped".into());
            }
            system::wake(w.hwnd);
        }
        match reply_rx.recv_timeout(CALL_TIMEOUT) {
            Ok(r) => r,
            Err(_) => {
                // Reset the worker so a future call can recover cleanly.
                *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = None;
                Err("solver timed out".into())
            }
        }
    }
}

fn spawn_worker(profile_dir: PathBuf) -> Result<WorkerHandle, String> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("webview-solver".into())
        .spawn(move || system::run(profile_dir, job_rx, ready_tx))
        .map_err(|e| format!("spawn solver thread: {e}"))?;
    let hwnd = ready_rx
        .recv_timeout(CALL_TIMEOUT)
        .map_err(|_| "solver startup timed out".to_string())??;
    Ok(WorkerHandle {
        hwnd,
        tx: job_tx,
        next_id: AtomicU64::new(1),
    })
}
