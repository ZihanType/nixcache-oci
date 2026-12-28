// Linux 发版只接受 Zig 为 nixcache 生成的单架构 Mach-O。在 Apple Silicon 本机验证实际启动。
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

// 必需的系统运行库和证书验证框架。Zig 还可能通过 libiconv 引入 libcharset。
const required = [
  '/usr/lib/libSystem.B.dylib',
  '/System/Library/Frameworks/Security.framework/Versions/A/Security',
  '/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation',
];
const allowed = new Set([...required, '/usr/lib/libiconv.2.dylib', '/usr/lib/libcharset.1.dylib']);

// Apple XNU osfmk/kern/cs_blobs.h 的 CS_SuperBlob 和 CS_CodeDirectory 均为大端序。
// 限定 Zig 的单目录 ad hoc 签名，逐页校验完整性，不验证发布者身份。
function verifySignature(code, blob, textSize) {
  assert(blob.length >= 20 && blob.readUInt32BE(0) === 0xfade0cc0, '缺少嵌入式签名 SuperBlob');
  assert.equal(blob.readUInt32BE(4), blob.length, '签名长度错误');
  assert.equal(blob.readUInt32BE(8), 1, '签名应仅含一个目录');
  assert.equal(blob.readUInt32BE(12), 0, '签名槽必须是 CSSLOT_CODEDIRECTORY');
  const offset = blob.readUInt32BE(16);
  // SuperBlob 头和索引共 20 字节，CS_SUPPORTSEXECSEG 版本的固定目录头为 88 字节。
  assert(offset >= 20 && offset + 88 <= blob.length, '签名目录越界');
  const cd = blob.subarray(offset);
  assert.equal(cd.readUInt32BE(0), 0xfade0c02, '无效的 CodeDirectory');
  assert.equal(cd.readUInt32BE(4), cd.length, '签名目录长度错误');
  assert.equal(cd.readUInt32BE(8), 0x20400, '预期 CS_SUPPORTSEXECSEG 目录');
  assert.equal(cd.readUInt32BE(12), 0x2 | 0x20000, '预期链接器生成的 ad hoc 签名');
  const hashes = cd.readUInt32BE(16);
  const ident = cd.readUInt32BE(20);
  assert(ident >= 88 && cd.subarray(ident, hashes).indexOf(0) > 0, '签名标识符无效');
  assert.equal(cd.readUInt32BE(24), 0, '不支持额外签名槽');
  assert.equal(cd.readUInt32BE(32), code.length, '签名未覆盖整个程序');
  assert(cd[36] === 32 && cd[37] === 2, '签名必须使用 32 字节 SHA-256');
  assert.equal(cd[39], 12, 'Zig 签名页必须为 4 KiB');
  // Zig 将保留字段、散列范围表、团队标识偏移、64 位长度和可执行段起点都置零。
  assert(cd.subarray(40, 72).every(byte => byte === 0), '签名范围无效');
  assert.equal(cd.readBigUInt64BE(72), textSize, '签名与 __TEXT 大小不符');
  assert.equal(cd.readBigUInt64BE(80), 1n, '缺少主程序标志 CS_EXECSEG_MAIN_BINARY');

  const pageSize = 2 ** cd[39];
  const pages = Math.ceil(code.length / pageSize);
  assert.equal(cd.readUInt32BE(28), pages, '签名页数错误');
  assert.equal(hashes + pages * 32, cd.length, '签名散列表越界');
  for (let page = 0; page < pages; page++) {
    const bytes = code.subarray(page * pageSize, (page + 1) * pageSize);
    const digest = createHash('sha256').update(bytes).digest();
    const start = hashes + page * digest.length;
    assert(digest.equals(cd.subarray(start, start + digest.length)), `签名第 ${page + 1} 页 SHA-256 不符`);
  }
}

// 以下常量和偏移来自 XNU 的 mach-o/loader.h 和 mach/machine.h。
// lc_str 的偏移从加载命令开头计算，路径必须在该命令内结束。
function loadPath(command, headerSize) {
  const start = command.readUInt32LE(8);
  const end = command.indexOf(0, start);
  assert(start >= headerSize && end > start, 'Mach-O 加载路径无效');
  return command.toString('utf8', start, end);
}

