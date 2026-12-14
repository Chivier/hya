(() => {
  const root = document.documentElement;
  const store = (key, value) => { try { localStorage.setItem(key, value); } catch {} };

  // Scroll reveal
  const sections = document.querySelectorAll('.observe-section');
  if ('IntersectionObserver' in window) {
    const io = new IntersectionObserver((entries) => {
      entries.forEach((entry) => {
        if (entry.isIntersecting) {
          entry.target.classList.add('in-view');
          io.unobserve(entry.target);
        }
      });
    }, { threshold: 0.15 });
    sections.forEach((el) => io.observe(el));
  } else {
    sections.forEach((el) => el.classList.add('in-view'));
  }

  // Install tabs
  const installTabs = document.querySelectorAll('.install-tab');
  const heroCmd = document.getElementById('heroCmd');
  installTabs.forEach((tab) => {
    tab.addEventListener('click', () => {
      installTabs.forEach((t) => {
        t.classList.remove('active');
        t.setAttribute('aria-selected', 'false');
      });
      tab.classList.add('active');
      tab.setAttribute('aria-selected', 'true');
      tab.closest('.install-wrap').classList.toggle('has-choices', tab.hasAttribute('data-choices'));
      if (heroCmd) heroCmd.textContent = tab.getAttribute('data-cmd');
    });
  });

  // Copy buttons
  document.querySelectorAll('.copy-btn').forEach((btn) => {
    const el = document.getElementById(btn.getAttribute('data-copy-target'));
    const label = btn.querySelector('.copy-label');
    const original = label.innerHTML;
    let reset;
    btn.addEventListener('click', async () => {
      const text = el.textContent.trim();
      try {
        await navigator.clipboard.writeText(text);
      } catch {
        // Leave the command selected for manual copying if the browser denies access.
        window.getSelection()?.selectAllChildren(el);
        return;
      }
      if (el.textContent.trim() !== text) return;
      clearTimeout(reset);
      label.innerHTML = '<span data-en>Copied</span><span data-zh>已复制</span>';
      reset = setTimeout(() => { label.innerHTML = original; }, 1800);
    });
    if (el === heroCmd) {
      installTabs.forEach((tab) => tab.addEventListener('click', () => { label.innerHTML = original; }));
    }
  });

  // Terminal / WebUI: the same TUI, only the window chrome changes
  const termWindow = document.querySelector('.term-window');
  const winTabs = document.querySelectorAll('.term-tabs .win-tab');
  winTabs.forEach((tab) => {
    tab.addEventListener('click', () => {
      winTabs.forEach((t) => {
        t.classList.toggle('active', t === tab);
        t.setAttribute('aria-selected', String(t === tab));
      });
      if (termWindow) termWindow.dataset.surface = tab.dataset.surface;
    });
  });

  // Theme toggle
  const themeToggle = document.getElementById('themeToggle');
  if (themeToggle) {
    themeToggle.addEventListener('click', () => {
      const dark = root.getAttribute('data-theme') !== 'dark';
      if (dark) root.setAttribute('data-theme', 'dark');
      else root.removeAttribute('data-theme');
      store('hya:theme', dark ? 'dark' : 'light');
    });
  }

  // Language toggle (EN / 中); the head script picked the initial language
  const langBtns = document.querySelectorAll('.lang-btn');
  const setLang = (lang) => {
    root.dataset.lang = lang;
    root.lang = lang === 'zh' ? 'zh-CN' : 'en';
    langBtns.forEach((b) => {
      const on = b.getAttribute('data-lang') === lang;
      b.classList.toggle('active', on);
      b.setAttribute('aria-pressed', String(on));
    });
  };
  setLang(root.dataset.lang === 'zh' ? 'zh' : 'en');
  langBtns.forEach((btn) => {
    btn.addEventListener('click', () => {
      const lang = btn.getAttribute('data-lang');
      setLang(lang);
      store('hya:lang', lang);
    });
  });
})();

