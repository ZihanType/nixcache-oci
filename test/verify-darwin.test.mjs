import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import test from 'node:test';
import { verifyDarwin } from '../scripts/verify-darwin.mjs';

// 按 XNU mach-o/loader.h 的结构构造小端命令，路径偏移紧接固定字段并按 8 字节对齐。
function command(type, size, path) {
  const bytes = Buffer.alloc(path ? Math.ceil((size + path.length + 1) / 8) * 8 : size);
  bytes.writeUInt32LE(type);
  bytes.writeUInt32LE(bytes.length, 4);
  if (path) {
    bytes.writeUInt32LE(size, 8);
    bytes.write(path, size);
  }
  return bytes;
}

// 模拟 Zig 的签名布局，完整的一页后再放一段未满页的数据，专门检查末页边界。
const pageSize = 4096;
const codeSize = pageSize + 32;
const directory = codeSize + 24; // SuperBlob 头和单个索引，含对齐填充
const hashes = 104; // CodeDirectory 固定头 88 字节，标识符含填充 16 字节
const signatureSize = 24 + hashes + 2 * 32;

function sample(edit = () => {}) {
  const commands = {
    text: command(0x19, 72),
    main: command(0x80000028, 24),
    version: command(0x32, 24),
    dyld: command(0x0e, 12, '/usr/lib/dyld'),
    system: command(0x0c, 24, '/usr/lib/libSystem.B.dylib'),
    security: command(0x0c, 24, '/System/Library/Frameworks/Security.framework/Versions/A/Security'),
    core: command(0x0c, 24, '/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation'),
    signature: command(0x1d, 16),
  };
  commands.text.write('__TEXT', 8);
  commands.text.writeBigUInt64LE(BigInt(pageSize), 48);
  commands.text.writeUInt32LE(5, 60); // VM_PROT_READ | VM_PROT_EXECUTE
  commands.main.writeBigUInt64LE(1024n, 8);
  commands.version.writeUInt32LE(1, 8); // PLATFORM_MACOS
  commands.version.writeUInt32LE(11 << 16, 12);
  commands.signature.writeUInt32LE(codeSize, 8);
  commands.signature.writeUInt32LE(signatureSize, 12);
  // 先破坏命令再签名，确保格式与依赖检查能独立拦截问题。
  edit(commands);
  const table = Buffer.concat(Object.values(commands));
  const file = Buffer.alloc(codeSize + signatureSize);
  const header = [0xfeedfacf, 0x0100000c, 0, 2, Object.keys(commands).length, table.length];
  header.forEach((word, index) => file.writeUInt32LE(word, index * 4));
  table.copy(file, 32);

  // XNU cs_blobs.h 的 SuperBlob、CodeDirectory 和 SHA-256 页表均按 Zig 实测布局生成。
  const blob = [0xfade0cc0, signatureSize, 1, 0, 24];
  blob.forEach((word, index) => file.writeUInt32BE(word, codeSize + index * 4));
  const cd = [0xfade0c02, signatureSize - 24, 0x20400, 0x20002, hashes, 88, 0, 2, codeSize];
  cd.forEach((word, index) => file.writeUInt32BE(word, directory + index * 4));
  file.set([32, 2, 0, 12], directory + 36); // SHA-256、非平台二进制、4 KiB 页
  file.writeBigUInt64BE(BigInt(pageSize), directory + 72);
  file.writeBigUInt64BE(1n, directory + 80); // CS_EXECSEG_MAIN_BINARY
  file.write('nixcache', directory + 88);
  createHash('sha256').update(file.subarray(0, pageSize)).digest().copy(file, directory + hashes);
  createHash('sha256').update(file.subarray(pageSize, codeSize)).digest().copy(file, directory + hashes + 32);
  return file;
}

test('通过带有 ad hoc 签名的 macOS 11.0 ARM64 产物，命令行遇到非 Mach-O 时失败', () => {
  verifyDarwin(sample());
  const result = spawnSync(process.execPath, ['scripts/verify-darwin.mjs', import.meta.filename], { encoding: 'utf8' });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /Mach-O/);
});

test('拒绝错误的架构、文件类型、平台、最低版本和无效的加载命令', () => {
  for (const [offset, error] of [[4, /ARM64/], [12, /MH_EXECUTE/], [16, /加载命令/], [20, /加载命令/]]) {
    const file = sample();
    file[offset] ^= 1;
    assert.throws(() => verifyDarwin(file), error);
  }
  assert.throws(() => verifyDarwin(sample(c => c.version.writeUInt32LE(2, 8))), /macOS/);
  assert.throws(() => verifyDarwin(sample(c => c.version.writeUInt32LE(12 << 16, 12))), /11\.0/);
  assert.throws(() => verifyDarwin(sample(c => { delete c.main; })), /LC_MAIN/);
  assert.throws(() => verifyDarwin(sample(c => c.main.writeUInt32LE(0, 4))), /加载命令长度/);
});

test('拦截非系统依赖、非系统 dyld、缺失的框架和 LC_RPATH', () => {
  assert.throws(() => verifyDarwin(sample(c => c.system.write('/tmp', 24))), /不允许依赖/);
  assert.throws(() => verifyDarwin(sample(c => c.dyld.write('/tmp', 12))), /dyld/);
  assert.throws(() => verifyDarwin(sample(c => { delete c.security; })), /Security/);
  assert.throws(() => verifyDarwin(sample(c => { c.rpath = command(0x8000001c, 12, '/tmp'); })), /不允许加载命令/);
});

test('拒绝签名缺失、越界、覆盖不足、算法错误及任一页的篡改', () => {
  assert.throws(() => verifyDarwin(sample(c => { delete c.signature; })), /LC_CODE_SIGNATURE/);
  assert.throws(() => verifyDarwin(sample().subarray(0, -1)), /签名范围/);
  for (const [offset, error] of [
    [codeSize, /SuperBlob/], [directory, /CodeDirectory/], [directory + 15, /ad hoc/],
    [directory + 19, /散列表/], [directory + 31, /签名页数/], [directory + 35, /未覆盖/],
    [directory + 37, /SHA-256/], [1024, /第 1 页/], [codeSize - 1, /第 2 页/], [directory + hashes, /第 1 页/],
  ]) {
    const file = sample();
    file[offset] ^= 1;
    assert.throws(() => verifyDarwin(file), error);
  }
});
