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

export function access({issuer, requestToken, url, claims}, identity) {
  return async (route, purpose, data, headers = {}) => {
    const digest = createHash('sha256');
    const fields = [url, identity.repo, identity.run_id, identity.run_attempt];
    if (purpose !== 'gc') fields.push(identity.input_hash, identity.source_ref ?? '');
    for (const field of fields) {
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
  // 在已发布整组依赖后查询一份未登记的根。单个未命中不能读完整组已有路径。
  const missing = '0'.repeat(32);
  const itemsMissing = [{...root, store_hash:missing, fingerprint:root.fingerprint.replace(root.store_hash, missing)}];
  const batch_id = createHash('sha256').update(JSON.stringify(itemsMissing)).digest('hex');
  const absent = await single('reuse', 'publish', {identity:other, batch_id, items:itemsMissing});
  assert.deepEqual(absent.value[0].Ok, {published:null,official:null,pending:false});
  t.diagnostic(`已知 ${items.length} 条路径时，一次批量未命中读取 ${absent.cost.read} 行`);
  assert.ok(absent.cost.read < items.length, '单个未命中读取了整组已有路径');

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
  await checkCancellation(service, {...identity, run_id:'126'}, root);
  await checkMixed(service, {...identity, run_id:'125'}, items);
  await service.mode('single');
  await checkMixed(service, {...identity, run_id:'129'}, items, true);
  await checkRerun(t,service,{...identity,run_id:'127',run_attempt:'1'},items);
}

async function checkMixed(service, identity, items, single = false) {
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
  if (single) {
    assert.ok(response.value.every(result => result.Err === 'recheck'));
    const prepare = item => call('prepare','publish',{identity,...item});
    assert.equal((await call('prepare','read',{identity,...good})).status,401);
    const [accepted, absent, conflict, denied] = await Promise.all(mixed.map(prepare));
    assert.deepEqual(accepted.value.published, (await call('lookup','read',{identity,store_hash:good.store_hash})).value);
    assert.deepEqual(absent.value,{published:null,official:null,pending:false});
    assert.equal(conflict.status,409);
    assert.equal(denied.status,401);
    await service.mode('batch');
    const replay = await prepare(good);
    assert.deepEqual(replay.value,accepted.value);
    assert.equal(replay.cost.written,0);
    const original = await post();
    assert.equal(original.cost.written,0,'恢复批量后重放原请求不能重复登记已成功的逐项结果');
  } else {
    const [hit, miss, conflict, forbidden] = response.value;
    assert.ok(hit.Ok.published);
    assert.deepEqual(miss.Ok, {published:null,official:null,pending:false});
    assert.equal(conflict.Err,'conflict');
    assert.equal(forbidden.Err,'denied');
    const again = await post();
    assert.equal(again.cost.written,0);
    assert.deepEqual(again.value,response.value);
  }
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
  assert.equal((await call('prepare','publish',{identity,...good})).status,401);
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
  await service.mode('single');
  const redirected = await call('reuse','publish',{identity,batch_id,items});
  assert.deepEqual(redirected.value,[{Err:'recheck'}]);
  const one = await call('prepare','publish',{identity,...item});
  assert.equal(batch.status,200);
  assert.equal(one.status,200);
  assert.ok(batch.value[0].Ok?.published === null,'批量预检错误复用被隔离路径');
  assert.ok(one.value.published === null,'逐项预检错误复用被隔离路径');
  assert.equal(batch.cost.written + one.cost.written,0,'失效路径不应登记为本轮复用');
}

// 取消已登记但未能送达回执的构建。关轮响应丢失后重试和过迟到达的正常收尾都不能刷新账本。
async function checkCancellation(service, identity, root) {
  const call = access(service, identity);
  const items = [root];
  const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
  const register = () => call('reuse', 'publish', {identity, batch_id, items});
  const stored = (await register()).value[0].Ok.published;
  const cancel = () => call('publish-cancel', 'cancel', identity);
  assert.equal((await cancel()).status, 200);
  assert.equal((await cancel()).cost.written, 0);
  assert.equal((await register()).status, 401);
  assert.equal((await call('publish-close', 'close', identity)).status, 200);
  assert.equal((await call('renew', 'renew', {identity, carried:{}})).status, 409);
  const observed = await call('lookup', 'read', {identity, store_hash:root.store_hash});
  assert.deepEqual(observed.value, stored);
}

// 只有两棵独立的根命中。下一天重跑时只携带第一棵，另一棵遗漏回执。
// 本次另一个平台登记第三棵后中断，第四棵从未登记，不能凭回执请求续期。
async function checkRerun(t,service,old,items) {
  const day = 86400;
  const closed = Math.floor(Date.now()/1000) + day;
  const [a,b,c,d] = items.filter(i=>i.fingerprint.includes('-root'));
  const next = {...old,run_attempt:'2'};
  const gc = {repo:old.repo,run_id:'128',run_attempt:'1'};
  const at = (identity,now) => async (route,purpose,data) => {
    const maintenance = purpose==='gc';
    Object.assign(service.claims,{iat:now,nbf:now,exp:now+300,event_name:maintenance?'schedule':'repository_dispatch',
      workflow_ref:'example/ci/.github/workflows/'+(maintenance?'gc':'build')+'.yml@refs/heads/main'});
    return access(service,identity)(route,purpose,data,{'x-test-time':String(now)});
  };
  const register = async (send,identity,items) => {
    const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
    return send('reuse','publish',{identity,batch_id,items});
  };
  const first = at(old,closed);
  const result = await register(first,old,[a,b]);
  assert.ok(result.value.every(item=>item.Ok?.published));
  assert.equal((await first('publish-close','close',old)).status,200);
  const now = closed + day;
  const rerun = at(next,now);
  const read = async item => (await rerun('lookup','read',{identity:next,store_hash:item.store_hash})).value;
  const before = await Promise.all([a,b,c,d].map(read));
  assert.ok((await register(rerun,next,[c])).value[0].Ok?.published);
  assert.equal((await rerun('publish-close','close',next)).status,200);
  const request = {identity:next,carried:{1:[a.store_hash,d.store_hash]}};
  const renewal = await rerun('renew','renew',request);
  assert.equal(renewal.value,now);
  for (const [i,item] of [a,b,c,d].entries()) {
    const after = await read(item);
    assert.equal(after.retained_at,[a,c].includes(item) ? now : before[i].retained_at);
    assert.equal(after.retain_until,after.retained_at+3*day);
    assert.equal(after.entry.added,before[i].entry.added);
  }
  const replay = await at(next,now+day)('renew','renew',request);
  assert.equal(replay.value,now);
  assert.equal(replay.cost.written,0);
  assert.equal((await rerun('renew','renew',{identity:next,carried:{}})).status,409);
  const commit = async time => at(gc,time)('gc','gc',{identity:gc,operation:{commit:{at:time}}});
  // 先清掉更早的测试轮，刚满三天仍应留下本批。同一时刻重放和过期后的第二次清理都无新增写入。
  const deadline = closed + 3*day;
  await commit(deadline);
  const expired = await commit(deadline+1);
  assert.equal(expired.status,200);
  assert.ok(expired.value.cleanup.read > 0 && expired.value.cleanup.written > 0);
  assert.equal(expired.value.cleanup.written,expired.cost.written);
  assert.equal((await commit(deadline+1)).value.cleanup.written,0);
  const late = at(old,deadline+1);
  assert.equal((await register(late,old,[a,b])).status,401);
  assert.equal((await late('renew','renew',{identity:old,carried:{}})).status,409);
  assert.equal((await at(next,deadline+1)('renew','renew',request)).value,now);
  t.diagnostic('跨日样本登记 '+JSON.stringify(result.cost)+'，续期 '+JSON.stringify(renewal.cost)+
    '，过期操作清理 '+JSON.stringify(expired.value.cleanup));
}

// 重放构建者实际登记的官方和私有指纹，核对隔离是否阻断两种复用入口。
export async function checkBlocked(service, identity, items) {
  const call = access(service, identity);
  const proofs = await call('proofs', 'read', {identity, hashes:items.map(item => item.store_hash)});
  assert.equal(proofs.status, 200);
  assert.deepEqual(proofs.value, [], '间接依赖缺失归档的官方路径不能提供证明');
  const batch_id = createHash('sha256').update(JSON.stringify(items)).digest('hex');
  const batch = await call('reuse','publish',{identity,batch_id,items});
  const results = batch.value.map(result => result.Ok);
  for (const item of items) results.push((await call('prepare','publish',{identity,...item})).value);
  return results.every(row => row?.published === null && row.official === null && !row.pending);
}
