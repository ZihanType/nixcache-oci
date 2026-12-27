// 复用真实代理在暖轮提交的路径，使用独立运行做逐项对照，避免影响正常轮次的续期和回执。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';

export const emptyCost = () => ({worker:0, queries:0, read:0, written:0});

export function measure(total, delta) {
  total.worker++;
  total.queries += delta.queries;
  total.read += delta.read;
  total.written += delta.written;
}

function access({issuer, requestToken, url, claims}, identity) {
  return async (route, purpose, data, headers = {}) => {
    const digest = createHash('sha256');
    for (const field of [url, identity.repo, identity.run_id, identity.run_attempt,
                          identity.input_hash, identity.source_ref ?? '']) {
      const length = Buffer.alloc(8);
      length.writeBigUInt64BE(BigInt(Buffer.byteLength(field)));
      digest.update(length).update(field);
    }
    const audience = 'nixcache:' + purpose + ':' + digest.digest('hex');
    claims.run_id = identity.run_id;
    claims.run_attempt = identity.run_attempt;
    const signed = await fetch(issuer + '/token?audience=' + audience, {
      headers: {authorization:'Bearer ' + requestToken},
    });
    const {value} = await signed.json();
    const response = await fetch(url + '/v1/' + route, {
      method:'POST', headers:{
        authorization:'Bearer ' + value, 'content-type':'application/json', 'x-test-usage':'1', ...headers,
      },
      body:JSON.stringify(data),
    });
    const cost = JSON.parse(response.headers.get('x-test-usage'));
    const text = await response.text();
    return {status:response.status, cost, value:response.ok ? JSON.parse(text) : undefined};
  };
}

export async function checkRegistration(t, service, identity, items, registration) {
  // 在独立运行先用读请求建立同样的输入绑定。两组只计登记，不含建立轮次的开销。
  const other = {...identity, run_id:'124'};
  const single = access(service, other);
  const baseline = emptyCost();
  const root = items.find(item => item.fingerprint.includes('-root'));
  const existing = await single('lookup','read',{identity:other, store_hash:root.store_hash});
  assert.equal(existing.status, 200);
  for (const item of items) {
    const result = await single('prepare','publish',{identity:other, ...item});
    assert.ok(result.value.published);
    measure(baseline, result.cost);
  }
  t.diagnostic(`同一暖样本逐项 ${JSON.stringify(baseline)}，合批 ${JSON.stringify(registration)}`);
  for (const key of ['worker','queries','read','written']) assert.ok(registration[key] < baseline[key], key);

  // 原暖轮的成功路径必须参与正常续期。按 D1 的秒级账本精度跨过原始起点。
  const call = access(service, identity);
  await delay(Math.max(0, (existing.value.retained_at + 1) * 1000 - Date.now()));
  assert.equal((await call('publish-close','close',identity)).status, 200);
  const renewal = await call('renew','renew',{identity, carried:{}});
  assert.equal(renewal.status, 200);
  const renewed = await call('lookup','read',{identity, store_hash:root.store_hash});
  assert.equal(renewed.value.retained_at, renewal.value);
  assert.ok(renewed.value.retained_at > existing.value.retained_at);
  assert.deepEqual(renewed.value.entry, existing.value.entry);
  assert.equal(renewed.value.retain_until - renewed.value.retained_at, 3 * 86400);
  await checkMixed(service, {...identity, run_id:'125'}, items);
}

async function checkMixed(service, identity, items) {
  const [good, conflicting, denied] = items.filter(i => i.fingerprint.includes('-root'));
  const missing = '0'.repeat(32);
  const mixed = [
    good,
    {...good, store_hash:missing, fingerprint:good.fingerprint.replace(good.store_hash, missing)},
    {...conflicting, fingerprint:conflicting.fingerprint.replace('-root', '-other')},
    {...denied, public_key:'untrusted'},
  ];
  const batch_id = createHash('sha256').update(JSON.stringify(mixed)).digest('hex');
  const body = {identity, batch_id, items:mixed};
  const call = access(service, identity);
  const post = (request = body) => call('reuse','publish',request);
  assert.equal((await call('reuse','read',body)).status, 401);
  for (const changed of [{repo:'other/cache'}, {run_id:'326'}, {run_attempt:'3'}]) {
    assert.equal((await post({...body,identity:{...identity,...changed}})).status, 401);
  }
  const offline = await call('reuse','publish',body,{'x-test-maintenance':'maintenance'});
  assert.equal(offline.status,503);
  service.claims.workflow_ref = 'example/ci/.github/workflows/other.yml@refs/heads/main';
  assert.equal((await post()).status, 401);
  delete service.claims.workflow_ref;
  const before = await call('lookup','read',{identity, store_hash:conflicting.store_hash});
  const response = await post();
  assert.equal(response.status, 200);
  const [hit, miss, conflict, forbidden] = response.value;
  assert.ok(hit.Ok.published);
  assert.deepEqual(miss.Ok, {published:null,official:null,pending:false});
  assert.equal(conflict.Err,'conflict');
  assert.equal(forbidden.Err,'denied');
  const again = await post();
  assert.equal(again.cost.written,0);
  assert.deepEqual(again.value,response.value);
  assert.equal((await post({...body, items:[denied]})).status,401,'同一身份不能换入其他内容');
  const wrong = {...identity, input_hash:'0'.repeat(64)};
  assert.equal((await access(service,wrong)('reuse','publish',{...body, identity:wrong})).status,401);
  const after = await call('lookup','read',{identity, store_hash:conflicting.store_hash});
  assert.deepEqual(before.value,after.value);
  const diagnostics = await call('publish-status','publish',identity);
  assert.deepEqual(diagnostics.value,[{accepted:conflicting.fingerprint,submitted:mixed[2].fingerprint}]);

  // 无回执的冲突轮仍应续期正常项。三个根互不引用，不会因依赖保护而一同续期。
  await delay(Math.max(0, (before.value.retained_at + 1) * 1000 - Date.now()));
  assert.equal((await call('publish-close','close',identity)).status,200);
  assert.equal((await post()).status,401);
  const renewal = await call('renew','renew',{identity,carried:{}});
  for (const item of [good, conflicting, denied]) {
    const read = await call('lookup','read',{identity, store_hash:item.store_hash});
    assert.equal(read.value.retained_at,item === good ? renewal.value : before.value.retained_at);
  }
}

// 以另一轮的有效构建凭据重查刚隔离的签名路径，单项与批量预检均不能登记命中。
export async function checkIsolated(service, report, public_key, hash) {
  const identity = {...report.source.identity, run_id:'789', run_attempt:'1'};
  const call = access(service, identity);
  const {entry} = report.archive;
  const {store_path, references} = entry.narinfo_meta;
  const store_hash = store_path.split('/').at(-1).slice(0,32);
  const refs = references.map(name => '/nix/store/' + name).sort().join(',');
  const item = {store_hash, fingerprint:`1;${store_path};sha256:${hash};${entry.nar_size};${refs}`, public_key};
  const lookup = await call('lookup','read',{identity,store_hash});
  assert.equal(lookup.status,200);
  assert.ok(lookup.value === null);
  const items = [item];
  const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
  const batch = await call('reuse','publish',{identity,batch_id,items});
  const one = await call('prepare','publish',{identity,...item});
  assert.equal(batch.status,200);
  assert.equal(one.status,200);
  assert.ok(batch.value[0].Ok?.published === null,'批量预检错误复用被隔离路径');
  assert.ok(one.value.published === null,'逐项预检错误复用被隔离路径');
  assert.equal(batch.cost.written + one.cost.written,0,'失效路径不应登记为本轮复用');
}
