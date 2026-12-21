// Run from the repository root after cargo build, with playwright-core and CHROME_BIN.
const { chromium } = require('playwright-core');
const { spawn, execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const assert = require('node:assert/strict');
const binary = process.env.MONITOR_BIN || 'target/debug/ext-models-mcp';
const root = fs.mkdtempSync(os.tmpdir() + '/monitor-ui-');
const dir = root + '/ext-models';
fs.mkdirSync(dir, { mode: 0o700 });
const id = 'c' + process.pid + '_1';
const first = {
  type: 'started',
  label: 'Target #1',
  harness: 'codex',
  model: 'gpt-test',
  mode: 'full',
  transport: 'codex app-server',
  steering: 'live',
};
function journal(id, events) {
  fs.writeFileSync(
    dir + '/' + id + '.events.jsonl',
    events.map((e, i) => JSON.stringify({ ...e, seq: i + 1, t: i * 12000 })).join('\n') + '\n',
    { mode: 0o600 },
  );
}
journal(id, [
  { ...first, task: '核验群成员可见范围与消息接收权限，检查事件订阅和应用配置' },
  {
    type: 'monitor',
    monitor: {
      confirmed: { effort: 'xhigh', service_tier: 'priority' },
      context: { used: 25000, limit: 100000 },
      usage: { input_tokens: 12450, output_tokens: 380 },
      current: { state: 'running', ttft_ms: 1234, t: 32000 },
      previous: { ttft_ms: 450, tps: 40, tpot_ms: 25, t: 6000 },
      task: { estimated: true, ttft_ms: 500, tps: 17, tpot_ms: 58.82 },
    },
  },
  { type: 'thinking', text: '   ' },
  { type: 'thinking', text: 'Checking group visibility\nReviewing message permissions' },
  { type: 'turn', turn: 1, state: 'started' },
  { type: 'tool_call', id: 'x', title: '读取配置', detail: 'read settings' },
  { type: 'tool_result', id: 'x', ok: true, summary: 'ok' },
  { type: 'thinking', text: '核对应用配置与可见范围。'.repeat(24) + '摘要结束', truncated: true },
  { type: 'tool_call', id: 'y', title: '查询群成员', detail: 'list' },
  { type: 'tool_result', id: 'y', ok: false, summary: '缺少读取权限' },
  { type: 'steer', text: '先列出缺失的权限，不再重试。', delivery: 'queued' },
  { type: 'steer', text: '先列出缺失的权限，不再重试。', delivery: 'live', queued_seq: 11 },
  { type: 'steer', text: '复核', delivery: 'queued' },
  { type: 'steer', text: '复核', delivery: 'queued' },
  { type: 'steer', text: '复核', delivery: 'undelivered', queued_seq: 14 },
  { type: 'steer', text: '复核', delivery: 'live' },
  { type: 'message', text: '已停止重试。管理员需要确认群成员读取权限和应用可见范围。' },
]);
journal('c999999_2', [
  { ...first, task: '复核启动参数' },
  {
    type: 'monitor',
    monitor: { requested: { service_tier: 'priority' }, confirmed: { effort: 'medium' } },
  },
  { type: 'status', state: 'completed', duration_ms: 11000 },
]);
let proc, browser;
// Dispatch through a real CLI process. Its private /bin/sh peer only replays
// the local protocol fixture. No network or user configuration is needed.
function recordFinishedRun() {
  fs.writeFileSync(
    root + '/app-server',
    `set -eu
read -r init
echo '{"id":1,"result":{"userAgent":"fixture"}}'
read -r ready
read -r thread
echo '{"id":2,"result":{"thread":{"id":"a"},"model":"verified-model","reasoningEffort":"max","serviceTier":"default"}}'
read -r turn
echo '{"id":3,"result":{"turn":{"id":"one"}}}'
echo '{"method":"modelRequest/started","params":{"threadId":"a","turnId":"one","requestId":"A"}}'
echo '{"method":"modelRequest/completed","params":{"threadId":"a","turnId":"one","requestId":"A","metrics":{"ttftMs":1200,"tpotMs":20,"tps":50}}}'
echo '{"method":"thread/tokenUsage/updated","params":{"threadId":"a","turnId":"one","tokenUsage":{"last":{"inputTokens":80,"outputTokens":4},"total":{"inputTokens":400,"outputTokens":17}}}}'
echo '{"method":"item/completed","params":{"threadId":"a","turnId":"one","item":{"type":"agentMessage","text":"Finished."}}}'
echo '{"method":"turn/completed","params":{"threadId":"a","turn":{"id":"one","status":"completed"}}}'
cat >/dev/null
`,
  );
  execFileSync(
    binary,
    [
      'run',
      '--cwd',
      root,
      '-H',
      'codex',
      '--task-name',
      '核对指标',
      '--rules',
      'off',
      '--ephemeral',
      'token=fixture_secret\n' + '任务说明。'.repeat(80) + '完整说明末句',
    ],
    {
      env: {
        HOME: root,
        TMPDIR: root,
        PATH: '/bin:/usr/bin',
        CODEX_BIN: '/bin/sh',
        DOUBAO_BIN: '/usr/bin/true',
      },
      timeout: 10000,
      stdio: 'pipe',
    },
  );
}
async function start() {
  proc = spawn(binary, ['ui', '--port', '0'], {
    env: {
      HOME: root,
      TMPDIR: root,
      PATH: process.env.PATH,
      ...(process.env.MONITOR_LIVE_HTML
        ? { EXT_MODELS_UI_HTML: process.cwd() + '/ui/sidecar.html' }
        : {}),
    },
  });
  return new Promise((resolve, reject) => {
    proc.once('error', reject);
    require('node:readline')
      .createInterface({ input: proc.stderr })
      .once('line', (buf) => {
        const url = String(buf).match(/http:\/\/127\.0\.0\.1:\d+/);
        url ? resolve(url[0]) : reject(Error(String(buf)));
      });
  });
}
(async () => {
  browser = await chromium.launch({
    executablePath:
      process.env.CHROME_BIN || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    headless: true,
  });
  const p = await browser.newPage({
    locale: 'zh-CN',
    viewport: { width: 952, height: 1000 },
    colorScheme: 'light',
  });
  p.setDefaultTimeout(6000);
  const errors = [];
  p.on('pageerror', (e) => {
    errors.push(e.message);
    console.error(e);
  });
  p.on('console', (msg) => {
    if (['warning', 'error'].includes(msg.type())) errors.push(msg.text() + ' ' + msg.location().url);
  });
  // Synthesize control permission and fixture clock. No real workers receive input.
  const startTime = Date.now() - 140000;
  let sent, sendCount = 0;
  await p.route('**/steer', (route) => {
    sendCount++;
    sent = route;
  });
  await p.route(/\/api\/runs(?:$|\/[^/]+\/events\?)/, async (route) => {
    try {
      const url = new URL(route.request().url());
      if (Number(url.searchParams.get('after')) > 0) {
        // Bound intercepted long polls so there is no pending fetch at teardown.
        url.searchParams.set('wait_ms', '200');
      }
      const response = await route.fetch({ url: url.toString() }),
        json = await response.json();
      if (json.runs)
        for (const run of json.runs) {
          run.controllable = true;
          if (run.call_id === id) run.started_ms = startTime;
          if (run.call_id === 'c999999_8') run.started_ms = startTime;
          if (run.call_id === 'c'+process.pid+'_9') run.started_ms = startTime+120000;
        }
      else json.controllable = true;
      await route.fulfill({ response, json });
    } catch {
      await route.abort().catch(() => {});
    }
  });
  const click = (s) => p.locator(s).click(),
    content = (s) => p.locator(s).innerText();
  const snapshot = async (name) => {
    if (process.env.SHOTS)
      await p.screenshot({ path: process.env.SHOTS + '/' + name + '.png', animations: 'disabled' });
  };
  const checkSize = async () =>
    assert.deepEqual(
      await p.evaluate(() =>
        [
          'body',
          '#workspace',
          '#overview',
          '#feedbar',
          '#footer',
          '.toolbar',
          '.transcript:not([hidden])',
        ].filter((s) => {
          const e = document.querySelector(s);
          return e && e.scrollWidth > e.clientWidth + 2;
        }),
      ),
      [],
    );
  await p.goto(await start());
  await p.getByText(/已停止重试/).waitFor();
  await snapshot('desktop');
  assert.equal(await p.locator('html').getAttribute('lang'), 'zh-CN');
  assert.ok(await p.locator('#meta-model').isVisible());
  assert.equal(await content('#meta-model'), 'gpt-test');
  assert.match(await content('#context'), /25%/);
  assert.match(await content('#tokens'), /输入 12,450.*输出 380.*合计 12,830/s);
  assert.match(await content('#requests'), /1\.234/);
  assert.match(await content('#requests'), /40/);
  assert.deepEqual(await p.locator('#stage .steer .caption').allTextContents(),
    ['用户引导 · 已注入', '用户引导 · 已注入', '用户引导 · 未送达']);
  assert.match(await content('#runtime'), /xhigh/);
  assert.match(await content('.run-item[aria-selected=false]'), /未上报/);
  assert.doesNotMatch(await content('#stage'), /无可用摘要/);
  assert.match(await content('#stage'), /Reviewing message/);
  assert.match(await content('#stage'), /缺少读取权限/);
  assert.match(await content('#stage'), /2 步/);
  await click('.thinking summary');
  await click('#all-events');
  assert.match(await content('#stage'), /无可用摘要/);
  assert.match(await content('#stage'), /摘要结束/);
  assert.equal(await p.locator('#stage .steer').count(), 3);
  await click('#key-events');
  await checkSize();
  await click('#desc-label');
  await p.getByText(/仅有摘要/).waitFor();
  await click('#rename');
  await p.fill('#new-name', '群权限核验');
  await click('#save-name');
  await p.waitForFunction(() => document.querySelector('#task-title').textContent === '群权限核验');
  await p.fill('#draft', '草稿甲');
  journal('c' + process.pid + '_3', [
    { ...first, task: '检查新任务' },
    { type: 'monitor', monitor: {
      streamed: 10,
      local_current: { state: 'running', estimated: true, ttft_ms: 420, tps: 20, tpot_ms: 50 },
      local_previous: { estimated: true, ttft_ms: 380 },
    } },
  ]);
  await p.locator('#new-runs').waitFor();
  assert.equal(await p.evaluate(() => document.activeElement.id), 'draft');
  assert.equal(await content('#task-title'), '群权限核验');
  await click('#new-runs');
  assert.equal(await content('#task-title'), '检查新任务');
  assert.match(await content('#context'), /≈ 18 tokens.*可见内容估算/);
  assert.match(await content('#tokens'), /输入 ≈ 8.*输出 ≈ 10.*合计 ≈ 18/s);
  assert.match(await content('#requests'), /本地轮次.*估算.*0\.42.*50.*20.*0\.38/s);
  await p.fill('#draft', '草稿乙');
  await click('#wide');
  assert.match(await content('[data-id="' + id + '"] .token-usage'), /12,830/);
  await snapshot('wide');
  await click('[data-id="' + id + '"]');
  await click('#split');
  assert.equal(await p.inputValue('#draft'), '草稿甲');
  const submitted = p.waitForRequest('**/steer');
  await p.press('#draft', 'Enter');
  const request = await submitted;
  await p.press('#draft', 'Enter');
  assert.ok(request.url().includes('/' + id + '/steer'));
  assert.equal(request.postDataJSON().text, '草稿甲');
  await p.fill('#draft', '甲的新草稿');
  await click('[data-id="c' + process.pid + '_3"]');
  assert.equal(await p.inputValue('#draft'), '草稿乙');
  await sent.fulfill({ json: { ok: true } });
  await p.waitForFunction((id) => !state.views.get(id).sending, id);
  assert.equal(await p.inputValue('#draft'), '草稿乙');
  await click('[data-id="' + id + '"]');
  assert.equal(await p.inputValue('#draft'), '甲的新草稿');
  assert.equal(sendCount, 1);
  await click('#cancel-btn');
  await click('#confirm-no');
  const handle = await p.locator('#resize').boundingBox();
  await p.mouse.move(handle.x + 5, handle.y + 70);
  await p.mouse.down();
  await p.mouse.move(handle.x + 40, handle.y + 70);
  await p.mouse.up();
  assert.ok(await p.evaluate(() => prefs.sidebarPercent > 33));
  await p.locator('#resize').press('ArrowRight');
  await click('#larger');
  await click('#larger');
  await p.mouse.move(2, 2);
  await click('#theme-btn');
  await click('#language-btn');
  await click('#all-events');
  assert.match(await content('#stage'), /No summary available/);
  await click('.thinking summary');
  await p.setViewportSize({ width: 1300, height: 1000 });
  await checkSize();
  await p.evaluate(() => {
    document.querySelector('.transcript:not([hidden])').scrollTop = 0;
  });
  await p.mouse.move(4, 4);
  await snapshot('dark');
  await click('#collapse');
  await p.evaluate(() => writes);
  await click('#wide');
  recordFinishedRun();
  await p.goto('about:blank');
  proc.kill();
  await p.goto(await start());
  await p.waitForFunction(
    () =>
      document.documentElement.lang === 'en' &&
      document.querySelector('#natural').textContent === '120%',
  );
  assert.equal(await p.locator('html').getAttribute('data-theme'), 'dark');
  assert.equal(await p.locator('#split').getAttribute('aria-pressed'), 'true');
  assert.ok(await p.locator('#sidebar').isHidden());
  await click('#collapse');
  assert.ok(await p.evaluate(() => prefs.sidebarPercent > 31));
  await click('[data-id="' + id + '"]');
  assert.equal(await content('#task-title'), '群权限核验');
  await p.setViewportSize({ width: 375, height: 760 });
  await p.waitForFunction(() => document.querySelector('#sidebar').getBoundingClientRect().right <= 0);
  assert.match(await content('#tokens'), /Input 12,450.*Output 380.*Total 12,830/s);
  await snapshot('mobile');
  await click('#drawer-btn');
  await p.locator('.drawer-open').waitFor();
  await p.keyboard.press('Escape');
  await checkSize();
  await click('#wide');
  await snapshot('narrow');
  await click('[data-id="c999999_2"]');
  await click('#config');
  assert.match(await content('#config-body'), /On\s+Unreported/);
  await click('#back-list');
  await p.locator('.run-item').filter({ hasText: '核对指标' }).click();
  assert.match(await content('#runtime'), /max.*Off/s);
  assert.ok(await p.locator('#meta-model').isVisible());
  assert.match(await content('#meta-model'), /verified-model/);
  assert.match(await content('#requests'), /1\.2\s+20\s+50/);
  assert.match(await content('#tokens'), /Input 400.*Output 17.*Total 417/s);
  assert.match(await content('#context'), /84 tokens/);
  await click('#desc-label');
  await p.locator('#desc-body').filter({ hasText: '完整说明末句' }).waitFor();
  assert.doesNotMatch(await content('#desc-body'), /fixture_secret/);
  await click('#rename');
  await p.fill('#new-name', '已验收');
  await p.press('#new-name', 'Enter');
  await p.waitForFunction(() => document.querySelector('#task-title').textContent === '已验收');
  await p.reload();
  await click('#wide');
  await p.locator('.run-item').filter({ hasText: '已验收' }).click();
  await click('#desc-label');
  await p.locator('#desc-body').filter({ hasText: '完整说明末句' }).waitFor();
  // Keep the old transcript accessible while controls and totals follow a resume.
  await p.setViewportSize({ width: 1100, height: 990 });
  await click('#split');
  const before='c999999_8', after='c'+process.pid+'_9';
  journal(before, [
    {...first,task:'Switch fixture',model:'old-model'},
    {type:'monitor',monitor:{usage:{input_tokens:100,output_tokens:20}}},
    {type:'message',text:'Old transcript'},
    {type:'status',state:'cancelled',duration_ms:50000,session_key:'abc123'},
  ]);
  await p.evaluate(()=>fetchRuns());
  await p.evaluate(id=>selectRun(id),before);
  const count=await p.locator('.run-item').count();
  const pending=await p.evaluate(()=>state.arrivals.size);
  journal(after, [
    {...first,task:'Switch fixture',model:'new-model',resume_key:'abc123'},
    {type:'monitor',monitor:{usage:{input_tokens:50,output_tokens:7}}},
    {type:'message',text:'Current transcript'},
  ]);
  await p.evaluate(()=>fetchRuns());
  await p.waitForFunction(id=>state.selectedId===id,after);
  assert.equal(await p.locator('.run-item').count(),count);
  assert.equal(await p.evaluate(()=>state.arrivals.size),pending);
  assert.match(await content('#tokens'),/Input 150.*Output 27.*Total 177/s);
  assert.match(await content('#elapsed'),/^01:/);
  assert.match(await content('#history-title'),/old-model → new-model/);
  await p.locator('#stage').filter({hasText:'Current transcript'}).waitFor();
  assert.match(await content('#stage'),/Switch model/);
  await click('#history-title');
  await p.locator('#history-list button').first().click();
  await p.waitForFunction(()=>document.querySelector('.transcript:not([hidden])').textContent.includes('Old transcript'));
  assert.ok(await p.locator('#cancel-btn').isHidden());
  await p.locator('#history-list button').last().click();
  await p.fill('#draft', 'Guide the current execution');
  const resumedSteer = p.waitForRequest('**/steer');
  await p.press('#draft', 'Enter');
  assert.ok((await resumedSteer).url().endsWith('/'+after+'/steer'));
  await sent.fulfill({json:{ok:true}});
  await p.waitForFunction(id=>!state.views.get(id).sending,after);
  let cancelled;
  await p.route('**/cancel',route=>{
    cancelled=route.request().url();
    return route.fulfill({json:{ok:true}});
  });
  await click('#cancel-btn');
  await Promise.all([p.waitForResponse(r=>r.url().endsWith('/cancel')),click('#confirm-yes')]);
  assert.ok(cancelled.endsWith('/'+after+'/cancel'));
  await p.reload();
  await p.waitForFunction(id=>state.cards.some(r=>r.call_id===id),after);
  assert.equal(await p.locator('.run-item').count(),count);
  assert.deepEqual(await p.evaluate(()=>{
    const rows=[
      {call_id:'one',harness:'codex',session_key:'s',started_ms:10,status:'cancelled'},
      {call_id:'two',harness:'claude',resume_key:'s',started_ms:20},
      {call_id:'three',harness:'codex',resume_key:'s',started_ms:20,status:'running'},
      {call_id:'four',harness:'codex',resume_key:'s',started_ms:30,status:'running'},
      {call_id:'five',harness:'codex',session_key:'s',started_ms:40},
    ];
    return sessionCards(rows).map(r=>r.call_id);
  }),['two','three','four','five']);
  assert.deepEqual(await p.evaluate(()=>sessionCards([
    {call_id:'legacy',harness:'codex',started_ms:10,status:'cancelled'},
    {call_id:'resume',harness:'codex',resume_key:'s',session_key:'s',started_ms:20},
  ]).map(r=>r.call_id)),['legacy','resume']);
  assert.deepEqual(errors, []);
  await p.close();
  console.log('monitor browser smoke passed');
})()
  .catch((e) => {
    console.error(e);
    process.exitCode = 1;
  })
  .finally(async () => {
    if (browser) await browser.close();
    if (proc) proc.kill();
    fs.rmSync(root, { recursive: true, force: true });
  });
