import assert from 'node:assert/strict';
import test from 'node:test';
import worker from '../cloudflare/worker.mjs';

test('HTTP and www redirect to HTTPS on the apex with the full path and query', async () => {
  for (const origin of ['http://hyagent.ai', 'https://www.hyagent.ai']) {
    const response = await worker.fetch(new Request(origin + '/docs/?q=test'));
    assert.equal(response.status, 301);
    assert.equal(response.headers.get('Location'), 'https://hyagent.ai/docs/?q=test');
  }
});

test('the site reads only public Pages files and keeps redirects on the apex', async (t) => {
  const fetch = t.mock.method(globalThis, 'fetch', async () =>
    Response.redirect('https://chrono-foundry.github.io/hya/docs/', 301));
  const response = await worker.fetch(new Request('https://hyagent.ai/docs', {
    method: 'HEAD',
    headers: { Cookie: 'private=1' },
  }));
  assert.deepEqual(fetch.mock.calls[0].arguments, [
    'https://chrono-foundry.github.io/hya/docs', { method: 'HEAD', redirect: 'manual' },
  ]);
  assert.equal(response.headers.get('Location'), 'https://hyagent.ai/docs/');
  fetch.mock.mockImplementation(async () => Response.redirect('https://hyagent.ai/docs/'));
  assert.equal((await worker.fetch(new Request('https://hyagent.ai/docs/'))).status, 502);
  assert.equal((await worker.fetch(new Request('https://hyagent.ai/', { method: 'POST' }))).status, 405);
  assert.equal(fetch.mock.callCount(), 2);
});
