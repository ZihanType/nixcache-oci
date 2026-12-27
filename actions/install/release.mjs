// 同一 Action 的源码、发行清单和下载地址必须指向同一版本。
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const cargo = readFileSync(new URL('../../crates/nixcache/Cargo.toml', import.meta.url), 'utf8');
export const release = cargo.match(/^version = "(\d+\.\d+\.\d+)"$/m)?.[1];
assert.ok(release, '无法确定工具版本');

export function target(manifest, name, asset) {
  assert.equal(manifest.release, release, '清单与 Action 版本不符');
  assert.match(manifest.version, /^[a-f0-9]{40}$/);
  assert.equal(asset?.url, `https://github.com/ZihanType/nixcache-oci/releases/download/bin-${manifest.version}/${name}`,
    '下载仓库、源码版本或产物名称不符');
  assert.match(asset.hash, /^sha256-[A-Za-z0-9+/]{43}=$/, '发行产物的 SHA-256 格式无效');
  return asset;
}
