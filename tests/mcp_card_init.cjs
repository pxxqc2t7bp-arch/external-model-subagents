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
    console.log('Handshake and display modes passed');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
