import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import test from 'node:test';

// 用替身记录实际交给 Cargo 的参数和环境，避免日常测试重编三个发行目标。
function build(target, ...options) {
  const output = execFileSync('bash', ['-c', `
    cargo() {
      node -e '
        const env = process.env;
        console.log(JSON.stringify([
          env.SOURCE_DATE_EPOCH, env.ZIG_LOCAL_CACHE_DIR,
          env.MACOSX_DEPLOYMENT_TARGET, env.CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS,
          ...process.argv.slice(1),
        ]));
      ' -- "$@"
    }
    unset MACOSX_DEPLOYMENT_TARGET CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS
    source scripts/build-release-tool.sh "$@"
  `, 'test', target, ...options], {
    env: { ...process.env, SOURCE_DATE_EPOCH: '123', ZIG_LOCAL_CACHE_DIR: '/old-cache' },
    encoding: 'utf8',
  });
  return output.trim().split('\n').map(line => JSON.parse(line));
}

for (const target of ['x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl', 'aarch64-apple-darwin']) {
  test(`发行工具 ${target} 固定编译时间并隔离旧缓存`, () => {
    const [[epoch, cache, macos, flags, ...args]] = build(target);
    assert.equal(epoch, '1');
    assert.equal(cache, '/old-cache/nixcache-epoch-1');
    assert.deepEqual(args, ['zigbuild', '--locked', '--release', '--target', target, '--bin', 'nixcache']);
    if (target === 'aarch64-apple-darwin') {
      assert.equal(macos, '11.0');
      assert.equal(flags, `-Lframework=${process.cwd()}/scripts/darwin -C link-arg=-s`);
    } else {
      assert.equal(macos, null);
      assert.equal(flags, null);
    }
  });
}

test('GHCR 测试工具与正式工具共用编译环境，测试功能只用于隔离的 CLI', () => {
  const target = 'x86_64-unknown-linux-musl';
  const [release] = build(target);
  const common = release.slice(0, -2);
  assert.deepEqual(build(target, 'test-ghcr'), [
    [...common, '--features', 'nixcache/test-ghcr', '--bin', 'nixcache'],
  ]);
});

test('发行依赖回环快照、个人代理与构建验证，测试任务不能创建或删除线上包', () => {
  const release = readFileSync('.github/workflows/release-and-cache.yml', 'utf8');
  const ci = readFileSync('.github/workflows/ci.yml', 'utf8');
  assert.doesNotMatch(release + ci, /packages: write|gh api --method DELETE/);
  assert.match(release, /quality:\s+uses: \.\/\.github\/workflows\/ci\.yml/);
  assert.match(release, /^  publish:\n(?: .*\n)*?    needs: \[quality,/m);
  const [job] = ci.split(/\n  (?=[a-z-]+:\n)/).filter(section => section.includes('bash test/test-e2e.sh'));
  const entry = readFileSync('test/test-e2e.sh', 'utf8');
  assert.match(entry, /check_terminal\(\) \{\s+python3 test\/terminal_input\.py "\$binary"\s+python3 test\/cache-e2e\.py "\$binary" --personal\s+python3 nix\/tests\/cache-control\.py "\$binary"\s+\}/);
  assert.match(entry, /--terminal\)\s+check_terminal\s+exit 0/);
  assert.match(entry, /esac[\s\S]+else\s+check_terminal\s+fi[\s\S]+--ghcr-snapshot[\s\S]+\ncheck_build/);
  assert.match(entry, /check_build\npython3 .*--publication\npython3 .*--retention\npython3 .*--isolation/);
  const gc = readFileSync('actions/gc/action.yml', 'utf8');
  assert.match(gc, /PUBLIC_KEY: .*inputs.public-key/);
  assert.match(entry, /for suite in build-notifications streaming stream-faults stream-pressure capture-query capture-order stream-proofs/);
  assert.match(job, /cachix\/install-nix-action@/);
  assert.match(job, /name: ghcr-e2e-tools/);
  assert.match(entry, /--rebuild/);
  assert.match(ci, /ci-success:[\s\S]*needs:[\s\S]*- ghcr-integration/);
});

test('只发布三平台源码产物，Apple Silicon 交叉编译后留给本机运行', () => {
  const release = readFileSync('.github/workflows/release-and-cache.yml', 'utf8');
  const ci = readFileSync('.github/workflows/ci.yml', 'utf8');
  const verify = readFileSync('.github/workflows/test-installer.yml', 'utf8');
  assert.match(release, /gh release create[\s\S]*nixcache-\{x86_64-linux,aarch64-linux,aarch64-darwin\}/);
  assert.match(release, /node scripts\/verify-darwin.mjs all-binaries\/nixcache-aarch64-darwin/);
  assert.match(verify, /runner: \[ubuntu-26.04, ubuntu-26.04-arm\]/);
  assert.doesNotMatch(release + verify + ci, /macos-/i);
});
