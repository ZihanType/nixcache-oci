// 专属临时分支使用。没有 cf 身份，所有 GHCR、Packages 和官方缓存访问均在回环服务。
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { jobIdentity, open, resume, seal, snapshotEvidence } from './benchmark-cloud.mjs';
import { receiptService } from './metadata-fixture.mjs';

// 断言和 JSON 解析错误可能带出配置内容。工作流上只显示失败阶段。
process.once('uncaughtException', () => {
  console.error('基准身份、客户端或附件检查失败');
  process.exit(1);
});

// 最大规模 10,000 条路径，按逐项约 1 KiB 诊断并留出进程输出余量，超限作业失败。
// 脱敏后加密保留末尾约 80 行、每行约 100 字符的错误上下文，完整计量另存文件。
const outputLimit = 16 * 1024 * 1024;
const diagnosticTail = 8192;
const env = process.env;
const [binary, label, size, change, seed, expectedHash, seedAttempt] = process.argv.slice(2);
const credentials = JSON.parse(env.BENCHMARK_CREDENTIALS);
delete env.BENCHMARK_CREDENTIALS;
const { origin, nonce, cipher } = credentials;
const key = Buffer.from(cipher, 'base64');
const identity = jobIdentity(env, origin);
assert.equal(createHash('sha256').update(readFileSync(binary)).digest('hex'), expectedHash);
assert.match(nonce, /^[0-9a-f]{32}$/);
assert.match(label, /^(candidate|baseline)$/);
assert.ok(Number(size) > 0 && Number(size) % 100 === 0);
assert.ok(['0', '1', '20'].includes(change));
process.umask(0o077);
const root = mkdtempSync(join(env.RUNNER_TEMP, 'benchmark-'));
const output = join(root, 'output');
mkdirSync(output);
for (const field of ['secret', 'artifact']) writeFileSync(join(root, field), credentials[field]);
let previous = '-';
const result = { identity, label, size, change, seed, seedAttempt, expectedHash, start:Date.now() };
if (seed !== '-') {
  const prior = open(readFileSync('seed/report.bin'), key, label);
  const { registry, baseReceipt, originRun, originAttempt } = resume(prior,seed,seedAttempt,Number(size));
  Object.assign(result, { baseReceipt, originRun, originAttempt });
  previous = join(root, 'previous');
  mkdirSync(previous);
  writeFileSync(join(previous, 'registry.json'), registry);
  writeFileSync(join(previous, 'receipt.json'), baseReceipt);
}
const teardown = [];
const rounds = await receiptService({ after:fn => teardown.push(fn) });
try {
  await promisify(execFile)('python3', ['test/cache-e2e.py', resolve(binary), '--benchmark'], {
    env: {
      PATH:env.PATH, HOME:root, TMPDIR:root,
      ACTIONS_ID_TOKEN_REQUEST_URL:env.ACTIONS_ID_TOKEN_REQUEST_URL,
      ACTIONS_ID_TOKEN_REQUEST_TOKEN:env.ACTIONS_ID_TOKEN_REQUEST_TOKEN,
      TEST_ACTIONS_ATTEMPT:identity.attempt, TEST_RUN:identity.run, TEST_ACTIONS_REPO:identity.repo,
      TEST_ACTIONS_REF:identity.ref, TEST_INPUT_NONCE:nonce, TEST_METADATA:origin,
      TEST_ROUNDS:rounds, TEST_KEY_DIR:root, TEST_PUBLIC_KEY:credentials.public,
      TEST_OUTPUT:output, TEST_SIZE:size, TEST_CHANGE:change, TEST_LATENCY:'0', TEST_SEED:previous,
    },
    maxBuffer:outputLimit,
  });
} catch (error) {
  process.exitCode = 1;
  let message = error.stderr ?? '';
  for (const token of [env.ACTIONS_ID_TOKEN_REQUEST_TOKEN, env.ACTIONS_ID_TOKEN_REQUEST_URL, ...Object.values(credentials)]) {
    if (token) message = message.replaceAll(token, '[已隐藏]');
  }
  result.diagnostic = message.slice(-diagnosticTail);
  console.error('基准执行失败，检查加密诊断');
} finally {
  result.end = Date.now();
  for (const fn of teardown) fn();
  const snapshot = join(output, 'snapshot.enc');
  if (existsSync(snapshot)) Object.assign(result, snapshotEvidence(readFileSync(snapshot)));
  for (const name of ['sample.json','receipt.json','archive.json','registry.json','operations','round']) {
    const file = join(output, name);
    if (existsSync(file)) result[name] = readFileSync(file, 'utf8');
  }
  writeFileSync('report.bin', seal(result, key, label));
}
