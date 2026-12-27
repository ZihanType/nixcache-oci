// 与正式额度判定分开。cf o11y usage 只提供 ABR 调整后的参考量。
import assert from 'node:assert/strict';
import { name } from './benchmark-cloud.mjs';
import { latency } from './benchmark-stages.mjs';

// 端点分组预留约两倍于当前路由总数的容量。直方图再为各端点预留十个毫秒桶的平均空间。
// 这是管理端单页保护值。路由满页仅供参考，直方图满页拒绝计算百分位。
export const routeLimit = 50;
export const histogramLimit = 500;

// GraphQL 精确到秒。保留实际阶段边界，只将对账双方的窗口向外扩展。
export function windowFor(start, end) {
  assert.ok(Number.isSafeInteger(start) && Number.isSafeInteger(end) && start < end);
  return { start:Math.floor(start / 1000) * 1000, end:Math.ceil(end / 1000) * 1000 };
}

const fields = ['requests','queries','rowsRead','rowsWritten'];
export function discrepancy(measured, project) {
  return Object.fromEntries(fields.map(field => [field, measured?.[field] == null || project?.[field] == null
    ? null : project[field] - measured[field]]));
}

const dayMs = 24 * 60 * 60 * 1000;

export function observation({ events, breakdown }, start, end) {
  assert.ok(Number.isSafeInteger(start) && Number.isSafeInteger(end) && start < end);
  const valid = n => Number.isSafeInteger(n) && n >= 0;
  assert.ok(Array.isArray(breakdown) && valid(events));
  assert.ok(breakdown.every(row => valid(row.count) && valid(row.eventSize)));
  assert.equal(breakdown.reduce((n, row) => n + row.count, 0), events);
  const days = [];
  let included = 0;
  for (let at = Math.floor(start / dayMs) * dayMs; at < end; at += dayMs) {
    const day = new Date(at).toISOString().slice(0, 10);
    const rows = breakdown.filter(row => row.bin === day + ' 00:00:00');
    included += rows.length;
    const total = items => items.length ? items.reduce((n, row) => n + row.eventSize, 0) : null;
    days.push({ day, fullDay: start <= at && at + dayMs <= end,
      accountAbrBytes: total(rows), projectAbrBytes: total(rows.filter(row => row.service === name)) });
  }
  assert.equal(included, breakdown.length);
  return days;
}

export function metrics(workers, database) {
  const w = workers?.length === 1 ? workers[0] : null;
  const d = database?.length === 1 ? database[0] : null;
  const n = value => Number.isSafeInteger(value) && value >= 0 ? value : null;
  // GraphQL 按微秒返回 CPU 分位数，与 nixcache usage 一致。
  const requests = n(w?.sum?.requests);
  const ms = us => requests && Number.isFinite(us) && us >= 0 ? us / 1000 : null;
  const read = n(d?.sum?.readQueries);
  const write = n(d?.sum?.writeQueries);
  return { requests, cpuP50Ms:ms(w?.quantiles?.cpuTimeP50), cpuP99Ms:ms(w?.quantiles?.cpuTimeP99),
    queries:read === null || write === null ? null : read + write,
    rowsRead:n(d?.sum?.rowsRead), rowsWritten:n(d?.sum?.rowsWritten),
    unsampled:w?.avg?.sampleInterval === 1 && d?.avg?.sampleInterval === 1 };
}

// 刚部署的临时脚本可能只返回未知名称。只有名称筛选明确为空、版本分组唯一
// 且与部署回读一致时才改用版本查询。保留两份原件，禁止用账户或日志数量补值。
export function projectMetrics({workers, versionWorkers, database}, version) {
  const exact = Array.isArray(workers) && !workers.length && version &&
    versionWorkers?.length === 1 && versionWorkers[0].dimensions?.scriptVersion === version;
  const selected = exact ? versionWorkers : workers;
  return { project:metrics(selected,database),
    workerSource:selected?.length === 1 ? (exact ? 'scriptVersion' : 'scriptName') : null,
    workersInterval:selected?.length === 1 ? selected[0].avg?.sampleInterval ?? null : null };
}

