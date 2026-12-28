import assert from 'node:assert/strict';
import { readFileSync, writeFileSync, appendFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { renderReport, renderUploadReport, renderUsage } from './format.mjs';

// 仅允许 Nix 平台名，避免把构建配置、摘要或自定义附件名称回显到公开报告。
const platform = /^(x86_64|aarch64|i686|armv[67]l|riscv64|mips64el|powerpc64le|s390x|wasm32)-(linux|darwin|freebsd|netbsd|openbsd|wasi)$/;

export function uploadNames(pages) {
  const names = pages.flatMap(page=>page.artifacts.map(a=>a.name)).filter(name=>{
    const m = /^nixcache-upload-(?:build-(.+)|prepare|publish|gc)-attempt-[0-9]+$/.exec(name);
    return m && (!m[1] || platform.test(m[1]));
  });
  return [...new Set(names)].sort();
}

// 空步骤必须与未分配 Runner 同时成立。API 缺字段时保守地要求计量。
export function unassigned(job) {
  return ['cancelled', 'failure'].includes(job.conclusion) &&
    Array.isArray(job.steps) && job.steps.length === 0 && job.runner_id === 0 && !job.runner_name;
}

export function expectedUploadSources(jobs, { prepareJob, publishJob, gcJob, buildPrefix }, skipped = []) {
  const sources = new Map(), executions = new Map();
  for (const job of jobs) {
    assert.ok(Number.isSafeInteger(job.run_attempt) && job.run_attempt > 0, '任务缺少重跑次数，无法完整统计');
    // GitHub 复用成功任务时保留执行时间；归回最早真实尝试，避免重复计算。
    const identity = job.started_at && job.completed_at
      ? JSON.stringify([job.name, job.started_at, job.completed_at]) : Symbol();
    const previous = executions.get(identity);
    if (!previous || job.run_attempt < previous.run_attempt) executions.set(identity, job);
  }
  for (const job of executions.values()) {
    if (job.conclusion === 'skipped') continue;
    const attempt = job.run_attempt;
    let key, label;
    if (prepareJob && job.name === prepareJob) {
      key = `nixcache-upload-prepare-attempt-${attempt}`;
      label = `缓存初始化（第 ${attempt} 次运行）`;
    } else if (publishJob && job.name === publishJob) {
      key = `nixcache-upload-publish-attempt-${attempt}`;
      label = `索引与账本（第 ${attempt} 次运行）`;
    } else if (buildPrefix && job.name.startsWith(buildPrefix + ' ')) {
      const system = job.name.slice(buildPrefix.length).trim();
      assert.ok(platform.test(system), '未知构建平台');
      key = `nixcache-upload-build-${system}-attempt-${attempt}`;
      label = `${system} 上传（第 ${attempt} 次运行）`;
    } else if (gcJob && job.name === gcJob) {
      key = `nixcache-upload-gc-attempt-${attempt}`;
      label = `GC 元数据上传（第 ${attempt} 次运行）`;
    }
    if (key && unassigned(job)) skipped.push(label);
    else if (key) sources.set(key, {key, label});
  }
  return [...sources.values()];
}


if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [, , mode, file, output] = process.argv;
  const data = JSON.parse(readFileSync(mode==='artifacts'?0:file));
  if (mode === 'artifacts') {
    for (const name of uploadNames(data)) console.log(name);
  } else if (mode === 'expected') {
    const skipped = [];
    const sources = expectedUploadSources(data, {
      prepareJob:process.env.PREPARE_JOB, publishJob:process.env.PUBLISH_JOB,
      gcJob:process.env.GC_JOB, buildPrefix:process.env.BUILD_PREFIX,
    }, skipped);
    if (skipped.length) {
      appendFileSync(process.env.GITHUB_STEP_SUMMARY,
        '未分配 Runner，未执行上传的任务共 ' + skipped.length + ' 个。\n\n');
      writeFileSync(output + '.unassigned', JSON.stringify(skipped));
    }
    writeFileSync(output, JSON.stringify(Object.fromEntries(sources.map(({key,label}) => [key,label]))));
  } else {
    const summary = data.cloudflare ? renderUsage(data) : data.inventory ? renderReport(data) : renderUploadReport(data);
    if (data.cloudflare && !data.cloudflare.complete) console.log('::warning::Cloudflare 用量不完整，已保留可核实的指标。');
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, summary);
    if (data.uploads && !data.uploads.complete) console.log('::warning::上传计量不完整，请查看运行摘要。');
  }
}
