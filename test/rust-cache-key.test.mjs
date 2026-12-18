import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

function prefix(version, task = 'cargo-unit', arch = 'X64') {
  const dir = mkdtempSync(join(tmpdir(), 'rust-cache-'));
  const output = join(dir, 'output');
  try {
    execFileSync('bash', ['-c', `
      rustc() { echo "rustc $VERSION (abcdef123 2026-12-01)"; }
      source scripts/rust-cache-key.sh "$TASK"
    `], {
      env: { ...process.env, VERSION: version, TASK: task, RUNNER_OS: 'Linux', RUNNER_ARCH: arch, GITHUB_OUTPUT: output },
    });
    return readFileSync(output, 'utf8').trim();
  } finally {
    rmSync(dir, { recursive: true });
  }
}

test('Cargo 缓存回退前缀区分 rustc 补丁版本、任务和运行架构', () => {
  const key = prefix('1.100.1');
  assert.equal(key, 'prefix=Linux-X64-cargo-unit-rustc-1.100.1-');
  assert.notEqual(key, prefix('1.100.0'));
  assert.notEqual(key, prefix('1.100.1', 'cargo-wasm'));
  assert.notEqual(key, prefix('1.100.1', 'cargo-unit', 'ARM64'));
});