export function costs(events, start, end) {
  const rows = events.filter(row => row.kind === 'worker' && row.at >= start && row.at < end);
  if (!rows.length) return null;
  const sum = field => rows.every(row => Number.isSafeInteger(row.d1?.[field]) && row.d1[field] >= 0)
    ? rows.reduce((total, row) => total + row.d1[field], 0) : null;
  return { requests:rows.length, queries:sum('queries'), rowsRead:sum('read'), rowsWritten:sum('written'),
    retries:rows.filter(row => row.retry).length };
}

export function pair(first, last) {
  for (const field of ['start','end','version','run','attempt','label']) {
    assert.ok(first[field] != null && first[field] === last[field]);
  }
  assert.ok(first.start < first.end && first.end <= first.at && first.at < last.at);
}

export function compare(estimate, actual) {
  return Object.fromEntries(fields.map(field => {
    const expected = estimate?.[field];
    const observed = actual?.[field];
    const absolute = expected == null || observed == null ? null : Math.abs(observed - expected);
    return [field, { absolute, relative:absolute == null || !expected ? null : absolute / expected }];
  }));
}

export function quality(item) {
  const { project, measured, intervals, invocationCount } = item;
  if (!item.workerEvents || !item.traces || !invocationCount || !project?.requests ||
      [...fields,'cpuP50Ms','cpuP99Ms'].some(field => !Number.isFinite(project[field]))) return 'pending';
  if (!project.unsampled || intervals.some(n => n !== 1) || item.routePageFull || item.traceErrors ||
      invocationCount !== project.requests || !measured ||
      Object.values(item.routes ?? {}).some(route => route.count !== route.client?.requests) ||
      fields.some(field => measured[field] !== project[field])) return 'reference';
  return 'complete';
}

// 回读原始遥测时依据查询别名区分两项 CPU 和唯一的请求计数，不能依赖返回顺序。
const cpuAliases = ['cpu_max','cpu_p99'];
export function counts(report) {
  const matches = (report?.calculations ?? []).filter(stat => !cpuAliases.includes(stat.alias));
  assert.ok(matches.length <= 1);
  const totals = matches[0]?.aggregates ?? [];
  assert.ok(totals.every(row => Number.isSafeInteger(row.value) && row.value > 0));
  return totals;
}

export function fetchEvents(report, version) {
  if (!report?.events?.events) return null;
  const calls = report.events.events.filter(event => event.$workers?.eventType === 'fetch');
  assert.ok(calls.every(event => event.$workers.scriptVersion?.id === version));
  return calls.length;
}

export function telemetry(last, rows, times, histogram) {
  const traces = last.traces?.traces?.filter(trace => trace.services.includes(name));
  const totals = counts(last.routes);
  const routes = {};
  const names = new Set(totals.map(row => row.groupKey));
  assert.equal(names.size,totals.length);
  for (const row of rows) {
    if (row.kind === 'worker' && row.at >= last.start && row.at < last.end) names.add(row.route);
  }
  for (const route of names) {
    const group = totals.find(row => row.groupKey === route);
    const calls = rows.filter(row => row.route === route);
    const entry = { count:group?.value ?? null, interval:group?.sampleInterval ?? null,
      client:costs(calls,last.start,last.end), latency:latency(calls,times.start,times.verified),
      cpu:histogram?.summary[route] ?? null };
    for (const alias of cpuAliases) {
      const stat = last.routes?.calculations?.find(row => row.alias === alias);
      entry[alias] = stat?.aggregates.find(row => row.groupKey === route)?.value ?? null;
    }
    routes[route] = entry;
  }
  return { routes, traces:traces?.length ?? null, traceErrors:traces?.filter(row => row.errors?.length).length ?? null,
    workerEvents:fetchEvents(last.events, last.version),
    invocationCount:totals.length ? totals.reduce((sum, row) => sum + row.value, 0) : null,
    routePageFull:totals.length >= routeLimit, intervals:totals.map(row => row.sampleInterval) };
}