// 01 · Long horizon: a live session, modelled on hya's compaction (core_kernel/kernel/rewrite.rs).
// Tool calls and traces fill m; at 60% hya posts a goal checkpoint asking for a todo update; at 80%
// the traces spill to artifact:// and one marker takes their place: summary, <modified-files>/<read-files>
// paths, the user prompts verbatim and, last, the todo list re-rendered from session.todos (g).
// g and w live in the event log; between compactions g reaches the window only as todo tool results.
(() => {
  const panel = document.querySelector('#long-horizon .lh');
  if (!panel) return;
  const $ = (id) => document.getElementById(id);
  const WIN = 200; // window size, k tokens
  const CHECK = 0.6 * WIN;
  const TRIGGER = 0.8 * WIN;
  const HIST = 140; // chart samples
  const TICK = 380; // ms per event

  const todos = ['Pull Q3 feedback', 'Group recurring issues', 'Save summary counts', 'Cross-check edge cases',
    'Isolate proration credits', 'Tag SSO clock-skew retries', 'Draft findings', 'Link tickets to root causes',
    'Estimate impact', 'Review with billing notes', 'Write action list', 'Publish report'];
  const TODO_K = 0.3 + todos.length * 0.12; // rendered "Current todos:" list
  // [tool, argument, min k, max k, kind]; kind r = read path, w = file written
  const tools = [
    ['read', 'feedback/q3/2026-07.csv', 5, 12, 'r'], ['read', 'feedback/q3/2026-08.csv', 5, 12, 'r'],
    ['read', 'feedback/q3/2026-09.csv', 5, 12, 'r'], ['grep', '"refund" tickets/', 1.5, 5],
    ['grep', '"clock skew" logs/sso/', 2, 6], ['bash', 'python scripts/group.py --by issue', 2, 8],
    ['bash', 'rg -c proration tickets/', 1, 3], ['read', 'tickets/SUP-#.md', 1.5, 4, 'r'],
    ['read', 'tickets/SUP-#.md', 1.5, 4, 'r'], ['edit', 'reports/q3-feedback.md', 0.6, 2, 'w'],
    ['write', 'reports/q3-counts.json', 0.4, 1.2, 'w'], ['edit', 'reports/q3-actions.md', 0.6, 2, 'w'],
  ];
  const prompts = ['Also tag the SSO clock-skew retries', 'Split refunds by plan tier',
    'Keep the numbers in one table', 'Link each finding to its ticket'];

  let seed = 11;
  const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  const pick = (a) => a[Math.floor(rnd() * a.length)];
  // marker: s summary, f file paths, p prompts, g todos · transcript since the marker: q prompts, t tool calls
  const S = { s: 0, f: 0, p: 3.1, g: 0, q: 0, t: 8, secs: 0, cuts: 0, spilled: 0, since: 0, art: 0, done: 0,
    files: 0, file: '—', mod: new Set(), read: new Set(), hist: [], marks: [], n: 0, hot: false,
    chk: false, ask: false, log: [] };
  const SEGS = ['s', 'f', 'p', 'g', 'q', 't'];
  const total = () => SEGS.reduce((a, key) => a + S[key], 0);
  const paths = () => Math.min(S.mod.size, 100) + Math.min(S.read.size, 50);
  const k = (x) => (x < 10 ? x.toFixed(1) : Math.round(x)) + 'k';
  const both = (en, zh) => `<span data-en>${en}</span><span data-zh>${zh}</span>`;

  // one event of the session: [swatch, label html, note html, row class]
  function step() {
    S.n++;
    S.secs += 45 + rnd() * 90;
    let ev;
    const before = total();
    if (S.hot) { // compaction
      S.spilled += S.since; S.art++; S.cuts++;
      const traces = S.since, art = `artifact://q3-audit/t-${String(S.art).padStart(2, '0')}`;
      S.t = 0; S.since = 0;
      S.s = 6 + rnd() * 4;
      S.p += S.q; S.q = 0;
      S.f = paths() * 0.03;
      S.g = TODO_K;
      S.hot = false; S.chk = false;
      S.marks.push(S.n);
      ev = ['t', `context.compact <em>· ${traces} traces → ${art} · marker: ${both('summary + paths + prompts + todos', '摘要 + 路径 + prompt + 待办')}</em>`, `−${k(before - total())}`, 'cut'];
    } else if (!S.chk && before >= CHECK) { // kernel posts the goal checkpoint once per epoch
      S.chk = true; S.ask = true; S.t += 0.1;
      ev = ['c', `[hya] goal checkpoint <em>· ${both('update todo before the fold', '压缩前先更新待办')}</em>`, '60%', 'chk'];
    } else if (S.ask || rnd() < 0.1) { // todo tool: Event::TodosUpdated, and the full list returns as a tool result in m
      S.ask = false;
      const item = todos[S.done];
      S.done = (S.done + 1) % todos.length;
      const add = TODO_K * 0.9;
      S.t += add;
      ev = ['g', `todo <em>· #${todos.indexOf(item) + 1} ${item} → completed</em>`, `+${k(add)} · m`, 'todo'];
    } else if (rnd() < 0.05 && S.p + S.q < 7) {
      const add = 0.6 + rnd();
      S.q += add;
      ev = ['p', `prompt.user <em>· ${pick(prompts)}</em>`, `+${k(add)} · ${both('verbatim', '逐字')}`];
    } else {
      let [tool, arg, lo, hi, kind] = pick(tools);
      arg = arg.replace('#', 4100 + Math.floor(rnd() * 400));
      const add = lo + rnd() * (hi - lo);
      S.t += add; S.since++;
      if (kind === 'w') { S.files++; S.file = arg; S.mod.add(arg); S.read.delete(arg); }
      if (kind === 'r' && !S.mod.has(arg)) S.read.add(arg);
      ev = [kind === 'w' ? 'w' : 't', `${tool} <em>· ${arg}</em>`, `+${k(add)}${kind === 'w' ? ' · w' : ''}`, kind === 'w' ? 'file' : ''];
    }
    if (total() >= TRIGGER) S.hot = true;
    S.hist.push(total() / WIN * 100);
    if (S.hist.length > HIST) S.hist.shift();
    S.log.unshift(ev);
    S.log.length = Math.min(S.log.length, 4);
    return ev;
  }

  function row(ev, fresh) {
    const li = document.createElement('li');
    li.className = 'context-row' + (ev[3] ? ' is-' + ev[3] : '') + (fresh ? ' is-new' : '');
    li.innerHTML = `<div class="context-row-left"><i class="sw ${ev[0]}"></i><span class="context-row-label">${ev[1]}</span></div><span class="context-row-note">${ev[2]}</span>`;
    return li;
  }

  function flash(ids) {
    for (const id of ids) {
      const el = $(id);
      el.classList.remove('is-flash'); void el.offsetWidth; el.classList.add('is-flash');
      setTimeout(() => el.classList.remove('is-flash'), 900);
    }
  }

  function render(ev) {
    const used = total();
    for (const key of SEGS) {
      const el = $('lh-seg-' + key);
      el.style.width = (S[key] / WIN * 100).toFixed(2) + '%';
      el.style.minWidth = S[key] > 0 ? '4px' : '0';
    }
    const mk = ['s', 'f', 'p', 'g'].filter((key) => S[key] > 0);
    const mPct = mk.reduce((a, key) => a + S[key], 0) / WIN * 100;
    $('lh-brace').style.width = `max(${mPct.toFixed(2)}%, ${mk.length * 4}px)`;
    for (const key of ['s', 'f', 'g', 't']) $('lh-n-' + key).textContent = k(S[key]);
    $('lh-n-p').textContent = k(S.p + S.q);
    $('lh-used').textContent = k(used);
    $('lh-pct').textContent = Math.round(used / WIN * 100) + '%';
    panel.classList.toggle('is-hot', S.hot);

    const h = S.hist, X = (i) => (i / (HIST - 1) * 600).toFixed(1), Y = (v) => (100 - v).toFixed(1);
    const line = h.map((v, i) => `${i ? 'L' : 'M'}${X(i)} ${Y(v)}`).join('');
    $('lh-line').setAttribute('d', line);
    $('lh-area').setAttribute('d', `${line}L${X(h.length - 1)} 100L0 100Z`);
    const first = S.n - h.length + 1;
    $('lh-marks').innerHTML = S.marks.filter((m) => m >= first)
      .map((m) => `<line class="lh-mark" x1="${X(m - first)}" x2="${X(m - first)}" y1="0" y2="100"/>`).join('');
    const now = $('lh-now');
    now.style.left = (h.length - 1) / (HIST - 1) * 100 + '%';
    now.style.top = (100 - h[h.length - 1]) + '%';

    const t = Math.floor(S.secs);
    $('lh-clock').textContent = `${Math.floor(t / 3600)}:${String(Math.floor(t / 60) % 60).padStart(2, '0')}:${String(t % 60).padStart(2, '0')}`;
    $('lh-cuts').textContent = S.cuts;
    $('lh-art').textContent = `artifact://q3-audit/t-${String(S.art).padStart(2, '0')}`;
    $('lh-spilled').textContent = S.spilled;
    $('lh-todo').textContent = `◐ ${todos[S.done]}`;
    $('lh-done').textContent = `${S.done}/${todos.length}`;
    $('lh-survived').textContent = S.cuts;
    $('lh-file').textContent = S.file;
    $('lh-files').textContent = S.files;
    $('lh-paths').textContent = paths();

    const log = $('lh-log');
    if (ev) {
      log.prepend(row(ev, true));
      while (log.children.length > 4) log.lastElementChild.remove();
      if (ev[3] === 'cut') {
        panel.classList.add('is-cutting');
        const marker = $('lh-marker');
        marker.classList.remove('is-new'); void marker.offsetWidth; marker.classList.add('is-new');
        setTimeout(() => { panel.classList.remove('is-cutting'); marker.classList.remove('is-new'); }, 1200);
        flash(['lh-card-m', 'lh-card-g', 'lh-card-w']);
      } else if (ev[3] === 'todo') flash(['lh-card-g']);
      else if (ev[3] === 'file') flash(['lh-card-w']);
    } else {
      log.replaceChildren(...S.log.map((e) => row(e, false)));
    }
  }

  // a session already a few hours in
  while (S.hist.length < HIST || S.hot) step();
  render();

  const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
  let paused = reduce, visible = false, timer = 0;
  const btn = $('lh-play');
  const paint = () => {
    btn.setAttribute('aria-pressed', String(paused));
    btn.innerHTML = paused
      ? `<svg viewBox="0 0 10 10" aria-hidden="true"><path d="M2 1l7 4-7 4z"/></svg>${both('Play', '播放')}`
      : `<svg viewBox="0 0 10 10" aria-hidden="true"><path d="M2 1h2v8H2zM6 1h2v8H6z"/></svg>${both('Pause', '暂停')}`;
  };
  const loop = () => {
    timer = 0;
    if (paused || !visible || document.hidden) return;
    render(step());
    // hold on the checkpoint, on the 80% line before the cut, and after it
    const last = S.log[0][3];
    timer = setTimeout(loop, S.hot || last === 'cut' || last === 'chk' ? 1000 : TICK);
  };
  const run = () => { if (!timer) timer = setTimeout(loop, TICK); };
  btn.addEventListener('click', () => { paused = !paused; paint(); run(); });
  document.addEventListener('visibilitychange', run);
  if ('IntersectionObserver' in window) {
    new IntersectionObserver(([e]) => { visible = e.isIntersecting; run(); }, { threshold: 0.25 }).observe(panel);
  } else { visible = true; run(); }
  paint();
})();

