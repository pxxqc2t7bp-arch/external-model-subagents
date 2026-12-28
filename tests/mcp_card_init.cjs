// Run with playwright-core and CHROME_BIN. Optional argument: extracted MCP HTML.
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');
const html = require('node:fs').readFileSync(process.argv[2] || 'ui/run.html', 'utf8');

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROME_BIN });
  try {
    const page = await browser.newPage();
    await page.evaluate(html => {
      const frame = document.createElement('iframe');
      frame.sandbox = 'allow-scripts';
      window.messages = [];
      window.send = payload => frame.contentWindow.postMessage({ jsonrpc: '2.0', ...payload }, '*');
      window.onmessage = ({ source, data }) => {
        if (source !== frame.contentWindow) return;
        messages.push(data);
        if (data.method === 'tools/call') {
          const args = data.params.arguments;
          if (args.action === 'reply' || args.action === 'steer') {
            send({ id:data.id, result:{structuredContent:{ok:true}} });
          }
          if (args.action === 'inspect' && !args.after) {
            send({ id:data.id, result:{ structuredContent:{
              run:{question_id:'q1'},events:[{seq:1,status:'input-required',text:'Branch?'}],seq:1,done:false
            }}});
          }
          return;
        }
        if (data.method !== 'ui/initialize') return;
        // Reject unsupported modes before replying, as a strict MCP Apps host would.
        const modes = data.params.appCapabilities.availableDisplayModes;
        if (!modes.every(m => ['inline', 'fullscreen', 'pip'].includes(m))) return;
        send({ id: data.id, result: { protocolVersion: data.params.protocolVersion,
          hostContext: { displayMode: 'inline', availableDisplayModes: ['inline'] } } });
      };
      frame.srcdoc = html;
      document.body.append(frame);
    }, html);
    await page.waitForFunction(() => messages.some(m => m.method === 'ui/notifications/initialized'), null, { timeout: 5000 });
    const frame = page.frames()[1];
    const expand = frame.locator('#expand');
    assert.equal(await expand.isHidden(), true);
    await page.evaluate(() => send({ method: 'ui/notifications/host-context-changed',
      params: { availableDisplayModes: ['inline', 'fullscreen'] } }));
    await expand.click({ timeout: 2000 });
    await page.waitForFunction(() => messages.some(m => m.method === 'ui/request-display-mode'), null, { timeout: 2000 });
    await page.evaluate(() => send({method:'ui/notifications/tool-input',params:{arguments:{binding:'demo',prompt:'Review'}}}));
    await page.evaluate(() => send({method:'ui/notifications/tool-result',params:{structuredContent:{
      runs:[{call_id:'a2a-test',binding:'demo',harness:'claude'}]
    }}}));
    const draft = frame.locator('#draft');
    await frame.getByText('等待答复',{exact:true}).waitFor({timeout:3000});
    await draft.fill('main');
    await draft.press('Enter');
    await page.waitForFunction(() => messages.some(m => m.params?.arguments?.action === 'reply'),null,{timeout:3000});
    await frame.locator('#send:disabled').waitFor({state:'visible',timeout:3000});
    await draft.fill('continue');
    await frame.locator('#send').click({timeout:3000});
    await page.waitForFunction(() => messages.some(m => m.params?.arguments?.action === 'steer'),null,{timeout:3000});
    const log = await page.evaluate(() => messages);
    assert.equal(log.some(m => m.params?.name === 'run_attach'),false);
    assert.deepEqual(log.find(m => m.params?.arguments?.action === 'reply').params.arguments,
      {call_id:'a2a-test',action:'reply',text:'main',question_id:'q1'});
    assert.deepEqual(log[0].params.appCapabilities.availableDisplayModes, ['inline', 'fullscreen']);
    assert.equal(log.filter(m => m.method === 'ui/notifications/initialized').length, 1);
    assert.equal(log.find(m => m.method === 'ui/request-display-mode').params.mode, 'fullscreen');
    const layoutPage = await browser.newPage();
    await layoutPage.evaluate(html => {
      const frame = document.createElement('iframe');
      frame.sandbox = 'allow-scripts';
      window.messages = [];
      window.send = payload => frame.contentWindow.postMessage({ jsonrpc: '2.0', ...payload }, '*');
      window.onmessage = ({ source, data }) => {
        if (source !== frame.contentWindow) return;
        messages.push(data);
        if (data.method === 'ui/initialize') {
          send({ id: data.id, result: { hostContext: { displayMode: 'inline' } } });
        }
      };
      frame.srcdoc = html;
      document.body.append(frame);
    }, html);
    await layoutPage.waitForFunction(() => messages.some(m => m.method === 'ui/notifications/initialized'), null, { timeout: 5000 });
    const layoutFrame = layoutPage.frames()[1];
    await layoutPage.evaluate(() => {
      send({ method: 'ui/notifications/tool-input', params: { arguments: { prompt: '检查运行记录' } } });
    });
    await layoutFrame.getByText('正在等待运行目标…').waitFor({ timeout: 2000 });
    const resize = (width, height) => layoutPage.locator('iframe').evaluate((el, size) => {
      [el.width, el.height] = size;
    }, [width, height]);
    for (const [w, h] of [[320, 150], [736, 224]]) {
      await resize(w, h);
      assert.equal(await layoutFrame.locator('#composer').isHidden(), true);
      assert.equal(await layoutFrame.locator('#waiting').evaluate(el =>
        el.scrollHeight <= el.clientHeight && el.getBoundingClientRect().bottom <= innerHeight), true);
    }
    async function respond(name, structuredContent) {
      await layoutPage.waitForFunction(name => messages.some(m => m.params?.name === name), name, { timeout: 2000 });
      await layoutPage.evaluate(({ name, structuredContent }) =>
        send({ id: messages.find(m => m.params?.name === name).id, result: { structuredContent } }),
      { name, structuredContent });
    }
    await respond('run_attach', { runs: [{ call_id: 'c123_1', status: 'running' }] });
    await respond('run_events', { events: [
      { type: 'started', seq: 1, t: 0, harness: 'codex', steering: 'live' },
      { type: 'message', seq: 2, t: 500, text: '正在检查' }
    ], done: false });
    await layoutFrame.locator('#draft').fill('第一行\n第二行\n第三行', { timeout: 2000 });
    for (const [w, h] of [[736, 224], [320, 224], [320, 150], [720, 520]]) {
      await resize(w, h);
      assert.equal(await layoutFrame.locator('.transcript').evaluate(el => {
        const log = el.getBoundingClientRect();
        const footer = document.querySelector('footer').getBoundingClientRect();
        return log.height >= (innerHeight === 150 ? 48 : 64) && log.bottom <= footer.top && footer.bottom <= innerHeight &&
          document.documentElement.scrollWidth <= innerWidth;
      }), true, `timeline and composer must fit at ${w}×${h}`);
    }
    console.log('Handshake, display modes and inline card layout passed');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
