// 管理机只读复核。保留原件，不将遥测服务的参考字节写入账单或额度判定。
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { source } from '../actions/worker/config.mjs';
import { name, open } from './benchmark-cloud.mjs';
import { accountFor, cfEnvironment, readApi, versionFor } from './benchmark-control.mjs';
import { metrics, observation, projectMetrics, routeLimit, windowFor } from './benchmark-metrics.mjs';

const [folder, run, attempt, label] = process.argv.slice(2);
const root = resolve(folder);
const dir = join(root, run + '-' + attempt);
const read = file => JSON.parse(readFileSync(file));
// 每页只取 100 条日志及追踪作诊断。为每条连同嵌套字段预留约半 MiB，另留封装空间。
// 这是本机内存保护上限，超出后丢弃本次采集，不截断解析。
const detailLimit = 100;
const telemetryBuffer = 64 * 1024 * 1024;
// 只查一页 D1 存储快照，100 个库仍满页时无法证明完整覆盖。
const databaseLimit = 100;
const cf = (...args) => JSON.parse(execFileSync(join(source, 'node_modules/.bin/cf'), args, {
  cwd:root, stdio:['ignore','pipe','pipe'], env:cfEnvironment(root), maxBuffer:telemetryBuffer,
}));

async function query(account, id, version, start, end) {
  const when = 'datetime_geq:$start, datetime_lt:$end';
  const w = 'avg {sampleInterval} sum {requests} quantiles {cpuTimeP50 cpuTimeP99}';
  const d = 'avg {sampleInterval} sum {readQueries writeQueries rowsRead rowsWritten}';
  const query = `query Benchmark($account:string!, $start:Time!, $end:Time!, $service:string!, $version:string!, $id:string!) {
    viewer { accounts(filter:{accountTag:$account}) {
      workers:workersInvocationsAdaptive(limit:1,filter:{${when},scriptName:$service}) { ${w} }
      versionWorkers:workersInvocationsAdaptive(limit:2,filter:{${when},scriptVersion:$version}) {
        dimensions { scriptVersion } ${w}
      }
      database:d1AnalyticsAdaptiveGroups(limit:1,filter:{${when},databaseId:$id}) { ${d} }
      allWorkers:workersInvocationsAdaptive(limit:1,filter:{${when}}) { ${w} }
      allDatabases:d1AnalyticsAdaptiveGroups(limit:1,filter:{${when}}) { ${d} }
    } }
  }`;
  const utc = ms => new Date(ms).toISOString().replace('.000Z', 'Z');
  const variables = { account, start:utc(start), end:utc(end), service:name, version, id };
  const body = await readApi('/graphql',{query, variables});
  if (body.errors?.length) {
    writeFileSync(join(dir, 'query-error-' + Date.now() + '.json'), JSON.stringify(body));
    throw new Error('GraphQL');
  }
  const [result] = body.data.viewer.accounts;
  return result;
}

function telemetry(view, start, end) {
  const filters = [{key:'$metadata.service',operation:'eq',type:'string',value:name}];
  const options = [];
  if (view === 'calculations') {
    // 只按路由汇总调用，追踪和日志条数不能累加到 GraphQL 请求总量。
    filters.push({key:'$workers.eventType',operation:'eq',type:'string',value:'fetch'});
    const calculations = [{operator:'count'}, ...['p99','max'].map(operator =>
      ({operator, key:'$workers.cpuTimeMs', alias:'cpu_' + operator}))];
    options.push('--parameters-calculations', JSON.stringify(calculations),
      '--parameters-group-bys', JSON.stringify([{value:'$workers.event.path',type:'string'}]),
      '--parameters-limit', String(routeLimit));
  }
  return cf('o11y','telemetry','query','--query-id','metadata-benchmark','--view',view,
    '--parameters-filters',JSON.stringify(filters),...options,
    '--timeframe-from',String(start),'--timeframe-to',String(end),'--limit',String(detailLimit));
}

let stage = '核对受保护报告';
try {
  process.umask(0o077);
  assert.ok(!process.env.GITHUB_ACTIONS && !process.env.CLOUDFLARE_API_TOKEN && !process.env.CLOUDFLARE_API_BASE_URL);
  assert.match(run, /^[1-9]\d*$/);
  assert.match(attempt, /^[1-9]\d*$/);
  assert.equal(statSync(root).mode & 0o077, 0);
  const record = read(join(root, 'created.json'));
  const secret = read(join(root, '..', 'credential'));
  assert.equal(record.origin, secret.origin);
  const data = open(readFileSync(join(dir, 'report.bin')), Buffer.from(secret.cipher, 'base64'), label);
  assert.equal(data.identity.run, run);
  assert.equal(data.identity.attempt, attempt);
  const sample = data['sample.json'] && JSON.parse(data['sample.json']);
  if (sample) {
    assert.equal(sample.run, run);
    assert.equal(sample.attempt, attempt);
  }
  const { start, end } = windowFor(sample?.times.start ?? data.start, sample?.times.verified ?? data.end);
  assert.ok(end <= Date.now());
  const entry = { at:Date.now(), start, end, run, attempt, label };
  const auth = cf('auth','whoami','--json');
  assert.equal(accountFor(auth), record.account);
  const worker = cf('workers','get',name);
  assert.equal(worker.id, read(join(root, 'deployment.json')).worker.id);
  const versions = cf('workers','versions','list','--worker',name);
  entry.version = versionFor(versions,read(join(root, 'versions.json')));
  const db = cf('d1','get',record.database.uuid);
  assert.equal(db.name, name);
  assert.equal(db.uuid, record.database.uuid);
  const sizes = cf('d1','list','--fields','file_size','--per-page',String(databaseLimit));
  // 这是采集时刻的独立存储样本，不能冒充本轮变化量。遇满页或缺项保留未知。
  entry.storage = { at:Date.now(), project:db.file_size ?? null, databases:sizes.length,
    account:sizes.length && sizes.length < databaseLimit && sizes.every(row => Number.isSafeInteger(row.file_size))
      ? sizes.reduce((n, row) => n + row.file_size, 0) : null };
  stage = '核对 Worker、D1 和 CPU';
  const stats = entry.graphql = await query(record.account, record.database.uuid, entry.version, start, end);
  Object.assign(entry,projectMetrics(stats,entry.version));
  entry.account = metrics(stats.allWorkers, stats.allDatabases);
  stage = '采集 ABR 参考量';
  entry.usage = cf('o11y','usage','--from',String(start),'--to',String(end),'--tz','UTC');
  entry.reference = observation(entry.usage, start, end);
  stage = '采集请求和追踪';
  entry.events = telemetry('events', start, end);
  entry.traces = telemetry('traces', start, end);
  entry.routes = telemetry('calculations', start, end);
  const file = join(dir, 'cloud-' + entry.at + '.json');
  writeFileSync(file, JSON.stringify(entry), { flag:'wx' });
  console.log(JSON.stringify({ run, project:entry.project, events:entry.events.events?.count ?? null,
    traces:entry.traces.traces?.length ?? null, sample:Boolean(sample), reference:entry.reference }));
} catch (error) {
  console.error(stage, '失败', error.name, error.statusCode ?? error.status ?? '',
    error.stack?.split('\n').filter(s => s.includes('benchmark-measure.mjs:')).join(' ') ?? '');
  process.exitCode = 1;
}