export function verifyDarwin(file) {
  assert(file.length >= 32 && file.readUInt32LE(0) === 0xfeedfacf, '必须是 64 位小端 Mach-O');
  assert(file.readUInt32LE(4) === 0x0100000c && file.readUInt32LE(8) === 0, '必须是通用 ARM64 架构');
  assert.equal(file.readUInt32LE(12), 2, '必须是 MH_EXECUTE 可执行文件');
  const count = file.readUInt32LE(16);
  const end = 32 + file.readUInt32LE(20);
  assert(end <= file.length, 'Mach-O 加载命令表越界');
  const libraries = new Set();
  const commands = new Map();
  let position = 32;
  for (let i = 0; i < count; i++) {
    assert(position + 8 <= end, 'Mach-O 加载命令头越界');
    const type = file.readUInt32LE(position);
    const size = file.readUInt32LE(position + 4);
    assert(size >= 8 && size % 8 === 0 && position + size <= end, 'Mach-O 加载命令长度错误');
    const command = file.subarray(position, position + size);
    position += size;
    if (type === 0x0c) { // LC_LOAD_DYLIB
      const path = loadPath(command, 24);
      assert(allowed.has(path), `不允许依赖 ${path}`);
      libraries.add(path);
      continue;
    }
    if (type === 0x19) { // LC_SEGMENT_64
      assert.equal(size, 72 + 80 * command.readUInt32LE(64), '段和节的长度不符');
      if (command.toString('utf8', 8, 15) !== '__TEXT\0') continue;
    } else if ([0x02, 0x0b, 0x1b, 0x26, 0x29, 0x2a, 0x80000022].includes(type)) {
      // Zig 的符号表、动态符号表、UUID、函数起点、代码内数据、源版本和 dyld 信息。
      continue;
    } else {
      // 只允许下方检查的四种命令，拒绝 LC_RPATH、弱链接和其他依赖加载方式。
      assert([0x0e, 0x32, 0x80000028, 0x1d].includes(type), `不允许加载命令 0x${type.toString(16)}`);
    }
    assert(!commands.has(type), `重复的加载命令 0x${type.toString(16)}`);
    commands.set(type, command);
  }
  assert.equal(position, end, 'Mach-O 加载命令数与长度不符');
  for (const path of required) assert(libraries.has(path), `缺少系统依赖 ${path}`);
  const dyld = commands.get(0x0e);
  assert(dyld && loadPath(dyld, 12) === '/usr/lib/dyld', 'LC_LOAD_DYLINKER 必须使用系统 dyld');
  const build = commands.get(0x32);
  assert(build && build.length === 24 + 8 * build.readUInt32LE(20), 'LC_BUILD_VERSION 缺失或无效');
  assert.equal(build.readUInt32LE(8), 1, '必须面向 macOS');
  assert.equal(build.readUInt32LE(12), 11 << 16, '最低系统版本必须是 macOS 11.0');
  const text = commands.get(0x19);
  assert(text && text.readBigUInt64LE(40) === 0n && (text.readUInt32LE(60) & 4), '缺少可执行的 __TEXT 段');
  const textSize = text.readBigUInt64LE(48);
  const main = commands.get(0x80000028);
  assert(main?.length === 24 && main.readBigUInt64LE(8) >= end && main.readBigUInt64LE(8) < textSize, 'LC_MAIN 入口无效');
  const signature = commands.get(0x1d);
  assert.equal(signature?.length, 16, 'LC_CODE_SIGNATURE 缺失或无效');
  const limit = signature.readUInt32LE(8);
  assert(limit >= textSize && limit + signature.readUInt32LE(12) === file.length, '签名范围错误');
  verifySignature(file.subarray(0, limit), file.subarray(limit), textSize);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  assert.equal(process.argv.length, 3, '请运行 node scripts/verify-darwin.mjs <path>');
  verifyDarwin(readFileSync(process.argv[2]));
  console.log('已验证 ARM64 Mach-O 可执行文件、macOS 11.0 最低版本、系统依赖和 ad hoc 签名。');
}
