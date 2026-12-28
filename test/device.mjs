import assert from 'node:assert/strict';
import { administrator } from './administrator.mjs';
import { test } from 'node:test';
import { localMetadata } from './metadata-fixture.mjs';

test('管理员可独立登记、列出和撤销设备，读取凭据不会交给 cf 或授予写权限', async t => {
  const fixture = await localMetadata(t);
  const { device, mode, requests } = await administrator(t, fixture);
  const first = (await device('register', 'alpha')).stdout.trim();
  const second = (await device('register', 'beta')).stdout.trim();
  assert.ok(first.length > 32 && first !== second);
  await assert.rejects(device('register', 'alpha'), { code: 1, stdout: '' });
  assert.equal((await device('list')).stdout, 'alpha\nbeta\n');
  const read = async (value, route = '/v1/index', repo = 'example/production', query = {}) => {
    const response = await fetch(fixture.url + route, {
      method: 'POST', headers: { authorization: 'Bearer ' + value, 'content-type': 'application/json' },
      body: JSON.stringify({ identity: { repo }, ...query }),
    });
    return response.status;
  };
  assert.equal(await read(first), 200);
  assert.equal(await read(first, '/v1/index', 'other/cache'), 401);
  assert.equal(await read(first, '/v1/proofs', 'example/production', {hashes:['0'.repeat(32)]}), 401);
  assert.equal(await read(first, '/v1/publish'), 401);
  assert.equal(await read(first, '/v1/device'), 404);
  assert.equal(await read(first, '/v1/reuse-mode'), 404);
  assert.equal(await mode(), 'batch');
  for (const expected of ['single', 'batch']) {
    assert.equal(await mode(expected), expected);
    assert.equal(await mode(), expected);
    assert.equal(await read(first), 200);
    assert.equal(await read(second), 200);
  }
  await assert.rejects(mode('invalid'), {stdout:''});
  await assert.rejects(mode('--database', 'not-a-uuid', 'single'), {stdout:''});
  await device('revoke', 'alpha');
  assert.equal((await device('list')).stdout, 'beta\n');
  assert.equal(await read(first), 401);
  assert.equal(await read(second), 200);
  for (const token of [first, second]) assert.ok(!requests.join('').includes(token));
});
