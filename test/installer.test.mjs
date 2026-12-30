// 通过工具的真实安装脚本验证发行清单，测试时用本地响应代替网络下载。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import test from 'node:test';

import { release } from '../actions/install/release.mjs';

const project = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const otherRelease = release.replace(/\d+$/, n => String(Number(n) + 1));
const tools = ['nixcache'];
const platforms = { 'linux-x64': 'x86_64-linux', 'linux-arm64': 'aarch64-linux', 'darwin-arm64': 'aarch64-darwin' };
const checksum = bytes => 'sha256-' + createHash('sha256').update(bytes).digest('base64');

test('发行清单按源码提交交付三平台工具', t => {
  const directory = mkdtempSync(join(tmpdir(), 'nixcache-release-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const revision = 'f'.repeat(40);
  const repository = 'ZihanType/nixcache-oci';
  const files = join(directory, 'artifacts');
  mkdirSync(files);
  const expected = { version: revision, release, nixcache: {} };
  function artifact(name) {
    writeFileSync(join(files, name), name);
    return {
      url: ['https://github.com', repository, 'releases/download/bin-' + revision, name].join('/'),
      hash: checksum(name),
    };
  }
  for (const system of Object.values(platforms)) expected.nixcache[system] = artifact('nixcache-' + system);
  artifact('unrelated');
  execFileSync(process.execPath, [join(project, 'scripts/release-manifest.mjs'), files], {
    cwd: directory, env: { GITHUB_SHA: revision, GITHUB_REPOSITORY: repository },
  });
  assert.deepEqual(JSON.parse(readFileSync(join(directory, 'release-manifest.json'))), expected);
});

function fixture(t, platform = 'linux-x64') {
  const directory = mkdtempSync(join(tmpdir(), 'nixcache-installer-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const repository = join(directory, 'repository');
  const installer = join(repository, 'actions/install');
  cpSync(join(project, 'actions/install'), installer, { recursive: true });
  mkdirSync(join(repository, 'crates/nixcache'), { recursive: true });
  cpSync(join(project, 'crates/nixcache/Cargo.toml'), join(repository, 'crates/nixcache/Cargo.toml'));
  const bin = join(directory, 'bin');
  mkdirSync(bin);
  for (const command of ['bash', 'dirname']) {
    const lookup = spawnSync('bash', ['-c', 'command -v "$1"', 'lookup', command], { encoding: 'utf8' });
    assert.equal(lookup.status, 0, lookup.stderr);
    symlinkSync(lookup.stdout.trim(), join(bin, command));
  }
  symlinkSync(process.execPath, join(bin, 'node'));
  const nixLog = join(directory, 'nix-arguments');
  writeFileSync(join(bin, 'nix'), `#!/usr/bin/env bash
printf '%s\\n' "$@" > "$INSTALL_TEST_NIX_LOG"
exit 97
`, { mode: 0o755 });
  const manifest = { version: 'c'.repeat(40), release };
  const responses = {};
  for (const tool of tools) {
    manifest[tool] = {};
    for (const system of Object.values(platforms)) {
      const bytes = Buffer.from(`#!/usr/bin/env bash\nif [[ $1 == --version ]]; then echo 'nixcache ${release}'; exit; fi\nprintf '%s\\n' '${tool} ${system}'\n`);
      const url = `https://github.com/ZihanType/nixcache-oci/releases/download/bin-${manifest.version}/${tool}-${system}`;
      manifest[tool][system] = { url, hash: checksum(bytes) };
      responses[url] = { body: bytes.toString('base64') };
    }
  }
  const [os, arch] = platform.split('-');
  const network = { os, arch, responses };
  const networkFile = join(directory, 'network.json');
  const requestLog = join(directory, 'requests');
  const hook = join(directory, 'network.mjs');
  writeFileSync(hook, `import { readFileSync, appendFileSync } from 'node:fs';
const fixture = JSON.parse(readFileSync(process.env.INSTALL_TEST_NETWORK, 'utf8'));
Object.defineProperty(process, 'platform', { value: fixture.os });
Object.defineProperty(process, 'arch', { value: fixture.arch });
globalThis.fetch = async url => {
  url = String(url);
  appendFileSync(process.env.INSTALL_TEST_REQUESTS, url + '\\n');
  const response = fixture.responses[url];
  if (!response) throw new Error('测试禁止未声明的网络请求：' + url);
  return new Response(Buffer.from(response.body ?? '', 'base64'), { status: response.status ?? 200 });
};
`);
  const workspace = join(directory, 'workspace');
  mkdirSync(workspace);
  // 调用方工作区的同名文件不能覆盖 Action 固定的发行清单。
  writeFileSync(join(workspace, 'release-manifest.json'), '{}\n');
  const output = join(directory, 'output');
  const pathFile = join(directory, 'path');
  writeFileSync(output, '');
  writeFileSync(pathFile, '');
  const env = {
    ...process.env, PATH: bin, NODE_OPTIONS: '--import=' + pathToFileURL(hook).href,
    RUNNER_TEMP: join(directory, 'runner'), GITHUB_WORKSPACE: workspace,
    GITHUB_OUTPUT: output, GITHUB_PATH: pathFile,
    INSTALL_TEST_NETWORK: networkFile, INSTALL_TEST_REQUESTS: requestLog,
    INSTALL_TEST_NIX_LOG: nixLog,
  };
  function run(command, script, extra) {
    writeFileSync(join(repository, 'release-manifest.json'), JSON.stringify(manifest));
    writeFileSync(networkFile, JSON.stringify(network));
    return spawnSync(join(bin, command), [join(installer, script)], {
      cwd: workspace, env: { ...env, ...extra }, encoding: 'utf8', timeout: 10000,
    });
  }
  return {
    directory, bin, manifest, network, env,
    run: extra => run('bash', 'install.sh', extra),
    output: () => readFileSync(output, 'utf8'),
    path: () => readFileSync(pathFile, 'utf8'),
    requests: () => readFileSync(requestLog, 'utf8').trim().split('\n'),
    noNix: () => assert.throws(() => readFileSync(nixLog), { code: 'ENOENT' }),
  };
}

function installed(f, result) {
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(f.output(), /^installed=true$/m);
  const binPath = f.output().match(/^bin-path=(.+)$/m)?.[1];
  assert.ok(binPath);
  assert.equal(f.path(), binPath + '\n');
  return binPath;
}

for (const [platform, system] of Object.entries(platforms)) {
  test(`默认安装直接下载并校验 ${system}，无需 Nix`, t => {
    const f = fixture(t, platform);
    // PATH 中完全没有 Nix，确保默认安装连前置检查也不依赖 Nix。
    rmSync(join(f.bin, 'nix'));
    const binPath = installed(f, f.run());
    for (const tool of tools) {
      const result = spawnSync(join(binPath, tool), [], { env: f.env, encoding: 'utf8' });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout.trim(), `${tool} ${system}`);
    }
    assert.deepEqual(f.requests(), tools.map(tool => f.manifest[tool][system].url));
    f.noNix();
  });
}

test('调用方的版本和仓库环境变量不改变 Action 自带的清单', t => {
  const f = fixture(t);
  installed(f, f.run({ INPUT_REPOSITORY: 'Other/Tools', INPUT_VERSION: 'other', NIXCACHE_TOOL_VERSION: 'other' }));
  assert.deepEqual(f.requests(), [f.manifest.nixcache['x86_64-linux'].url]);
  f.noNix();
});

test('同一任务再次安装时校验 PATH 中的工具，内容匹配只下载一次', t => {
  const f = fixture(t);
  const bin = installed(f, f.run());
  writeFileSync(f.env.GITHUB_OUTPUT, '');
  writeFileSync(f.env.GITHUB_PATH, '');
  const result = f.run({ PATH: bin + ':' + f.bin, FORCE: 'true', INPUT_FORCE: 'true' });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(f.output(), `installed=false\nbin-path=${bin}\n`);
  assert.equal(f.path(), '');
  assert.deepEqual(f.requests(), [f.manifest.nixcache['x86_64-linux'].url]);
  f.noNix();
});

test('PATH 中的同名工具校验不符时下载新文件，原文件不执行也不覆盖', t => {
  const f = fixture(t);
  const old = join(f.bin, 'nixcache');
  const code = '#!/usr/bin/env bash\necho ran > "$GITHUB_WORKSPACE/ran"\n';
  writeFileSync(old, code, { mode: 0o755 });
  const bin = installed(f, f.run());
  assert.notEqual(bin, f.bin);
  const target = f.manifest.nixcache['x86_64-linux'];
  assert.deepEqual(f.requests(), [target.url]);
  assert.equal(checksum(readFileSync(join(bin, 'nixcache'))), target.hash);
  assert.equal(readFileSync(old, 'utf8'), code);
  assert.throws(() => readFileSync(join(f.env.GITHUB_WORKSPACE, 'ran')), { code: 'ENOENT' });
});

for (const failure of ['checksum', 'http']) {
  test(`${failure} 失败不启用未验证的工具，不退回 Nix 构建`, t => {
    const f = fixture(t);
    const url = f.manifest['nixcache']['x86_64-linux'].url;
    f.network.responses[url] = failure === 'checksum' ? { body: Buffer.from('tampered').toString('base64') } : { status: 404 };
    for (const tool of tools) writeFileSync(join(f.bin, tool), '#!/usr/bin/env bash\nexit 0\n', { mode: 0o755 });
    const result = f.run();
    assert.notEqual(result.status, 0);
    assert.match(result.stderr, failure === 'checksum' ? /SHA-256/ : /404/);
    assert.equal(f.output(), '');
    assert.equal(f.path(), '');
    assert.deepEqual(readdirSync(join(f.env.RUNNER_TEMP, 'nixcache-bin-install')), []);
    for (const tool of tools) assert.equal(readFileSync(join(f.bin, tool), 'utf8'), '#!/usr/bin/env bash\nexit 0\n');
    f.noNix();
  });
}

test('不支持的平台在下载前明确失败', t => {
  const f = fixture(t, 'darwin-x64');
  const result = f.run();
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /darwin.*x64/);
  assert.equal(f.output(), '');
  assert.throws(() => f.requests(), { code: 'ENOENT' });
  f.noNix();
});

for (const invalid of ['missing', 'http', 'hash', 'revision', 'release', 'repository']) {
  test(`发行清单 ${invalid} 无效时不下载或构建`, t => {
    const f = fixture(t);
    const target = f.manifest['nixcache']['x86_64-linux'];
    const bytes = Buffer.from(f.network.responses[target.url].body, 'base64');
    writeFileSync(join(f.bin, 'nixcache'), bytes, { mode: 0o755 });
    if (invalid === 'revision') f.manifest.version = 'a'.repeat(40);
    if (invalid === 'release') f.manifest.release = otherRelease;
    if (invalid === 'repository') target.url = target.url.replace('ZihanType', 'other');
    if (invalid === 'missing') delete f.manifest['nixcache'];
    if (invalid === 'http') target.url = target.url.replace('https:', 'http:');
    if (invalid === 'hash') target.hash = 'invalid';
    assert.notEqual(f.run().status, 0);
    assert.equal(f.output(), '');
    assert.throws(() => f.requests(), { code: 'ENOENT' });
    f.noNix();
  });
}

test('安装验证检查个人代理的固定快照和无交互解密，无需访问缓存包或本机凭据', () => {
  const workflow = readFileSync(join(project, '.github/workflows/test-installer.yml'), 'utf8');
  const script = workflow.split('验证个人代理与无交互解密入口')[1].split('run: |\n')[1];
  const run = (proxy, decrypt, report) => spawnSync('bash', ['-e', '-c', `
    nixcache() {
      case "$*" in
        'proxy --help') echo "$PROXY" ;;
        'artifact decrypt --help') echo "$DECRYPT" ;;
        'report --help') echo "$REPORT" ;;
        *) return 1 ;;
      esac
    }
    ${script}
  `], { env: { PROXY: proxy, DECRYPT: decrypt, REPORT: report } }).status;
  const options = ['--personal', '--non-interactive', '--snapshot-digest'];
  const key = '--artifact-key-file';
  assert.equal(run(options.join(' '), key, key), 0);
  for (const option of options) {
    assert.notEqual(run(options.filter(v=>v!==option).join(' '), key, key), 0);
  }
  assert.notEqual(run(options.join(' '), '', key), 0);
  assert.notEqual(run(options.join(' '), key, ''), 0);
});

test('即使摘要匹配，工具版本与发行版不符也不能进入 PATH', t => {
  const f = fixture(t);
  const target = f.manifest.nixcache['x86_64-linux'];
  const other = Buffer.from(`#!/usr/bin/env bash\necho "nixcache ${otherRelease}"\n`);
  f.network.responses[target.url].body = other.toString('base64');
  target.hash = checksum(other);
  assert.notEqual(f.run().status, 0);
  assert.equal(f.output(), '');
  assert.equal(f.path(), '');
});
