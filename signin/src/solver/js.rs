//! What the solver's page runs.

pub const EJS_LIB_JS: &str = include_str!("../../js/yt.solver.lib.min.js");
pub const EJS_CORE_JS: &str = include_str!("../../js/yt.solver.core.min.js");

pub const WORKER_HARNESS_JS: &str = r#"
const players = Object.create(null);
self.onmessage = (ev) => {
  const msg = ev.data;
  const id = msg.id;
  try {
    if (msg.op === 'load_player') {
      if (!players[msg.player_id]) {
        const res = jsc.default({
          type: 'player',
          player: msg.base_js,
          output_preprocessed: true,
          requests: []
        });
        if (res.type !== 'result' || !res.preprocessed_player) {
          throw new Error('ejs preprocess failed: ' + JSON.stringify(res));
        }
        const solvers = { n: null, sig: null };
        Function('_result', res.preprocessed_player)(solvers);
        if (!solvers.n || !solvers.sig) {
          throw new Error('ejs missing solver functions');
        }
        players[msg.player_id] = solvers;
      }
      self.postMessage({ id, ok: true, value: null, error: null });
    } else if (msg.op === 'decipher') {
      const solvers = players[msg.player_id];
      if (!solvers) {
        throw new Error('player not loaded: ' + msg.player_id);
      }
      const sigs = msg.sigs.map((s) => solvers.sig(s));
      const ns = msg.ns.map((n) => solvers.n(n));
      self.postMessage({ id, ok: true, value: { sigs, ns }, error: null });
    } else {
      throw new Error('unknown worker op: ' + msg.op);
    }
  } catch (e) {
    self.postMessage({ id, ok: false, value: null, error: e && e.message ? String(e.message) : String(e) });
  }
};
"#;

pub const HARNESS_JS: &str = r#"
(() => {
  if (window.__ember) return;
  const b64ToU8 = (b64) => {
    const std = b64.replace(/-/g, '+').replace(/_/g, '/');
    const pad = std.length % 4 ? '='.repeat(4 - (std.length % 4)) : '';
    const bin = atob(std + pad);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  };
  const u8ToB64Url = (u8) => {
    let bin = '';
    for (let i = 0; i < u8.length; i++) bin += String.fromCharCode(u8[i]);
    return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_');
  };
  const reply = (id, ok, value, error) => {
    window.chrome.webview.postMessage(JSON.stringify({ id, ok, value, error }));
  };

  // Run yt-dlp/ejs in a dedicated Web Worker so base.js cannot touch window.location or DOM.
  const workerBlob = new Blob([window.__emberWorkerSrc], { type: 'application/javascript' });
  const ejsWorker = new Worker(URL.createObjectURL(workerBlob));
  ejsWorker.onmessage = (ev) => {
    const r = ev.data;
    reply(r.id, r.ok, r.value, r.error);
  };
  ejsWorker.onerror = (ev) => {
    reply(0, false, null, 'ejs worker error: ' + (ev.message || String(ev)));
  };

  window.__ember = {
    _webPoSignalOutput: null,
    _minter: null,
    _it: null,

    async dispatch(msg) {
      const id = msg.id;
      try {
        if (msg.op === 'load_player' || msg.op === 'decipher') {
          ejsWorker.postMessage(msg);
          return;
        }
        if (msg.op === 'bg_snapshot') {
          (0, eval)(msg.interpreter_js);
          const bg = window[msg.global_name];
          if (!bg || typeof bg.a !== 'function') {
            throw new Error('BotGuard global not found: ' + msg.global_name);
          }
          const webPoSignalOutput = [];
          const asyncSnap = await new Promise((resolve, reject) => {
            try {
              bg.a(
                msg.program,
                (fn) => resolve(fn),
                true,
                undefined,
                () => {},
                [[], []],
                undefined,
                false,
                undefined
              );
            } catch (e) {
              reject(e);
            }
          });
          const bgResp = await new Promise((resolve, reject) => {
            try {
              asyncSnap(
                (resp) => resolve(resp),
                [undefined, undefined, webPoSignalOutput, undefined]
              );
            } catch (e) {
              reject(e);
            }
          });
          this._webPoSignalOutput = webPoSignalOutput;
          this._minter = null;
          this._it = null;
          reply(id, true, bgResp, null);
        } else if (msg.op === 'bg_mint') {
          if (!this._webPoSignalOutput || typeof this._webPoSignalOutput[0] !== 'function') {
            throw new Error('BotGuard minter not initialized');
          }
          if (this._it !== msg.integrity_token || !this._minter) {
            this._minter = await this._webPoSignalOutput[0](b64ToU8(msg.integrity_token));
            this._it = msg.integrity_token;
          }
          const bytes = await this._minter(new TextEncoder().encode(msg.content_binding));
          reply(id, true, u8ToB64Url(bytes), null);
        } else {
          throw new Error('unknown op: ' + msg.op);
        }
      } catch (e) {
        reply(id, false, null, e && e.message ? String(e.message) : String(e));
      }
    }
  };

  window.chrome.webview.addEventListener('message', (ev) => {
    const data = typeof ev.data === 'string' ? JSON.parse(ev.data) : ev.data;
    window.__ember.dispatch(data);
  });
  reply(0, true, 'ready', null);
})();
"#;

/// What makes the page the solver, once it's there.
pub fn bootstrap() -> String {
    let worker_src = format!(
        "{EJS_LIB_JS}\nvar require = function(n) {{ return (lib.lib || lib.default || lib)[n]; }};\n{EJS_CORE_JS}\n{WORKER_HARNESS_JS}"
    );
    let worker_src_json = serde_json::to_string(&worker_src).expect("json");
    format!(
        "try {{\nwindow.__emberWorkerSrc = {worker_src_json};\n{HARNESS_JS}\n}} catch (e) {{ window.chrome.webview.postMessage(JSON.stringify({{ id: 0, ok: false, error: 'bootstrap: ' + (e && e.stack ? e.stack : String(e)) }})); }}"
    )
}
