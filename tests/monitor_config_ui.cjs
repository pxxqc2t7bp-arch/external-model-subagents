// Offline Playwright test. Run from the repository root with playwright-core and CHROME_BIN.
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const fs = require('node:fs');

(async () => {
  const browser = await chromium.launch({
    executablePath: process.env.CHROME_BIN || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  });
  try {
    const p = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1100, height: 900 } });
    p.setDefaultTimeout(3500);
    const errors = [];
    p.on('pageerror', e => errors.push(e.message));
    const run = { call_id: 'c123_1', harness: 'custom', model: 'legacy', status: 'completed',
      task: 'offline', duration_ms: 123, monitor: { requested: { effort: 'high' } } };
    const runs = [run];
    const started = { type: 'started', seq: 1, harness: run.harness, model: run.model, t: 0 };
    await p.route('**/*', route => {
      const path = new URL(route.request().url()).pathname;
      if (path === '/') return route.fulfill({ path: 'ui/sidecar.html', contentType: 'text/html' });
      if (path === '/api/runs') return route.fulfill({ json: { runs } });
      if (path.endsWith('/events')) return route.fulfill({ json: { events: [started], done: true } });
      return route.fulfill({ json: {} });
    });
    await p.goto('http://monitor.test/');
    const text = selector => p.locator(selector).textContent();
    async function check(model, effort) {
      await p.evaluate(() => fetchRuns());
      for (const selector of ['.run-item .model', '#meta-model']) assert.equal(await text(selector), model);
      for (const selector of ['.run-item .runtime', '#runtime'])
        assert.equal(await text(selector + ' b:first-of-type >> nth=0'), effort);
    }
    await check('legacy', '未上报');
    run.monitor = { config_version: 1, confirmed: { service_tier: 'priority' } };
    await check('未上报', '未上报');
    run.monitor.requested = { model: 'chosen', effort: 'high' };
    await check('chosen（请求值）', 'high（请求值）');
    assert.equal(await text('#runtime .fast-on b'), '开');
    run.monitor.confirmed.model = 'actual';
    await check('actual', 'high（请求值）');
    assert.equal(await text('#config-body tr:nth-child(2) td:last-child'), '未上报');
    run.monitor.confirmed = { effort: 'max', model: null, service_tier: 'default' };
    await check('chosen（请求值）', 'max');
    await p.click('#language-btn');
    await check('chosen (requested)', 'max');
    assert.equal(await text('#runtime span:last-child b'), 'Off');
    await p.click('#wide');
    run.monitor.confirmed.model = 'reported';
    await check('reported', 'max');
    assert.doesNotMatch(await text('.transcript'), /legacy/);

    Object.assign(run, { started_ms: 2000, resume_key: 'session' });
    const prior = { ...run, call_id: 'c123_0', started_ms: 1000, session_key: 'session',
      resume_key: null, monitor: { config_version: 1, requested: { model: 'reported', effort: 'low' } } };
    runs.push(prior);
    await check('reported', 'max');
    assert.match(await text('#history-list'), /reported \(requested\) · Effort low \(requested\)/);
    assert.match(await text('#history-list'), /Resume · reported · Effort max/);
    assert.match(await text('.transcript'), /Resume session/);
    prior.monitor.confirmed = { model: 'other', effort: 'medium' };
    await check('reported', 'max');
    assert.match(await text('#history-list'), /other · Effort medium/);
    assert.match(await text('.transcript'), /Switch model · other → reported/);

    // Exercise the embedded page without initializing an MCP host.
    const embedded = await browser.newPage();
    embedded.on('pageerror', e => errors.push(e.message));
    await embedded.route('**/*', route => route.abort());
    await embedded.setContent(fs.readFileSync('ui/run.html', 'utf8').replace('initialize();\n</script>', '</script>'));
    await embedded.evaluate(({started, run}) => {
      dispatchArgs = {};
      const member = newRun({...run, monitor: undefined}, 0, false);
      select(member);
      appendPage(member, { events: [started] });
    }, {started, run});
    assert.equal(await embedded.textContent('#model'), 'legacy');
    delete run.monitor.confirmed.model;
    await embedded.evaluate(monitor => appendPage(active, { events: [
      { type: 'monitor', seq: 2, monitor },
    ] }), run.monitor);
    assert.equal(await embedded.textContent('#model'), 'chosen（请求值） · Effort max');
    assert.doesNotMatch(await embedded.textContent('.transcript'), /legacy/);
    const turns = await browser.newPage();
    turns.setDefaultTimeout(3500);
    turns.on('pageerror', e => errors.push(e.message));
    await turns.setContent(fs.readFileSync('ui/subagents.html', 'utf8').replace('  initHost();', ''));
    const slots = [run, prior].map(({ harness, model, monitor }, slot) =>
      ({ slot, harness, model, monitor, state: 'completed', steps: [], reply_md: '' }));
    await turns.evaluate(slots => window.postMessage({
      jsonrpc: '2.0', method: 'ui/notifications/tool-result',
      params: { structuredContent: { kind: 'turn', turn: { turn_id: 't1', state: 'completed', slots } } }
    }, '*'), slots);
    await turns.waitForSelector('#tabs .tab');
    assert.equal(await turns.textContent('#hdr-meta'), 'custom · chosen（请求值） · Effort max');
    await turns.locator('#tabs .tab').last().click();
    assert.equal(await turns.textContent('#hdr-meta'), 'custom · other · Effort medium');
    assert.deepEqual(errors, []);
    console.log('monitor configuration UI passed');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