// 04 · Work in swarm: hya-main fans a job out to helpers (depth 1); each helper runs a team (depth 2).
// Messages travel only along parent ⇄ child edges: tasks and follow-ups go down, handoff notes go up.
// A finished agent sleeps at zero tokens until its parent wakes it with a follow-up.
(() => {
  const panel = document.querySelector('#swarm .swarm-panel');
  if (!panel) return;
  const $ = (id) => document.getElementById(id);
  const stage = $('sw-stage'), cv = $('sw-canvas'), ctx = cv.getContext('2d');
  const TEAM = 12; // two columns of six under each helper
  const pkgs = ['auth', 'billing', 'cache', 'cli', 'config', 'db', 'events', 'gateway', 'jobs', 'mail',
    'metrics', 'search', 'session', 'storage', 'ui', 'webhooks'];
  const roles = ['hya-scout', 'hya-reviewer'];
  const notes = ['race on shared fixture, isolated', 'timer mock leak, fixed', '2 retries removed · 50/50 green',
    'clock skew in setup, pinned', 'not flaky: real bug, filed', 'port collision, now random', 'order-dependent, made hermetic'];
  const files = ['session', 'retry', 'login', 'refresh', 'queue', 'cursor', 'webhook', 'cache', 'export', 'limits'];
  const both = (en, zh) => `<span data-en>${en}</span><span data-zh>${zh}</span>`;
  const pad = (n) => String(n).padStart(2, '0');
  const followups = [both('follow-up: re-run with --repeat 50', '追问：用 --repeat 50 重跑'),
    both('follow-up: also sweep the e2e suite', '追问：再查一遍 e2e 测试'), both('follow-up: check CI history for misses', '追问：对照 CI 历史查漏'),
    both('follow-up: pin the fixes with regression tests', '追问：给修复补回归测试')];

  let seed = 7;
  const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  const range = (a, b) => a + rnd() * (b - a);
  const pick = (a) => a[Math.floor(rnd() * a.length)];

  let H = 16, helpers = [], pulses = [], feed = [], clock = 0, hands = 0, feedAt = 0, turn = false;
  const helperName = (g) => `hya-task-${pad(g + 1)}`;
  const memberName = (g, m) => `${roles[(g + m) % 2]}-${pad(g * TEAM + m + 1)}`;

  function reset() {
    H = stage.clientWidth < 560 ? 8 : 16;
    helpers = Array.from({ length: H }, (_, g) => ({
      g, state: 'idle', t: 0.25 + g * 0.22, queue: [], spawnT: 0, members: Array.from({ length: TEAM }, () => ({ state: 'idle', t: 0, wake: -1 })),
    }));
    pulses = []; feed = []; clock = 0; hands = 0;
    $('sw-d1').textContent = H; $('sw-d2').textContent = H * TEAM;
  }

  const send = (kind, g, m) => pulses.push({ kind, g, m, p: 0, dur: m < 0 ? 0.55 : 0.4 });
  const log = (row, prio) => { feed.push([prio, row]); if (feed.length > 24) feed.shift(); };

  function task(h) { // the helper takes a (new) task: wake the whole team, one by one
    h.state = 'run';
    h.queue = Array.from({ length: TEAM }, (_, i) => i);
    h.spawnT = 0.3;
    h.backlog = 14 + Math.floor(rnd() * 30); // test files left in this package
  }

  function step(dt) {
    clock += dt;
    for (const p of pulses) p.p += dt / p.dur;
    pulses = pulses.filter((p) => p.p < 1);
    for (const h of helpers) {
      const g = h.g;
      h.t -= dt;
      if (h.state === 'idle' && h.t <= 0) {
        task(h); send('down', g, -1);
        log(['k', `hya-main → ${helperName(g)} <em>· packages/${pkgs[g]}</em>`, both('task ↓', '任务 ↓')], 2);
      } else if (h.state === 'sleep' && h.t <= 0) {
        task(h); send('down', g, -1);
        log(['k', `hya-main → ${helperName(g)} <em>· ${pick(followups)}</em>`, both('wake ↓', '唤醒 ↓')], 2);
      } else if (h.state === 'hand' && h.t <= 0) {
        h.state = 'sleep'; h.t = range(1, 3);
      }
      if (h.state !== 'run') continue;
      h.spawnT -= dt;
      while (h.queue.length && h.spawnT <= 0) {
        const m = h.queue.shift(), a = h.members[m];
        a.state = 'run'; a.t = range(3, 9); a.wake = -1;
        send('down', g, m);
        h.spawnT += range(0.12, 0.45);
      }
      let busy = h.queue.length > 0;
      h.members.forEach((a, m) => {
        a.t -= dt;
        if (a.state === 'run' && a.t <= 0) {
          a.state = 'hand'; a.t = 0.7; hands++;
          send('up', g, m);
          const f = `${pkgs[g]}/test/${pick(files)}.spec.ts`;
          log(['h', `${memberName(g, m)} → ${helperName(g)} <em>· ${f}: ${pick(notes)}</em>`, both('asleep · 0 tok', '休眠 · 0 token')], 0);
        } else if (a.state === 'hand' && a.t <= 0) {
          a.state = 'sleep';
          if (h.backlog > 0) { h.backlog--; a.wake = range(0.4, 1.6); }
        } else if (a.state === 'sleep' && a.wake > 0) {
          a.wake -= dt;
          if (a.wake <= 0) {
            a.state = 'run'; a.t = range(3, 9); a.wake = -1;
            send('down', g, m);
            log(['k', `${helperName(g)} → ${memberName(g, m)} <em>· ${both('next', '下一个')}: ${pkgs[g]}/test/${pick(files)}.spec.ts</em>`, both('wake ↓', '唤醒 ↓')], 1);
          }
        }
        if (a.state === 'run' || a.state === 'hand' || a.wake > 0) busy = true;
      });
      if (!busy) { // whole team asleep: the helper hands back one note and sleeps
        h.state = 'hand'; h.t = 0.8; hands++;
        send('up', g, -1);
        log(['h', `${helperName(g)} → hya-main <em>· packages/${pkgs[g]}: ${both('package clean', '整个包已查完')}</em>`, both('asleep · 0 tok', '休眠 · 0 token')], 2);
      }
    }
  }

  // ---------- drawing
  let C = {}, L = {};
  const readColors = () => {
    const cs = getComputedStyle(document.documentElement);
    const v = (n) => cs.getPropertyValue(n).trim();
    C = { run: v('--state-running'), hand: v('--compaction'), sleep: v('--muted-mono'), ink: v('--ink'), rule: v('--rule-panel') };
  };
  function layout() {
    const w = stage.clientWidth;
    if ((w < 560 ? 8 : 16) !== H) reset();
    const p = w / (H * 3 - 1);
    const top = 22, mainS = 2.2 * p;
    const helperY = top + mainS + 3.4 * p, helperS = 1.6 * p;
    const teamY = helperY + helperS + 2.6 * p;
    const h = Math.ceil(teamY + 6 * p + 2);
    const dpr = window.devicePixelRatio || 1;
    cv.width = Math.round(w * dpr); cv.height = Math.round(h * dpr);
    cv.style.height = h + 'px';
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    L = { w, h, p, top, mainS, helperY, helperS, teamY, mx: w / 2 };
    const tops = [0, helperY - 18, teamY - 18];
    stage.querySelectorAll('.sw-depth').forEach((el) => { el.style.top = tops[+el.dataset.depth] + 'px'; });
  }
  const hx = (g) => (g * 3 + 1) * L.p;
  const memberXY = (g, m) => [(g * 3 + (m % 2)) * L.p, L.teamY + Math.floor(m / 2) * L.p];

  function sq(x, y, s, state, phase) {
    if (state === 'idle') return;
    if (state === 'sleep') {
      ctx.strokeStyle = C.sleep; ctx.globalAlpha = 0.75; ctx.lineWidth = 1;
      ctx.strokeRect(x + 0.5, y + 0.5, s - 1, s - 1);
      ctx.globalAlpha = 1;
      return;
    }
    ctx.fillStyle = state === 'hand' ? C.hand : C.run;
    ctx.globalAlpha = state === 'run' ? 0.78 + 0.22 * Math.sin(clock * 6 + phase) : 1; // streaming
    ctx.fillRect(x, y, s, s);
    ctx.globalAlpha = 1;
  }

  function draw() {
    const { w, h, p, top, mainS, helperY, helperS, teamY, mx } = L;
    ctx.clearRect(0, 0, w, h);
    const mainB = top + mainS;
    // edges: hya-main → each helper, helper → its team (one spine). No sibling edges.
    ctx.strokeStyle = C.rule; ctx.lineWidth = 1;
    ctx.beginPath();
    for (const hh of helpers) {
      if (hh.state === 'idle') continue;
      ctx.moveTo(mx, mainB); ctx.lineTo(hx(hh.g), helperY);
      const last = hh.members.reduce((a, s, m) => (s.state !== 'idle' ? m : a), -1);
      if (last >= 0) { ctx.moveTo(hx(hh.g), helperY + helperS); ctx.lineTo(hx(hh.g), memberXY(hh.g, last)[1] + p / 2); }
    }
    ctx.stroke();
    // agents
    const inset = 0.12 * p, s = p - 2 * inset;
    sq(mx - mainS / 2, top, mainS, 'run', 0);
    for (const hh of helpers) {
      sq(hx(hh.g) - helperS / 2, helperY, helperS, hh.state, hh.g);
      hh.members.forEach((a, m) => {
        const [x, y] = memberXY(hh.g, m);
        sq(x + inset, y + inset, s, a.state, hh.g * 13 + m);
      });
    }
    // messages in flight
    const ps = Math.max(3, 0.38 * p);
    for (const q of pulses) {
      const t = q.kind === 'down' ? q.p : 1 - q.p;
      let x, y;
      if (q.m < 0) { x = mx + (hx(q.g) - mx) * t; y = mainB + (helperY - mainB) * t; }
      else { x = hx(q.g); y = helperY + helperS + (memberXY(q.g, q.m)[1] + p / 2 - helperY - helperS) * t; }
      ctx.fillStyle = q.kind === 'down' ? C.ink : C.hand;
      ctx.fillRect(x - ps / 2, y - ps / 2, ps, ps);
    }
  }

  function row(ev, fresh) {
    const li = document.createElement('li');
    li.className = 'context-row' + (fresh ? ' is-new' : '');
    li.innerHTML = `<div class="context-row-left"><i class="sw ${ev[0]}"></i><span class="context-row-label">${ev[1]}</span></div><span class="context-row-note">${ev[2]}</span>`;
    return li;
  }
  function stats() {
    let total = 1, run = 1, sleep = 0;
    for (const hh of helpers) for (const a of [hh, ...hh.members]) {
      if (a.state === 'idle') continue;
      total++;
      if (a.state === 'run' || a.state === 'hand') run++; else sleep++;
    }
    $('sw-total').textContent = total; $('sw-run').textContent = run;
    $('sw-sleep').textContent = sleep; $('sw-hand').textContent = hands;
  }
  function pushFeed(fresh) { // at most one row every 0.7s; helper-level events first
    if (!feed.length) return;
    turn = !turn; // alternate depth-1 and depth-2 traffic, newest first
    let best = feed.length - 1;
    for (let i = feed.length - 1; i >= 0; i--) if ((feed[i][0] === 2) === turn) { best = i; break; }
    const [, ev] = feed.splice(best, 1)[0];
    if (feed.length > 8) feed.splice(0, feed.length - 8);
    const el = $('sw-log');
    el.prepend(row(ev, fresh));
    while (el.children.length > 3) el.lastElementChild.remove();
  }

  // ---------- run
  readColors(); reset(); layout();
  for (let i = 0; i < 400; i++) { step(0.1); if (i % 7 === 0) pushFeed(false); } // the sweep is already under way
  draw(); stats();

  const reduce = matchMedia('(prefers-reduced-motion: reduce)').matches;
  let paused = reduce, visible = false, raf = 0, last = 0;
  const btn = $('sw-play');
  const paint = () => {
    btn.setAttribute('aria-pressed', String(paused));
    btn.innerHTML = paused
      ? `<svg viewBox="0 0 10 10" aria-hidden="true"><path d="M2 1l7 4-7 4z"/></svg>${both('Play', '播放')}`
      : `<svg viewBox="0 0 10 10" aria-hidden="true"><path d="M2 1h2v8H2zM6 1h2v8H6z"/></svg>${both('Pause', '暂停')}`;
  };
  const frame = (now) => {
    raf = 0;
    if (paused || !visible || document.hidden) return;
    const dt = Math.min(0.1, (now - (last || now)) / 1000);
    last = now;
    step(dt); draw();
    feedAt += dt;
    if (feedAt >= 0.7) { feedAt = 0; pushFeed(true); stats(); }
    raf = requestAnimationFrame(frame);
  };
  const run = () => { if (!raf && !paused && visible && !document.hidden) { last = 0; raf = requestAnimationFrame(frame); } };
  btn.addEventListener('click', () => { paused = !paused; paint(); run(); });
  document.addEventListener('visibilitychange', run);
  new MutationObserver(() => { readColors(); draw(); }).observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
  if ('ResizeObserver' in window) new ResizeObserver(() => { layout(); draw(); }).observe(stage);
  if ('IntersectionObserver' in window) {
    new IntersectionObserver(([e]) => { visible = e.isIntersecting; run(); }, { threshold: 0.2 }).observe(panel);
  } else { visible = true; run(); }
  paint();
})();
