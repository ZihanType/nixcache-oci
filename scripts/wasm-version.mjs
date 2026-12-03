// 测试运行器与锁文件中的绑定生成器保持同版，依赖升级时自动同步。
import assert from 'node:assert/strict';
import { readFileSync, appendFileSync } from 'node:fs';
const packages = readFileSync('Cargo.lock', 'utf8').split('[[package]]');
const versions = packages.filter(block => /^name = "wasm-bindgen"$/m.test(block)).map(block => block.match(/^version = "([^"]+)"$/m)?.[1]);
assert.equal(versions.length, 1, '锁文件必须只有一个 wasm-bindgen 版本');
assert.ok(versions[0]);
appendFileSync(process.env.GITHUB_OUTPUT, 'version=' + versions[0] + '\n');
