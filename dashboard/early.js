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
    // Only what the first screen draws from. Big lists (every thread, agent or turn) are left to the page unless its
    // headline is computed from them: read early they would share the line with the app's own code and slow both.
    var plan = {
      // The whole history only when the window needs it; a recent window holds it back until the panels are in.
      Overview: [url('overview', T), url('activity/hourly', T), url('model-turns', false, lean(recent))].concat(since ? [] : [url('model-turns', false, lean(null))]),
      Activity: [url('overview', T), url('activity/hourly', T), url('timeline', T, { limit: 25, offset: 0, include_content: 'false' })],
      Models: [url('models', T)],
      Harnesses: [url('model-turns', T, { shape: 'lean', limit: 5000, offset: 0 }), url('quota/resets')],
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
