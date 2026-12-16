// The review page: listen to labelled candidates on one shared clock and
// record a choice against the comparison's current revision.
// Plain script, no build step, nothing loaded from another machine.
(() => {
  'use strict';

  const FADE_S = 0.03; // fade on every start, stop and switch
  const LEAD_S = 0.005; // how far ahead of "now" a start or switch is scheduled
  const HORIZON_S = 2.5; // loop passes are queued this far ahead
  const POLL_MS = 4000;
  const SCRUB_MS = 60; // shortest gap between voice restarts while dragging

  const $ = (id) => document.getElementById(id);
  const el = {
    root: document.documentElement,
    page: $('page'),
    overline: $('overline'),
    title: $('title'),
    question: $('question'),
    verdict: $('verdict'),
    notice: $('notice'),
    noticeText: $('notice-text'),
    noticeDismiss: $('notice-dismiss'),
    candidates: $('candidates'),
    mediaHint: $('media-hint'),
    wave: $('wave'),
    canvas: $('wave-canvas'),
    waveMessage: $('wave-message'),
    playButton: $('play'),
    playLabel: $('play-label'),
    timeNow: $('time-now'),
    timeTotal: $('time-total'),
    loop: $('loop'),
    context: $('context'),
    level: $('level'),
    note: $('note'),
    use: $('use'),
    none: $('none'),
    saveNote: $('save-note'),
    undo: $('undo'),
    status: $('status'),
    keys: $('keys'),
  };

  const view = {
    cmp: null,
    context: 'solo',
    active: null, // label of the candidate being heard
    loop: true,
    levelMatch: true,
    cursor: 0, // where playback starts and where Stop returns to, in seconds
    playing: false,
    origin: 0, // audio clock time at which the timeline read zero
    length: 0, // timeline length in seconds, fixed while a voice runs
    savedNote: '',
    busy: false,
    serverLost: false,
  };
  const media = new Map(); // asset id -> { status, buffer, peaks }
  const cards = new Map(); // label -> elements of one candidate control
  let ctx = null;
  let voice = null;
  let pump = 0;
  let frame = 0;
  let lastScrub = 0;
  let live = 0; // audio sources started and not yet ended
  let colors = null;

  // ---------------------------------------------------------------- lookups

  const byLabel = (label) => view.cmp.candidates.find((c) => c.label === label) || null;
  const activeCandidate = () => (view.cmp && view.active ? byLabel(view.active) : null);
  const entryOf = (candidate, context = view.context) => (candidate && candidate[context]) || null;
  const statusOf = (candidate) => {
    const entry = entryOf(candidate);
    if (!entry) return 'absent';
    const item = media.get(entry.asset);
    return item ? item.status : 'loading';
  };
  const usable = (candidate) => statusOf(candidate) === 'ready';
  const hasScene = () => view.cmp.candidates.some((c) => c.scene);
  const durationOf = (entry) => {
    const item = media.get(entry.asset);
    return item && item.buffer ? item.buffer.duration : entry.duration_s;
  };
  const levelOf = (entry) =>
    view.levelMatch && typeof entry.gain_db === 'number' ? Math.pow(10, entry.gain_db / 20) : 1;

  // Aligned candidates share one timeline as long as the longest of them.
  // Unrelated one-shots each run their own length.
  function timelineLength() {
    const active = entryOf(activeCandidate());
    if (view.cmp.switch_mode === 'restart') return active ? durationOf(active) : 0;
    let longest = 0;
    for (const candidate of view.cmp.candidates) {
      const entry = entryOf(candidate);
      if (entry && statusOf(candidate) !== 'missing' && statusOf(candidate) !== 'failed') {
        longest = Math.max(longest, durationOf(entry));
      }
    }
    return longest;
  }

  function positionAt(time) {
    let p = Math.max(0, time - view.origin);
    if (view.length <= 0) return 0;
    return view.loop ? p % view.length : Math.min(p, view.length);
  }

  const position = () => (view.playing && ctx ? positionAt(ctx.currentTime) : view.cursor);

  function clock(seconds) {
    const tenths = Math.max(0, Math.floor(seconds * 10 + 1e-6));
    const m = Math.floor(tenths / 600);
    const s = Math.floor((tenths % 600) / 10);
    return `${m}:${String(s).padStart(2, '0')}.${tenths % 10}`;
  }

  // ------------------------------------------------------------------ audio

  function ensureContext(event) {
    // Sound starts only from a real key press, click or tap.
    if (!event || !event.isTrusted) return null;
    if (!ctx) {
      ctx = new (window.AudioContext || window.webkitAudioContext)({ latencyHint: 'interactive' });
    }
    if (ctx.state !== 'running') ctx.resume();
    return ctx;
  }

  function schedule(v, when, offset) {
    if (offset >= v.buffer.duration) return;
    const source = ctx.createBufferSource();
    source.buffer = v.buffer;
    source.connect(v.gain);
    source.start(when, offset);
    const item = { source, when };
    v.sources.add(item);
    live += 1;
    source.onended = () => {
      v.sources.delete(item);
      live -= 1;
      el.root.dataset.sources = String(live);
    };
    el.root.dataset.sources = String(live);
  }

  function hold(param, at) {
    if (param.cancelAndHoldAtTime) {
      param.cancelAndHoldAtTime(at);
    } else {
      param.cancelScheduledValues(at);
      param.setValueAtTime(param.value, at);
    }
  }

  // Fade a voice out from `at` and stop everything it has queued.
  function release(v, at) {
    hold(v.gain.gain, at);
    v.gain.gain.linearRampToValueAtTime(0, at + FADE_S);
    for (const item of v.sources) item.source.stop(at + FADE_S + 0.005);
    setTimeout(() => v.gain.disconnect(), 500);
  }

  // Start the active candidate at timeline position `pos`, at audio clock
  // time `at`, and fade out whatever was playing. The clock is set so that
  // `pos` falls on `at`: an aligned switch therefore leaves it where it was.
  function beginVoice(at, pos) {
    const entry = entryOf(activeCandidate());
    view.length = timelineLength();
    if (pos >= view.length) pos = 0;
    view.origin = at - pos;
    const gain = ctx.createGain();
    gain.gain.setValueAtTime(0, at);
    gain.gain.linearRampToValueAtTime(levelOf(entry), at + FADE_S);
    gain.connect(ctx.destination);
    const previous = voice;
    voice = { entry, buffer: media.get(entry.asset).buffer, gain, sources: new Set(), next: view.origin + view.length };
    schedule(voice, at, pos);
    if (previous) release(previous, at);
    tick();
  }

  // Keep the loop queued ahead of the clock, or stop at the end of one pass.
  function tick() {
    if (!view.playing) return;
    const now = ctx.currentTime;
    if (!view.loop) {
      if (now - view.origin >= view.length) stopPlayback();
      return;
    }
    while (now - view.origin >= view.length) view.origin += view.length;
    while (voice.next < now + HORIZON_S) {
      schedule(voice, voice.next, 0);
      voice.next += view.length;
    }
  }

  function startPlayback(event) {
    if (view.playing || !usable(activeCandidate())) return;
    if (!ensureContext(event)) return;
    view.playing = true;
    beginVoice(ctx.currentTime + LEAD_S, view.cursor);
    pump = setInterval(tick, 100);
    frame = requestAnimationFrame(animate);
    render();
  }

  function stopPlayback() {
    if (!view.playing) return;
    view.playing = false;
    clearInterval(pump);
    cancelAnimationFrame(frame);
    release(voice, ctx.currentTime);
    voice = null;
    render();
  }

  function togglePlayback(event) {
    if (view.playing) stopPlayback();
    else startPlayback(event);
  }

  function selectCandidate(label, event) {
    const candidate = byLabel(label);
    if (!candidate || !usable(candidate) || label === view.active) return;
    view.active = label;
    if (view.playing) {
      const at = ctx.currentTime + LEAD_S;
      beginVoice(at, view.cmp.switch_mode === 'restart' ? 0 : positionAt(at));
      // From the key press or tap to the moment the new voice is scheduled.
      if (event && event.timeStamp) {
        el.root.dataset.switchMs = (performance.now() - event.timeStamp + LEAD_S * 1000).toFixed(1);
        el.root.dataset.outputLatencyMs = ((ctx.baseLatency + (ctx.outputLatency || 0)) * 1000).toFixed(1);
      }
    }
    render();
  }

  function setContext(context) {
    if (context === view.context || !view.cmp.candidates.some((c) => c[context])) return;
    const at = view.playing ? ctx.currentTime + LEAD_S : 0;
    const from = view.playing ? positionAt(at) : 0;
    view.context = context;
    if (!usable(activeCandidate())) {
      const first = view.cmp.candidates.find(usable);
      view.active = first ? first.label : view.active;
    }
    if (view.playing) {
      if (usable(activeCandidate())) beginVoice(at, from);
      else stopPlayback();
    }
    render();
  }

  function toggleLoop() {
    view.loop = !view.loop;
    if (view.playing) {
      const now = ctx.currentTime;
      while (now - view.origin >= view.length) view.origin += view.length;
      if (view.loop) {
        voice.next = view.origin + view.length;
        tick();
      } else {
        for (const item of voice.sources) if (item.when > now) item.source.stop();
      }
    }
    render();
  }

  function toggleLevel() {
    view.levelMatch = !view.levelMatch;
    if (view.playing) {
      const now = ctx.currentTime;
      hold(voice.gain.gain, now);
      voice.gain.gain.linearRampToValueAtTime(levelOf(voice.entry), now + FADE_S);
    }
    render();
  }

  // Move the start point. While playing, the voice follows.
  function seek(seconds, final) {
    const length = view.playing ? view.length : timelineLength();
    if (length <= 0) return;
    view.cursor = Math.min(Math.max(0, seconds), Math.max(0, length - 0.01));
    const now = performance.now();
    if (view.playing && (final || now - lastScrub >= SCRUB_MS)) {
      lastScrub = now;
      beginVoice(ctx.currentTime + LEAD_S, view.cursor);
    }
    render();
  }

  // ---------------------------------------------------------------- loading

  async function fetchComparison() {
    const res = await fetch('/api/comparison', { cache: 'no-store' });
    if (!res.ok) throw new Error(`comparison ${res.status}`);
    return (await res.json()).comparison;
  }

  // Decode on an offline context, which has no output and cannot sound.
  function decode(bytes, entry) {
    const Offline = window.OfflineAudioContext || window.webkitOfflineAudioContext;
    let offline;
    try {
      offline = new Offline(2, 1, Math.min(Math.max(entry.sample_rate, 8000), 96000));
    } catch (_) {
      offline = new Offline(2, 1, 48000);
    }
    return new Promise((resolve, reject) => {
      const pending = offline.decodeAudioData(bytes, resolve, reject);
      if (pending && pending.catch) pending.catch(reject);
    });
  }

  async function load(entry) {
    const item = { status: entry.available ? 'loading' : 'missing', buffer: null, peaks: null };
    media.set(entry.asset, item);
    fetch(`/api/peaks/${entry.asset}`, { cache: 'no-store' })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (data) item.peaks = Int8Array.from(data.peaks);
        render();
      })
      .catch(() => {});
    if (!entry.available) return;
    try {
      const res = await fetch(`/audio/${entry.asset}`, { cache: 'no-store' });
      if (!res.ok) {
        item.status = res.status === 410 ? 'missing' : 'failed';
      } else {
        item.buffer = await decode(await res.arrayBuffer(), entry);
        item.status = 'ready';
      }
    } catch (_) {
      item.status = 'failed';
    }
  }

  async function preload() {
    const entries = [];
    for (const candidate of view.cmp.candidates) {
      for (const context of ['solo', 'scene']) {
        if (candidate[context]) entries.push(candidate[context]);
      }
    }
    await Promise.all(
      entries.map((entry) =>
        load(entry).then(() => {
          // Move off a candidate whose audio turned out to be unplayable.
          const status = statusOf(activeCandidate());
          if (status === 'missing' || status === 'failed') {
            const first = view.cmp.candidates.find(usable);
            if (first && !view.playing) view.active = first.label;
          }
          render();
        }),
      ),
    );
    el.page.dataset.phase = 'ready';
    render();
  }

  // ----------------------------------------------------------------- writes

  const noteDirty = () => el.note.value.trim() !== view.savedNote;

  function describe(cmp) {
    if (cmp.state === 'chosen') return `${cmp.chosen} is the choice.`;
    if (cmp.state === 'none') return 'None of these is the recorded answer.';
    return 'No choice is recorded.';
  }

  function adopt(cmp, saved) {
    const first = !view.cmp;
    const note = cmp.note || '';
    // Typing that has not been saved survives a refresh from elsewhere.
    if (first || saved || !noteDirty()) el.note.value = note;
    view.savedNote = note;
    view.cmp = cmp;
  }

  function say(text, kind) {
    el.status.textContent = text;
    el.status.dataset.kind = kind || 'ok';
  }

  function notify(text, kind) {
    el.noticeText.textContent = text;
    el.notice.dataset.kind = kind;
    el.notice.hidden = false;
  }

  function serverLost() {
    view.serverLost = true;
    notify(
      `The review server is not answering. Run "sound-library compare open ${view.cmp ? view.cmp.id : '<id>'}" again, then reload this page.`,
      'lost',
    );
  }

  async function submit(path, body, done) {
    if (view.busy || !view.cmp) return;
    view.busy = true;
    render();
    try {
      const res = await fetch(path, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ revision: view.cmp.revision, ...body }),
      });
      const data = await res.json();
      if (res.ok) {
        adopt(data.comparison, true);
        el.notice.hidden = true;
        say(done(data.comparison), 'ok');
      } else if (data.comparison) {
        adopt(data.comparison, false);
        notify(
          `Not saved. This comparison changed after this page last read it. ${describe(data.comparison)} Decide again if you still want a change.`,
          'stale',
        );
        say('Not saved.', 'bad');
      } else {
        say(`Not saved. ${data.error ? data.error.message : ''}`.trim(), 'bad');
      }
    } catch (_) {
      serverLost();
      say('Not saved.', 'bad');
    } finally {
      view.busy = false;
      render();
    }
  }

  const withNote = (body) => (noteDirty() ? { ...body, note: el.note.value } : body);

  function chooseActive() {
    const label = view.active;
    if (!label || !view.cmp) return;
    if (view.cmp.state === 'chosen' && view.cmp.chosen === label && !noteDirty()) {
      say(`${label} is already the choice.`, 'ok');
      return;
    }
    submit('/api/choose', withNote({ label }), () => `Saved. ${label} is the choice.`);
  }

  const rejectAll = () => submit('/api/reject-all', withNote({}), () => 'Saved. None of these.');
  const saveNote = () => submit('/api/note', { text: el.note.value }, () => 'Note saved.');
  const undo = () => submit('/api/undo', {}, (cmp) => `Undone. ${describe(cmp)}`);

  async function poll() {
    if (!view.cmp || view.busy || document.visibilityState !== 'visible') return;
    try {
      const cmp = await fetchComparison();
      if (view.serverLost) {
        view.serverLost = false;
        el.notice.hidden = true;
      }
      if (cmp.revision !== view.cmp.revision && !view.busy) {
        adopt(cmp, false);
        notify(`Changed elsewhere. ${describe(cmp)}`, 'info');
        render();
      }
    } catch (_) {
      serverLost();
    }
  }

  // -------------------------------------------------------------- rendering

  function make(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text) node.textContent = text;
    return node;
  }

  function buildCandidates() {
    el.candidates.textContent = '';
    cards.clear();
    el.candidates.dataset.count = String(view.cmp.candidates.length);
    for (const candidate of view.cmp.candidates) {
      const button = make('button', 'candidate');
      button.type = 'button';
      button.dataset.label = candidate.label;
      const letter = make('span', 'letter', candidate.label);
      const body = make('span', 'cand-body');
      const title = make('span', 'cand-title', candidate.title);
      const note = make('span', 'cand-note', candidate.note || '');
      note.hidden = !candidate.note;
      const meta = make('span', 'cand-meta');
      const time = make('span', 'cand-time');
      const level = make('span', 'cand-level');
      const flag = make('span', 'cand-flag');
      meta.append(time, level, flag);
      body.append(title, note, meta);
      const badges = make('span', 'badges');
      const chosen = make('span', 'badge badge-chosen', 'Chosen');
      const pick = make('span', 'badge badge-pick', 'Agent pick');
      badges.append(chosen, pick);
      button.append(letter, body, badges);
      button.title = [candidate.title, candidate.note].filter(Boolean).join('\n');
      button.addEventListener('click', (event) => selectCandidate(candidate.label, event));
      el.candidates.append(button);
      cards.set(candidate.label, { button, time, level, flag, chosen, pick });
    }
    const n = view.cmp.candidates.length;
    const last = view.cmp.candidates[n - 1].label;
    el.keys.textContent = '';
    const hints = [
      [n > 1 ? `1–${n}` : '1', 'or'],
      [n > 1 ? `A–${last}` : 'A', 'switch'],
      ['Space', 'play or stop'],
      ['L', 'loop'],
      ['Enter', 'use the selected one'],
    ];
    for (const [key, what] of hints) {
      const hint = make('span', 'key-hint');
      hint.append(make('kbd', '', key), document.createTextNode(` ${what}`));
      el.keys.append(hint);
    }
  }

  const FLAGS = {
    loading: 'Loading',
    missing: 'Audio missing',
    failed: 'Could not be decoded',
  };

  function render() {
    const cmp = view.cmp;
    if (!cmp) return;
    el.root.dataset.audio = view.playing ? 'playing' : 'idle';

    document.title = `${cmp.title} · Sound comparison`;
    el.overline.textContent = [cmp.brief_title || cmp.brief_id, cmp.round_label].filter(Boolean).join(' · ');
    el.title.textContent = cmp.title;
    el.question.textContent = cmp.question || '';
    el.question.hidden = !cmp.question;
    el.verdict.dataset.state = cmp.state;
    el.verdict.textContent =
      cmp.state === 'chosen' ? `${cmp.chosen} chosen` : cmp.state === 'none' ? 'None of these' : 'No choice yet';

    const scene = hasScene();
    const missing = [];
    for (const candidate of cmp.candidates) {
      const card = cards.get(candidate.label);
      const status = statusOf(candidate);
      const entry = entryOf(candidate);
      const active = candidate.label === view.active;
      card.button.setAttribute('aria-pressed', String(active));
      card.button.disabled = status !== 'ready';
      card.button.dataset.status = status;
      card.button.dataset.playing = String(active && view.playing);
      card.time.textContent = entry ? clock(durationOf(entry)) : '';
      const offset = entry && view.levelMatch && typeof entry.gain_db === 'number' ? entry.gain_db : 0;
      card.level.textContent = Math.abs(offset) >= 0.05 ? `−${Math.abs(offset).toFixed(1)} dB` : '';
      card.level.hidden = !card.level.textContent;
      let flag = FLAGS[status] || '';
      if (status === 'absent') flag = view.context === 'scene' ? 'No scene mix' : 'In scene only';
      if (status === 'ready' && active && view.playing) flag = 'Playing';
      card.flag.textContent = flag;
      card.flag.hidden = !flag;
      card.chosen.hidden = !(cmp.state === 'chosen' && cmp.chosen === candidate.label);
      const picked = cmp.recommendation && cmp.recommendation.label === candidate.label;
      card.pick.hidden = !picked;
      if (picked) card.pick.title = cmp.recommendation.reason || 'Recommended by the agent';
      const said = [candidate.label, candidate.title];
      if (picked) said.push('agent pick');
      if (!card.chosen.hidden) said.push('chosen');
      if (flag) said.push(flag.toLowerCase());
      card.button.setAttribute('aria-label', said.join(', '));
      if (status === 'missing' || status === 'failed') missing.push(candidate.label);
    }
    el.mediaHint.hidden = missing.length === 0;
    if (missing.length) {
      const names = missing.join(', ');
      el.mediaHint.textContent =
        missing.length === cmp.candidates.length
          ? 'No audio could be loaded. The preview files are no longer on this machine, or their drive is not connected.'
          : `Audio for ${names} could not be loaded. The preview file is no longer on this machine, or its drive is not connected.`;
    }

    const ready = usable(activeCandidate());
    el.playButton.disabled = !ready;
    el.playButton.dataset.playing = String(view.playing);
    el.playLabel.textContent = view.playing ? 'Stop' : 'Play';
    el.loop.setAttribute('aria-pressed', String(view.loop));
    el.level.setAttribute('aria-pressed', String(view.levelMatch));
    el.context.hidden = !scene;
    for (const button of el.context.querySelectorAll('button')) {
      button.setAttribute('aria-pressed', String(button.dataset.context === view.context));
      button.disabled = !cmp.candidates.some((c) => c[button.dataset.context]);
    }

    const chosenHere = cmp.state === 'chosen' && cmp.chosen === view.active;
    el.use.textContent = !view.active ? 'Use this' : chosenHere && !noteDirty() ? `Using ${view.active}` : `Use ${view.active}`;
    el.use.disabled = view.busy || !view.active || !ready || (chosenHere && !noteDirty());
    el.none.disabled = view.busy || (cmp.state === 'none' && !noteDirty());
    el.undo.disabled = view.busy || !cmp.can_undo;
    el.saveNote.hidden = !noteDirty();
    el.saveNote.disabled = view.busy;

    renderTime();
    draw();
  }

  function renderTime() {
    const length = view.playing ? view.length : timelineLength();
    const now = position();
    el.timeNow.textContent = clock(now);
    el.timeTotal.textContent = ` / ${clock(length)}`;
    el.wave.setAttribute('aria-valuemax', length.toFixed(1));
    el.wave.setAttribute('aria-valuenow', now.toFixed(1));
    el.wave.setAttribute('aria-valuetext', `${clock(now)} of ${clock(length)}`);
  }

  function palette() {
    if (!colors) {
      const style = getComputedStyle(el.root);
      const read = (name) => style.getPropertyValue(name).trim();
      colors = { played: read('--accent'), rest: read('--wave'), line: read('--line'), head: read('--text'), mark: read('--muted') };
    }
    return colors;
  }

  // Tallest peak across the candidates of this context, so their relative
  // levels stay visible while the loudest fills the height.
  function tallestPeak() {
    let tallest = 1;
    for (const candidate of view.cmp.candidates) {
      const entry = entryOf(candidate);
      const item = entry && media.get(entry.asset);
      if (!item || !item.peaks) continue;
      for (const v of item.peaks) tallest = Math.max(tallest, Math.abs(v));
    }
    return tallest;
  }

  function draw() {
    if (!view.cmp) return;
    const box = el.wave.getBoundingClientRect();
    const ratio = window.devicePixelRatio || 1;
    const w = Math.max(1, Math.round(box.width * ratio));
    const h = Math.max(1, Math.round(box.height * ratio));
    if (el.canvas.width !== w || el.canvas.height !== h) {
      el.canvas.width = w;
      el.canvas.height = h;
    }
    const g = el.canvas.getContext('2d');
    const c = palette();
    g.clearRect(0, 0, w, h);
    const mid = Math.round(h / 2);
    g.fillStyle = c.line;
    g.fillRect(0, mid, w, Math.max(1, Math.round(ratio)));

    const entry = entryOf(activeCandidate());
    const item = entry && media.get(entry.asset);
    const length = view.playing ? view.length : timelineLength();
    el.waveMessage.hidden = Boolean(item && item.peaks);
    if (el.page.dataset.phase === 'loading') el.waveMessage.textContent = 'Loading audio';
    else el.waveMessage.textContent = entry ? 'No waveform for this candidate' : 'Nothing to play in this view';
    if (!item || !item.peaks || length <= 0) return;

    const pairs = item.peaks.length / 2;
    const span = Math.min(1, durationOf(entry) / length) * w;
    const reach = (mid - 6 * ratio) / tallestPeak();
    const step = 3 * ratio;
    const bar = 2 * ratio;
    const playedTo = (position() / length) * w;
    for (let x = 0; x < span; x += step) {
      const from = Math.min(pairs - 1, Math.floor((x / span) * pairs));
      const to = Math.min(pairs, Math.max(from + 1, Math.floor(((x + step) / span) * pairs)));
      let lo = 0;
      let hi = 0;
      for (let i = from; i < to; i += 1) {
        lo = Math.min(lo, item.peaks[2 * i]);
        hi = Math.max(hi, item.peaks[2 * i + 1]);
      }
      const top = mid - hi * reach;
      const height = Math.max(ratio, (hi - lo) * reach);
      g.fillStyle = x + bar <= playedTo ? c.played : c.rest;
      g.fillRect(x, top, bar, height);
    }
    // Start point, then the playhead over it.
    const startX = Math.round((view.cursor / length) * w);
    g.fillStyle = c.mark;
    g.fillRect(startX, 0, Math.max(1, Math.round(ratio)), 8 * ratio);
    g.fillRect(startX, h - 8 * ratio, Math.max(1, Math.round(ratio)), 8 * ratio);
    if (view.playing) {
      g.fillStyle = c.head;
      g.fillRect(Math.round(playedTo), 0, Math.max(1, Math.round(1.5 * ratio)), h);
    }
  }

  function animate() {
    renderTime();
    draw();
    frame = requestAnimationFrame(animate);
  }

  // ------------------------------------------------------------------ input

  function timeAtPointer(event) {
    const box = el.wave.getBoundingClientRect();
    const length = view.playing ? view.length : timelineLength();
    return ((event.clientX - box.left) / Math.max(1, box.width)) * length;
  }

  function bind() {
    el.playButton.addEventListener('click', (event) => togglePlayback(event));
    el.loop.addEventListener('click', toggleLoop);
    el.level.addEventListener('click', toggleLevel);
    for (const button of el.context.querySelectorAll('button')) {
      button.addEventListener('click', () => setContext(button.dataset.context));
    }
    el.use.addEventListener('click', chooseActive);
    el.none.addEventListener('click', rejectAll);
    el.saveNote.addEventListener('click', saveNote);
    el.undo.addEventListener('click', undo);
    el.note.addEventListener('input', render);
    el.noticeDismiss.addEventListener('click', () => {
      el.notice.hidden = true;
    });

    let dragging = false;
    el.wave.addEventListener('pointerdown', (event) => {
      if (event.button) return;
      dragging = true;
      el.wave.setPointerCapture(event.pointerId);
      seek(timeAtPointer(event), true);
    });
    el.wave.addEventListener('pointermove', (event) => {
      if (dragging) seek(timeAtPointer(event), false);
    });
    const drop = (event) => {
      if (!dragging) return;
      dragging = false;
      seek(timeAtPointer(event), true);
    };
    el.wave.addEventListener('pointerup', drop);
    el.wave.addEventListener('pointercancel', () => {
      dragging = false;
    });
    el.wave.addEventListener('keydown', (event) => {
      const length = view.playing ? view.length : timelineLength();
      const step = Math.max(0.1, length / 40) * (event.shiftKey ? 5 : 1);
      if (event.key === 'ArrowLeft') seek(position() - step, true);
      else if (event.key === 'ArrowRight') seek(position() + step, true);
      else if (event.key === 'Home') seek(0, true);
      else return;
      event.preventDefault();
    });

    const typing = (target) => target instanceof HTMLTextAreaElement || target instanceof HTMLInputElement;
    document.addEventListener('keydown', (event) => {
      if (!view.cmp || event.metaKey || event.ctrlKey || event.altKey || typing(event.target)) return;
      const key = event.key.length === 1 ? event.key.toLowerCase() : event.key;
      if (key === ' ') {
        event.preventDefault();
        if (!event.repeat) togglePlayback(event);
        return;
      }
      if (event.repeat) return;
      if (key === 'Enter') {
        // On any other control, Enter presses that control. That includes a
        // focused candidate that is not the selected one: it gets selected.
        const on = event.target;
        if (on instanceof HTMLButtonElement && on.dataset.label !== view.active) return;
        event.preventDefault();
        chooseActive();
        return;
      }
      if (key === 'l') {
        toggleLoop();
        return;
      }
      const list = view.cmp.candidates;
      const candidate = /^[1-9]$/.test(key) ? list[Number(key) - 1] : list.find((c) => c.label.toLowerCase() === key);
      if (candidate) {
        selectCandidate(candidate.label, event);
        cards.get(candidate.label).button.focus({ preventScroll: true });
      }
    });
    // Space on a focused button would otherwise press it on release.
    document.addEventListener('keyup', (event) => {
      if (event.key === ' ' && !typing(event.target)) event.preventDefault();
    });

    document.addEventListener('visibilitychange', poll);
    setInterval(poll, POLL_MS);
    if (window.ResizeObserver) new ResizeObserver(draw).observe(el.wave);
    else window.addEventListener('resize', draw);
  }

  async function boot() {
    el.root.dataset.audio = 'idle';
    try {
      adopt(await fetchComparison(), true);
    } catch (_) {
      el.title.textContent = 'This comparison could not be loaded';
      serverLost();
      return;
    }
    const cmp = view.cmp;
    view.context = cmp.candidates.every((c) => !c.solo) ? 'scene' : 'solo';
    const first = cmp.candidates.find((c) => entryOf(c)) || cmp.candidates[0];
    view.active = first.label;
    buildCandidates();
    bind();
    render();
    preload();
  }

  boot();
})();
