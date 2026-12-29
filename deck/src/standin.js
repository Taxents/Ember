// Stand-ins for Apple's and Spotify's players, for the tests: a faint bass tone in a real audio
// element, and the delays of a real player.
(() => {
  const nap = (a, b) => new Promise((r) => setTimeout(r, a + Math.random() * (b - a)));
  const LONG = { a: 40, b: 40, short: 14, longer: 15.2, extra: 30, real: 200, tune: 60, tune2: 60 };
  const made = {};
  const wav = (name) => {
    if (made[name]) return made[name];
    if (name === 'real' && window.REAL) return (made[name] = window.REAL);
    const hz = 8000, n = hz * (LONG[name] || 40), v = new DataView(new ArrayBuffer(44 + n * 2));
    const s = (o, t) => [...t].forEach((c, i) => v.setUint8(o + i, c.charCodeAt(0)));
    s(0, 'RIFF'); v.setUint32(4, 36 + n * 2, true); s(8, 'WAVEfmt '); v.setUint32(16, 16, true);
    v.setUint16(20, 1, true); v.setUint16(22, 1, true); v.setUint32(24, hz, true); v.setUint32(28, hz * 2, true);
    v.setUint16(32, 2, true); v.setUint16(34, 16, true); s(36, 'data'); v.setUint32(40, n * 2, true);
    for (let i = 0; i < n; i++) v.setInt16(44 + i * 2, Math.sin((i * 60 * 2 * Math.PI) / hz) * 650, true);
    if (name.startsWith('tune')) tune(v, hz, n, name === 'tune2' ? 0.18 : 0);
    return (made[name] = URL.createObjectURL(new Blob([v], { type: 'audio/wav' })));
  };
  // Something like music: notes at odd times, the same every time; `after` s later in the song.
  function tune(v, hz, n, after) {
    let seed = 7;
    const any = () => (seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0) / 2 ** 32;
    const s = new Float32Array(n);
    for (let at = after * hz; at < n; at += (0.08 + any() * 0.35) * hz) {
      const f = (60 + any() * 1500) * 2 * Math.PI / hz, loud = 2000 + any() * 8000, from = Math.floor(at);
      for (let i = 0; i < hz / 2 && from + i < n; i++) s[from + i] += loud * Math.exp((-i * 14) / hz) * Math.sin(i * f);
    }
    for (let i = 0; i < n; i++) v.setInt16(44 + i * 2, Math.max(-32000, Math.min(32000, s[i])), true);
  }
  const el = document.createElement('audio');
  const inPage = () => document.documentElement.append(el);

  window.standInApple = () => {
    inPage();
    const L = {}, say = (e) => (L[e] || []).forEach((f) => f({}));
    const S = { none: 0, playing: 2, paused: 3, completed: 10 };
    let queue = [], index = 0;
    const open = (from) => { el.src = wav(queue[index]); el.currentTime = from; };
    const mk = {
      isAuthorized: true, musicUserToken: 'u', playbackState: 0,
      get isPlaying() { return this.playbackState === S.playing; },
      get nowPlayingItemIndex() { return index; },
      get nowPlayingItem() { return { playbackDuration: LONG[queue[index]] * 1000 }; },
      get currentPlaybackTime() { return Math.floor(el.currentTime); },
      get currentPlaybackDuration() { return LONG[queue[index]] || 0; },
      get queue() { return { get length() { return queue.length; }, remove: (n) => queue.splice(n, 1) }; },
      set volume(v) { el.volume = v; },
      addEventListener: (e, f) => (L[e] = L[e] || []).push(f),
      async setQueue(o) { el.pause(); await nap(150, 400); queue = [...o.songs]; index = 0; open(o.startTime || 0); },
      async playLater(o) { queue.push(...o.songs); },
      async play() { await nap(40, 70); await el.play(); },
      async pause() { el.pause(); },
      async stop() { el.pause(); queue = []; },
      async seekToTime(t) { await nap(20, 40); el.currentTime = t; },
      async skipToNextItem() { await nap(200, 260); index++; open(0); await el.play(); },
    };
    el.onplaying = () => { mk.playbackState = S.playing; say('state'); };
    el.onpause = () => { mk.playbackState = S.paused; say('state'); };
    el.onended = async () => {
      if (index + 1 < queue.length) { index++; open(0); el.play(); } else { mk.playbackState = S.completed; say('state'); }
    };
    window.MusicKit = {
      PlaybackStates: S, PlaybackBitrate: { HIGH: 256 },
      Events: { playbackStateDidChange: 'state', nowPlayingItemDidChange: 'item', mediaPlaybackError: 'error', playbackTimeDidChange: 'time' },
      configure: async () => mk,
    };
    document.dispatchEvent(new Event('musickitloaded'));
  };

  window.standInSpotify = () => {
    let song = null, queue = [], L = {}, volume = 1;
    const uri = (id) => 'spotify:track:' + id;
    const state = () => song && { paused: el.paused, loading: el.readyState < 3, position: Math.round(el.currentTime * 1000),
      duration: LONG[song] * 1000, track_window: { current_track: { uri: uri(song), linked_from: null } } };
    const say = () => (L.player_state_changed || (() => {}))(state());
    const open = (id, from) => { song = id; el.src = wav(id); el.currentTime = from; el.volume = volume; return el.play(); };
    el.onplaying = el.onpause = el.onseeked = () => setTimeout(say, 20);
    el.onended = () => { if (queue.length) open(queue.shift(), 0); };
    window.Spotify = { Player: class {
      constructor(o) { volume = o.volume; o.getOAuthToken(() => {}); }
      addListener(e, f) { L[e] = f; }
      async connect() { await nap(50, 100); L.ready({ device_id: 'd' }); }
      async getCurrentState() { await nap(1, 5); return state(); }
      async setVolume(v) { await nap(5, 15); volume = el.volume = v; }
      async pause() { await nap(20, 40); el.pause(); }
      async resume() { await nap(90, 130); await el.play(); }
      async seek(ms) { await nap(90, 130); el.currentTime = ms / 1000; }
      async nextTrack() { await nap(150, 200); if (queue.length) await open(queue.shift(), 0); }
    } };
    window.fetch = async (url, o) => {
      await nap(80, 160);
      const path = url.split('/player/')[1];
      if (path.startsWith('play?')) { const b = JSON.parse(o.body); setTimeout(() => open(b.uris[0].split(':')[2], b.position_ms / 1000), 150 + Math.random() * 200); }
      if (path.startsWith('queue?')) queue.push(new URLSearchParams(path.slice(6)).get('uri').split(':')[2]);
      return { ok: true };
    };
    window.onSpotifyWebPlaybackSDKReady();
  };
})();
