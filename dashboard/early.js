// Inlined into index.html at build time (vite.config.ts, earlyData). Runs before the app's own code has downloaded:
// it asks for the opened page's code and its first data at once, so neither waits for the other. The app takes each
// answer once, by its exact URL (src/lib/api.ts, takeEarly), and asks again for anything it does not find here.
// Only a plain view is read ahead (a page, a time preset, a search); a link with filters or a selection loads as usual.
// The URLs must match what the pages ask for: see "early data" in src/lib/api.ts and the test in tests/early-data.spec.ts.
(function () {
  try {
    var q = new URLSearchParams(location.search);
    var keys = Array.from(q.keys());
    for (var i = 0; i < keys.length; i++) if (keys[i] !== 'page' && keys[i] !== 'range' && keys[i] !== 'q') return;
    var PAGES = ['Overview', 'Activity', 'Models', 'Harnesses', 'Projects', 'Cost', 'Threads', 'Agent Trees', 'Tool Calls', 'Quota and Resets', 'Storage', 'Data Quality', 'Settings', 'Search'];
    var page = q.get('page') || 'Overview';
    if (PAGES.indexOf(page) < 0) page = 'Overview';
    var MIN = 60000, HOUR = 3600000, DAY = 86400000;
    var RANGES = { '1h': HOUR, '6h': 6 * HOUR, '24h': DAY, '7d': 7 * DAY, '30d': 30 * DAY };
    var range = q.get('range');
    // The same window resolveFilters works out: a preset counts back from this minute; every page but Search opens on 7d.
    var preset = range === 'all' ? null : RANGES[range] ? range : page === 'Search' ? null : '7d';
    var minute = Math.floor(Date.now() / MIN) * MIN;
    var since = preset ? new Date(Math.floor((minute - RANGES[preset]) / MIN) * MIN).toISOString() : null;
    // useLiveTurns reads the last 15 days first, from the hour.
    var recent = new Date(Math.floor((Date.now() - 15 * DAY) / HOUR) * HOUR).toISOString();
    var url = function (route, timed, extra) {
      var p = new URLSearchParams();
      if (timed && since) p.set('since', since);
      for (var k in extra || {}) p.set(k, String(extra[k]));
      var s = p.toString();
      return '/api/v1/' + route + (s ? '?' + s : '');
    };
    var T = true;
    var lean = function (s) { return s ? { since: s, shape: 'lean', limit: 5000, offset: 0 } : { shape: 'lean', limit: 5000, offset: 0 }; };
    // usage/series as src/lib/usage.ts (seriesRequests) asks for it: local days in pieces of one clock offset, or one
    // request of fixed buckets for a finer chart. The time zone is the dashboard setting, else the browser's.
    var tz = 'UTC';
    try { tz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC'; } catch (e) { /* UTC */ }
    try { var saved = JSON.parse(localStorage.getItem('runtrace.settings') || '{}'); if (saved && saved.timezone) tz = saved.timezone; } catch (e) { /* default zone */ }
    var fmt = new Intl.DateTimeFormat('en-US', { timeZone: tz, hourCycle: 'h23', year: 'numeric', month: 'numeric', day: 'numeric', hour: 'numeric', minute: 'numeric', second: 'numeric' });
    var offsetAt = function (ms) {
      var p = {};
      fmt.formatToParts(new Date(ms)).forEach(function (x) { if (x.type !== 'literal') p[x.type] = Number(x.value); });
      return Math.round((Date.UTC(p.year, p.month - 1, p.day, p.hour % 24, p.minute, p.second) - Math.floor(ms / 1000) * 1000) / MIN);
    };
    var slicesOf = function (lo0, hi0) {
      var lo = lo0 === null ? Math.floor((Date.now() - 3 * 365 * DAY) / MIN) * MIN : lo0;
      var hi = hi0 === null ? Math.floor((Date.now() + DAY) / MIN) * MIN : hi0;
      var cuts = [], prevT = lo, prev = offsetAt(lo);
      for (var t = Math.min(hi, lo + 7 * DAY); ; t = Math.min(hi, t + 7 * DAY)) {
        var o = offsetAt(t);
        if (o !== prev) {
          var a = prevT, b = t;
          while (b - a > MIN) { var mid = Math.floor((a + b) / 2 / MIN) * MIN; if (mid <= a) break; if (offsetAt(mid) === prev) a = mid; else b = mid; }
          cuts.push(b); prev = o;
        }
        prevT = t;
        if (t >= hi) break;
      }
      var out = [], start = lo0;
      cuts.forEach(function (c) { out.push({ since: start, until: c - 1, offset: offsetAt(c - 1) }); start = c; });
      out.push({ since: start, until: hi0, offset: offsetAt(start === null ? lo : start) });
      return out;
    };
    var iso = function (ms) { return new Date(ms).toISOString(); };
    var series = function (by, from, to, res) {
      var slices = slicesOf(from === null ? null : Date.parse(from), to === null ? null : Date.parse(to));
      if (res === 'day') return slices.map(function (sl) {
        var p = new URLSearchParams();
        if (sl.since !== null) p.set('since', iso(sl.since));
        if (sl.until !== null) p.set('until', iso(sl.until));
        p.set('group_by', by); p.set('bucket_minutes', '1440');
        if (sl.offset) p.set('bucket_offset_minutes', String(-sl.offset));
        p.set('series_metric', 'total_tokens');
        return '/api/v1/usage/series?' + p.toString();
      });
      var size = res;
      while (slices.some(function (sl) { return sl.offset % size !== 0; })) size = size === 60 ? 15 : 5;
      var q = new URLSearchParams();
      if (from) q.set('since', from);
      if (to) q.set('until', to);
      q.set('group_by', by); q.set('bucket_minutes', String(size)); q.set('series_metric', 'total_tokens');
      return ['/api/v1/usage/series?' + q.toString()];
    };
    // The Overview's chart resolution for a preset, as autoResolution reads its span (to the next whole minute).
    var span = since ? Math.ceil(Date.now() / MIN) * MIN - Date.parse(since) : 0;
    var fine = span <= 2 * HOUR ? 5 : span <= 8 * HOUR ? 15 : span <= 14 * DAY ? 60 : 'day';
    var before = since ? { since: iso(Date.parse(since) - RANGES[preset]), until: iso(Date.parse(since) - 1) } : null;
    // The whole history is cut where the clock changes from the first recorded hour, which the page reads first, so
    // only a preset's own window (and the one before it) is asked for here.
    var overviewSeries = since ? series('model', since, null, fine).concat(series('model', before.since, before.until, fine)) : [];
    var harnessReads = [url('usage/harnesses', T)].concat(since ? series('harness', since, null, 'day') : []);
    if (before) harnessReads.push('/api/v1/usage/harnesses?since=' + encodeURIComponent(before.since) + '&until=' + encodeURIComponent(before.until));
    // Only what the first screen draws from. Big lists (every thread, agent or turn) are left to the page unless its
    // headline is computed from them: read early they would share the line with the app's own code and slow both.
    var plan = {
      // The headline, list and chart are summed by the service for the window (and the one before, for the change).
      Overview: overviewSeries.concat([url('overview', T), url('activity/hourly', T)]),
      Activity: [url('overview', T), url('activity/hourly', T), url('timeline', T, { limit: 25, offset: 0, include_content: 'false' })],
      Models: [url('models', T)],
      Harnesses: harnessReads.concat([url('quota/resets')]),
      Projects: [url('usage/projects', T), url('model-turns', false, lean(recent))],
      Cost: [url('overview', T), url('cost/coverage', T), url('models', T), url('activity/hourly', T), url('usage/projects', T), url('cost/prices')],
      Threads: [url('usage/efficiency', T), url('model-turns', false, lean(recent))],
      'Agent Trees': [],
      'Tool Calls': [url('usage/tools', T), url('usage/tool-summary', T), url('usage/tool-hours', T)],
      'Quota and Resets': [url('quota/live'), url('quota/windows'), url('quota/resets'), url('quota/notifications'), url('quota/samples', false, { since: new Date(Math.floor((minute - 7 * DAY) / HOUR) * HOUR).toISOString() })],
      Storage: [url('storage'), url('overview')],
      'Data Quality': [url('data-quality'), url('data-quality/fields'), url('models')],
      Settings: [url('budget'), url('quota/live')],
      Search: q.get('q') ? [url('search', T, { q: q.get('q'), limit: 25, offset: 0, include_content: 'true' })] : [],
    };
    // What the shell asks for on every page: quota alerts, the freshness dot and the filter lists, and the time track
    // on pages that filter by time.
    var shell = [url('quota/current'), url('timeline', false, { limit: 1, include_content: 'false' }), url('projects', false, { limit: 500 }), url('models'), url('usage/machines')];
    if (['Quota and Resets', 'Storage', 'Data Quality', 'Settings'].indexOf(page) < 0) shell.push(url('activity/hourly'));
    var early = (window.__rtEarly = {});
    var ask = function (u) { if (!early[u]) early[u] = fetch(u, { headers: { Accept: 'application/json' } }); };
    // The page's own first, since it is what the page draws first.
    (plan[page] || []).concat(shell).forEach(ask);
    var chunks = (window.__rtChunks || {})[page] || [];
    for (var c = 0; c < chunks.length; c++) {
      var link = document.createElement('link');
      link.rel = 'modulepreload';
      link.href = chunks[c];
      link.crossOrigin = '';
      document.head.appendChild(link);
    }
  } catch (e) { /* Reading ahead is only a head start. */ }
})();
