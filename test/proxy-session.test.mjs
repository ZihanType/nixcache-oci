// 本地只启动内存中的回环假服务，不下载 NAR、不运行真实代理或构建软件。
import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync, execFileSync } from 'node:child_process';
import { port, url } from './proxy-port.mjs';

const tool = process.env.NIXCACHE_TEST_CLI ?? join(JSON.parse(execFileSync('cargo',
  ['metadata', '--locked', '--no-deps', '--format-version=1'])).target_directory, 'debug', 'nixcache');
const script = fileURLToPath(new URL('../actions/proxy/session.sh', import.meta.url));
function fixture({ metadata = false } = {}) {
  const directory = mkdtempSync(join(tmpdir(), 'nixcache-proxy-test-'));
  const bin = join(directory, 'bin');
  mkdirSync(bin);
  writeFileSync(join(bin, 'nixcache'), `#!/usr/bin/env bash
if [[ "$1" == proxy-session ]]; then exec "$NIXCACHE_TEST_CLI" "$@"; fi
exec node "$RUNNER_TEMP/worker.cjs" "$@"
`, {mode:0o755});
  writeFileSync(join(directory, 'worker.cjs'), `
const http = require('node:http');
const args = process.argv.slice(2);
if (args.shift() !== 'proxy') process.exit(2);
if (args[args.indexOf('--repo')+1] !== 'fixture/repo' || args[args.indexOf('--public-key')+1] !== 'fixture-public') process.exit(2);
if (process.env.CACHE_TOKEN || process.env.GITHUB_TOKEN || args.includes('fixture-token')) process.exit(2);
if (require('node:fs').readFileSync(args[args.indexOf('--github-token-file')+1],'utf8').trim() !== 'fixture-token') process.exit(2);
if (args[args.indexOf('--listen')+1] !== '127.0.0.1') process.exit(2);
const alphabet = '0123456789abcdfghijklmnpqrsvwxyz';
const root = 'a'.repeat(32) + '-root';
const dependencies = Array.from({ length: 50 }, (_, i) => 'b'.repeat(30) + alphabet[Math.floor(i / 32)] + alphabet[i % 32] + '-dependency');
const server = http.createServer((request, response) => {
  if (request.url === '/_refresh' && request.method === 'POST') {
    if (process.env.FAIL_REFRESH) response.writeHead(502);
    return response.end();
  }
  if (request.url === '/nix-cache-info' && process.env.BAD_HEALTH) return response.end('StoreDir: /other');
  if (!${metadata} || request.url === '/nix-cache-info') return response.end('StoreDir: /nix/store\\n');
  if (!request.url.endsWith('.narinfo')) { response.writeHead(500); return response.end('测试禁止读取 NAR'); }
  const basename = request.url.startsWith('/' + 'a'.repeat(32)) ? root : dependencies.find(p => request.url === '/' + p.slice(0, 32) + '.narinfo');
  if (!basename) { response.writeHead(404); return response.end(); }
  setTimeout(() => response.end('StorePath: /nix/store/' + basename + '\\nURL: nar/fixture.nar\\nCompression: none\\nNarHash: sha256:' + '0'.repeat(52) + '\\nNarSize: 1\\nReferences: ' + (basename === root ? dependencies.join(' ') : '') + '\\n'), 200);
});
const port = Number(args[args.indexOf('--port')+1]);
const fs = require('node:fs');
const prefix = args[args.indexOf('--ci-directory')+1] + '/nixcache-proxy.' + process.pid + '.' + port;
server.listen(port, '127.0.0.1', () => fs.writeFileSync(prefix + '.ready',''));
const interval = setInterval(() => {
  if (!fs.existsSync(prefix+'.stop')) return;
  clearInterval(interval);
  server.close(() => { fs.writeFileSync(prefix+'.stopped',''); process.exit(0); });
}, 25);
process.on('SIGTERM', () => server.close(() => process.exit(0)));
`, { mode: 0o755 });
  const env = { ...process.env, NIXCACHE_TEST_CLI:tool, RUNNER_TEMP: directory, PORT:port, OBSERVE:'false',
    CACHE_REPO:'fixture/repo', CACHE_TOKEN:'fixture-token', PUBLIC_KEY:'fixture-public', UPSTREAM:'',
    SYSTEM:'', BUILD_TARGETS:'', INPUT_ID_FILE:'', BUILD_TARGETS_SHA256_FILE:'', SIGNING_KEY:'',
    GITHUB_TOKEN:'other-token', NIXCACHE_PORT:'invalid', NIXCACHE_REPO:'other/pkg', NIXCACHE_PUBLIC_KEY:'other-public', PATH: bin + ':' + process.env.PATH };
  const invoke = (...args) => spawnSync('bash', [script, ...args], { env, encoding: 'utf8', timeout: 10000 });
  return { directory, env, invoke, close() { invoke('stop'); rmSync(directory, { recursive: true, force: true }); } };
}

test('启动失败只向加密步骤传递附件密钥，只上传本次密文', () => {
  const yaml = readFileSync(new URL('../actions/proxy/action.yml', import.meta.url), 'utf8');
  const steps = yaml.split('\n    - ');
  const session = steps.find(step => step.startsWith('id: session'));
  assert.doesNotMatch(session, /ARTIFACT_KEY|artifact-key/);
  const seal = steps.find(step => step.includes('diagnostic.sh'));
  assert.ok(seal);
  assert.match(seal, /always\(\).*steps\.session\.outcome == 'failure' \|\| inputs\.operation == 'stop'/);
  assert.match(seal, /ARTIFACT_KEY: .*inputs.artifact-key/);
  const upload = steps.find(step => step.includes('actions/upload-artifact@'));
  assert.match(upload, /steps\.seal\.outputs\.diagnostic != ''/);
  assert.match(upload, /path: .*steps\.seal\.outputs\.diagnostic/);
  assert.match(upload, /name: nixcache-proxy-diagnostic-.*inputs\.system.*github\.run_attempt/);
  assert.match(upload, /retention-days: 7/);
  assert.doesNotMatch(upload, /\.private|\.log|runner\.temp/);
  for (const step of [seal, upload]) assert.match(step, /continue-on-error: true/);
});

