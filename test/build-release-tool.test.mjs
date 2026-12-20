import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import test from 'node:test';

// 用替身记录实际交给 Cargo 的参数和环境，避免日常测试重编三个发行目标。
function build(target) {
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
    source scripts/build-release-tool.sh "$1"
  `, 'test', target], {
    env: { ...process.env, SOURCE_DATE_EPOCH: '123', ZIG_LOCAL_CACHE_DIR: '/old-cache' },
    encoding: 'utf8',
  });
  return JSON.parse(output);
}

for (const target of ['x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl', 'aarch64-apple-darwin']) {
  test(`发行工具 ${target} 固定编译时间并隔离旧缓存`, () => {
    const [epoch, cache, macos, flags, ...args] = build(target);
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
