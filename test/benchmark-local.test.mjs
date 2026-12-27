import assert from 'node:assert/strict';
import test from 'node:test';
import { endpoint, measurementGateway } from './metadata-fixture.mjs';

test('提交后丢失响应头再重放时，首个请求保留未知用量，成功重试独立计量', async t => {
  const cost = { queries:2, read:3, written:1 };
  let first = true;
  const upstream = await endpoint(t, async (req,res) => {
    for await (const chunk of req) assert.ok(chunk.length);
    if (first) {
      first = false;
      return res.destroy();
    }
    res.writeHead(200,{'x-test-usage':JSON.stringify(cost)}).end('ok');
  });
  const calls = [];
  const url = await measurementGateway(t,upstream,calls,0);
  const publish = () => fetch(url + '/v1/reuse',{ method:'POST', body:'batch' });
  await assert.rejects(publish());
  assert.equal(await (await publish()).text(),'ok');
  assert.deepEqual(calls.map(({route,status,cost}) => ({route,status,cost})), [
    { route:'/v1/reuse', status:null, cost:null },
    { route:'/v1/reuse', status:200, cost },
  ]);
  assert.ok(calls.every(call => call.start <= call.end));
});