test('代理会话在命令成功或失败后都停止，保留命令退出码', () => {
  const context = fixture();
  try {
    for (const status of [0, 7, 65, 74, 143]) {
      const result = context.invoke('run', 'bash', '-c', `test -z "$CACHE_TOKEN$GITHUB_TOKEN" || exit 98; exit ${status}`);
      assert.equal(result.status, status, result.stderr);
      assert.equal(existsSync(join(context.directory, 'nixcache-proxy.pid')), false);
    }
  } finally { context.close(); }
});

test('受托命令被信号中止时，关闭代理后按同一信号结束', () => {
  const context = fixture();
  try {
    const result = context.invoke('run', 'bash', '-c', 'kill -TERM $$');
    assert.equal(result.signal, 'SIGTERM', result.stderr);
    assert.equal(existsSync(join(context.directory, 'nixcache-proxy.pid')), false);
  } finally { context.close(); }
});

test('捕获已关闭通知通道，停机前仍复核排空记录并拒绝损坏或重复字段', () => {
  const context = fixture();
  try {
    const dir = join(context.directory, 'nixcache-build');
    mkdirSync(dir);
    for (const [body, code] of [['{"rejected":0}',0],['{"rejected":1}',1],['{"rejected":0,"rejected":1}',1],['{}',1],['',1]]) {
      writeFileSync(join(dir, 'drained.json'), body);
      assert.equal(context.invoke('drain').status, code);
    }
  } finally { context.close(); }
});

test('代理报告其他 Store 时拒绝执行并清理会话', () => {
  const context = fixture();
  try {
    context.env.BAD_HEALTH = '1';
    const result = context.invoke('run', 'echo', 'must-not-start');
    assert.equal(result.status, 1, result.stderr);
    assert.equal(result.stdout, '');
    assert.equal(existsSync(join(context.directory, 'nixcache-proxy.pid')), false);
  } finally { context.close(); }
});

test('刷新失败时退出并清理进程，不运行构建', () => {
  const context = fixture();
  try {
    context.env.FAIL_REFRESH = '1';
    const result = context.invoke('run', 'echo', 'must-not-start');
    assert.equal(result.status, 1);
    assert.match(result.stderr, /刷新全局索引/);
    assert.equal(result.stdout, '');
    assert.equal(existsSync(join(context.directory, 'nixcache-proxy.pid')), false);
  } finally { context.close(); }
});

test('代理可以跨 CI step 存活，并由后续清理步骤停止', () => {
  const context = fixture();
  try {
    const started = context.invoke('start');
    assert.equal(started.status, 0, started.stderr);
    assert.equal(existsSync(join(context.directory, 'nixcache-proxy.pid')), true);
    assert.equal(context.invoke('stop').status, 0);
  } finally { context.close(); }
});

// 使用真实 Nix 递归查询假元数据；只写临时元数据缓存，服务拒绝全部 NAR 请求。
// 50 个依赖、4 个连接和每条 200ms 的延迟可稳定触发排队超过 1 秒的连接超时。
for (const mode of ['run', 'workflow']) {
  test(`${mode === 'run' ? '代理会话' : '构建工作流'}允许递归元数据在连接队列中等待`, { skip: spawnSync('nix', ['--version']).status !== 0 }, () => {
    const context = fixture({ metadata: true });
    context.env.XDG_CACHE_HOME = join(context.directory, 'cache');
    context.env.NIX_CONFIG = (context.env.NIX_CONFIG || '') + '\nexperimental-features = nix-command\nconnect-timeout = 1\nhttp-connections = 4\ndownload-attempts = 1';
    try {
      const args = ['path-info', '--recursive', '--store', url, '/nix/store/' + 'a'.repeat(32) + '-root'];
      let result;
      if (mode === 'run') {
        result = context.invoke('run', 'nix', ...args);
      } else {
        // 使用工作流真实写入的配置启动普通 Nix 命令，覆盖跨 step 的构建调用方式。
        const started = context.invoke('start');
        assert.equal(started.status, 0, started.stderr);
        const workflow = readFileSync(new URL('../actions/proxy/action.yml', import.meta.url), 'utf8');
        const enable = workflow.split('        if [[ "$OPERATION" == start || "$OPERATION" == ready ]]; then')[1].split('\n        fi')[0];
        const output = join(context.directory, 'github-env');
        const enabled = spawnSync('bash', ['-c', enable], { env: { ...context.env, GITHUB_ENV: output, GITHUB_OUTPUT:join(context.directory, "output") }, encoding: 'utf8' });
        assert.equal(enabled.status, 0, enabled.stderr);
        const lines = readFileSync(output, 'utf8').trim().split('\n');
        const marker = lines.shift().split('<<')[1];
        assert.equal(lines.pop(), marker);
        assert.ok(lines.includes('narinfo-cache-negative-ttl = 0'));
        result = spawnSync('nix', args, { env: { ...context.env, NIX_CONFIG: lines.join('\n') }, encoding: 'utf8', timeout: 10000 });
      }
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout.trim().split('\n').length, 51);
    } finally { context.close(); }
  });
}
