'use strict';
// Listen Along's timed starts, the same for every service's player. Ember says what is to be heard
// when, on its own clock; how long a player takes to do as it's told is learned as it goes. The
// page says how its player is driven, in `d`:
//   place()       where it is, if it knows: { ms, at (page clock), playing }
//   load(id, ms)  gets a song ready at `ms` without a sound; done once it only has to be let go
//   go()          lets it go
//   jump(ms)      moves it
//   rate(r)       runs it a hair fast or slow (only some can)
//   skip()        goes on to the next song
//   halt()        goes quiet, the next song being due a little later
//   left()        ms to the end of the song
//   tell(p, moving)  says where it is
//   failed(id, x)
//   late          a first guess of what `go`, `jump` and `skip` take, in ms
const Timed = (post, d) => {
  // Off by up to this much (ms), a player that can runs a hair fast or slow instead of jumping.
  const GLIDE = 80;
  const KEY = 'ember.late';
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  // WebKit falls silent for some 200 ms whenever the speed changes: jumping is over sooner.
  const rate = window.webkit ? null : d.rate;

  let late = { ...d.late, ...(window.webkit && { go: 400, jump: 180 }) };
  try { late = { ...late, ...JSON.parse(localStorage.getItem(KEY)) }; } catch {}

  // Ember's clock is this far ahead of the page's: from the quickest of the last few round trips.
  let ahead = 0, trips = [], inStep = null, stepped = null;
  const now = () => performance.now() + ahead;
  const ask = () => post('clock', { t: performance.now() });

  let on = false, poll = 0, clock = 0;
  // Counts what was asked, so nothing done for an older wish gets in the way of a newer one.
  let turn = 0, moves = 0, dues = 0, moving = false;

  // At `t` on Ember's clock, to the millisecond. Whether it's still wanted then.
  async function until(t, wanted) {
    for (;;) {
      if (!wanted()) return false;
      const left = t - now();
      if (left <= 0) return true;
      if (left > 30) await sleep(Math.min(left - 25, 1000));
      else if (left > 5) await sleep(1);
    }
  }

  async function tell() {
    const p = await d.place();
    if (on && p) d.tell({ ...p, at: p.at + ahead }, moving);
  }

  // How far behind it is, given that `ms` was due at `at`.
  async function behind(ms, at, wanted) {
    const seen = [];
    for (let n = 0; n < 5 && wanted(); n++) {
      const p = await d.place();
      if (p && p.playing) seen.push(ms + (p.at + ahead - at) - p.ms);
      await sleep(60);
    }
    seen.sort((a, b) => a - b);
    return seen.length > 2 ? seen[seen.length >> 1] : null;
  }

  // What was just done should have put `ms` at `at`: whether it did says how long it takes.
  // `over`: it was asked for that much too late to manage.
  async function learn(what, ms, at, over, wanted) {
    await sleep(500);
    const b = await behind(ms, at, wanted);
    if (b === null || !wanted()) return;
    post('log', { message: `${what} was ${Math.round(b)} ms late (allowing ${Math.round(late[what])}, asked ${Math.round(over)} late)` });
    // A stall says nothing about the next time.
    if (Math.abs(b - over) > 1500) return;
    late[what] = Math.min(1500, Math.max(0, late[what] + 0.7 * (b - over)));
    try { localStorage.setItem(KEY, JSON.stringify(late)); } catch {}
  }

  // Something new is wanted: whatever was under way stops.
  function drop() {
    turn++; moves++; dues++;
    if (moving && rate) rate(1);
    moving = false;
  }

  async function cue(c) {
    drop();
    const mine = turn;
    moving = true;
    try {
      await inStep;
      if (mine !== turn) return;
      await d.load(c.id, c.ms);
      if (mine === turn) post('cued', { id: c.id });
    } catch (x) { if (mine === turn) { drop(); d.failed(c.id, x); } }
  }

  async function go(c) {
    const mine = turn, wanted = () => mine === turn;
    const over = Math.max(0, now() - (c.at - late.go));
    if (!(await until(c.at - late.go, wanted))) return;
    d.go();
    await learn('go', c.ms, c.at, over, wanted);
    if (wanted()) { moving = false; tell(); }
  }

  // Into step: `ms` is due at `at`.
  async function align(c) {
    const mine = ++moves, wanted = () => mine === moves;
    if (moving && rate) rate(1);
    moving = true;
    const p = await d.place();
    if (!wanted()) return;
    if (p && p.playing) {
      const b = c.ms + (p.at + ahead - c.at) - p.ms;
      if (rate && Math.abs(b) <= GLIDE) {
        const by = Math.abs(b) > 30 ? 0.01 : 0.005;
        rate(1 + Math.sign(b) * by);
        await sleep(Math.abs(b) / by);
        if (!wanted()) return;
        rate(1);
      } else {
        const at = now() + late.jump, ms = c.ms + (at - c.at);
        if (ms >= 0 && ms < p.ms + d.left()) {
          d.jump(ms);
          await learn('jump', ms, at, 0, wanted);
        }
      }
    }
    if (wanted()) { moving = false; tell(); }
  }

  // The next song is due at `at`. Its own service may have this one a little shorter or longer.
  async function due(c) {
    const mine = ++dues, wanted = () => mine === dues;
    await inStep;
    for (;;) {
      const first = Math.min(c.at - late.skip, now() + d.left());
      if (first - now() < 1500) break;
      if (!(await until(Math.min(first - 1400, now() + 5000), wanted))) return;
    }
    if (!wanted()) return;
    const end = now() + d.left();
    // It goes over by itself about then: nothing is smoother.
    if (Math.abs(end - c.at) < 250) return;
    if (end < c.at) {
      if (!(await until(end - 300, wanted))) return;
      d.halt();
    }
    const over = Math.max(0, now() - (c.at - late.skip));
    if (!(await until(c.at - late.skip, wanted))) return;
    moves++;
    const move = moves, still = () => wanted() && move === moves;
    moving = true;
    d.skip();
    await learn('skip', 0, c.at, over, still);
    if (still()) { moving = false; tell(); }
  }

  const commands = {
    sync(c) {
      if (on === c.on) return;
      on = c.on;
      drop();
      clearInterval(poll); clearInterval(clock);
      trips = [];
      if (!on) return;
      inStep = new Promise((r) => { stepped = r; });
      for (let n = 0; n < 6; n++) setTimeout(ask, n * 30);
      clock = setInterval(ask, 10000);
      poll = setInterval(tell, 400);
    },
    clock(c) {
      const t = performance.now();
      trips.push({ took: t - c.t, ahead: c.at - (t + c.t) / 2 });
      if (trips.length > 8) trips.shift();
      ahead = trips.reduce((a, b) => (b.took < a.took ? b : a)).ahead;
      if (trips.length >= 4 && stepped) { stepped(); stepped = null; }
    },
    cue, go, align, due,
  };
  return { commands, drop, tell, on: () => on };
};
