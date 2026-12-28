import { appendFileSync, readFileSync, statfsSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const reasons = {
  manual:'手动要求完整验收', bootstrap:'新缓存包首次发布', rollout:'尚无本次切换后的完整验收成功记录',
  history:'无法确认验收历史，执行完整验收', daily:'今日尚未通过定时完整验收',
  catchup:'昨日缺少定时完整验收成功记录，补验本轮快照',
  regular:'常规构建', covered:'今日定时完整验收已通过'
};

export function level(reason) {
  if (!Object.hasOwn(reasons, reason)) throw Error('无法确认原验收级别');
  return ['regular','covered'].includes(reason) ? 'incremental' : 'full';
}

function number(n) {
  if (!Number.isSafeInteger(n) || n < 0) throw Error('验收计量无效');
  return n;
}

export function checkSpace(mode, peak, free, clean) {
  if (mode === 'incremental') return false;
  if (mode !== 'full') throw Error('无效验收级别');
  // 平台串行，以最大未压缩闭包估算，并为临时文件和元数据预留 1 GiB。
  const needed = number(peak) + 1024**3;
  if (free() >= needed) return false;
  clean();
  if (free() < needed) throw Error('完整验收磁盘空间不足');
  return true;
}

function bytes(n) {
  let i = 0;
  while (n >= 1024 && i < 3) { n /= 1024; i++; }
  return n.toFixed(2)+' '+['B','KiB','MiB','GiB'][i];
}

export function render(s, totalMs) {
  const time = ms => (number(ms)/1000).toFixed(2)+' 秒';
  if (level(s.reason) !== s.level) throw Error('验收级别不一致');
  const only = number(s.dependencyOnly.length);
  const platforms = number(s.platforms);
  if (!platforms || only > number(s.partialPlatforms) || s.partialPlatforms > platforms) throw Error('验收范围不一致');
  const f = s.faults;
  const outcome = f ? [
    '| **验收失败** | 缺失 '+number(f.missing)+'，鉴权失败 '+number(f.authentication)+
      '，超时 '+number(f.timeout)+'，服务故障 '+number(f.transient)+'，内容冲突 '+number(f.conflict)+' |',
  ] : [
    '| 平台探针验证 | '+time(s.probeMs)+' |',
    only === platforms ? '| 运行时闭包 | 没有成功的系统根产物，无需恢复 |' :
    s.level === 'full' ? '| 运行时闭包恢复及验证 | '+time(s.runtimeMs)+' |' :
      '| 运行时变化归档验证 | '+time(s.streamMs)+' |',
    '| 校验归档 | '+number(s.archives)+' 个 |',
  ];
  return [
    '### 原始快照验收','', '| 项目 | 结果 |','|---|---:|',
    '| 验收级别 | '+(s.level === 'full' ? '完整' : '增量')+' |',
    '| 选择原因 | '+reasons[s.reason]+' |',
    '| 验收范围 | '+platforms+' 个平台，其中 '+s.partialPlatforms+' 个构建未完成，'+only+' 个仅有构建依赖 |',
    '| 原始快照检查 | '+time(s.snapshotMs)+' |',
    '| 去重后的私有路径与归档 | '+number(s.privatePaths)+' 条路径，'+number(s.privateCount)+' 份归档 |',
    '| 私有归档检查 | 正文 '+number(s.blobChecks)+' 次，受控清单 '+number(s.manifestChecks)+' 次，'+time(s.headsMs)+' |',
    ...outcome,
    '| 归档实际下载量 | '+bytes(number(s.streamBytes)+number(s.proxyBytes))+' |',
    '| 磁盘清理 | '+(s.cleaned ? time(s.cleanupMs) : '已跳过')+' |',
    '| **验收总耗时** | **'+time(totalMs)+'** |',''
  ].join('\n');
}

function main(cmd, tmp) {
  const read = file => JSON.parse(readFileSync(join(tmp,file),'utf8'));
  const stats = read('verification/stats.json');
  if (stats.level !== level(stats.reason)) throw Error('验收级别不一致');
  if (cmd === 'space') {
    const start = Date.now();
    stats.cleaned = checkSpace(stats.level, stats.peakBytes, () => {
      const fs = statfsSync(tmp);
      return fs.bavail * fs.bsize;
    }, () => {
      // 只清理一次性 GitHub 托管 Linux Runner 的已知预装目录。
      if (process.env.RUNNER_ENVIRONMENT !== 'github-hosted' || process.platform !== 'linux')
        throw Error('完整验收空间不足，保留自管机器目录');
      execFileSync('sudo',['rm','-rf','/usr/local/lib/android','/usr/share/dotnet','/opt/ghc'],{stdio:'pipe'});
    });
    stats.cleanupMs = Date.now() - start;
    writeFileSync(join(tmp,'verification/stats.json'), JSON.stringify(stats));
    return;
  }
  if (cmd !== 'report') throw Error('无效验收操作');
  const result = {...stats, ...read('verification/download.json')};
  const total = Date.now()-number(Number(process.env.VERIFY_START));
  appendFileSync(process.env.GITHUB_STEP_SUMMARY,render(result,total));
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { main(process.argv[2],process.env.RUNNER_TEMP); }
  catch {
    console.error(process.argv[2] === 'space' ?
      '::error::验收磁盘空间不足或空间检查失败，未降低验收级别。' :
      '::error::无法确认验收级别或统计结果，请检查原验收快照和验收步骤。');
    process.exitCode = 1;
  }
}
