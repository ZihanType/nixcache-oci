import assert from 'node:assert/strict';
import { readFileSync, writeFileSync, appendFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { renderReport, renderUploadReport } from './format.mjs';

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
    } else if (buildPrefix && job.name.startsWith(buildPrefix + ' ')) {
      const match = /^([a-z0-9_-]+)$/.exec(job.name.slice(buildPrefix.length).trim());
      assert.ok(match, '未知构建平台');
      const [, system] = match;
      key = `nixcache-upload-build-${system}-attempt-${attempt}`;
      label = `${system} 上传（第 ${attempt} 次运行）`;
    } else if (publishJob && job.name === publishJob) {
      key = `nixcache-upload-publish-attempt-${attempt}`;
      label = `索引发布（第 ${attempt} 次运行）`;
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
  const data = JSON.parse(readFileSync(file));
  if (mode === 'expected') {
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
    const summary = data.inventory ? renderReport(data) : renderUploadReport(data);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, summary);
    if (data.uploads && !data.uploads.complete) console.log('::warning::上传计量不完整，请查看运行摘要。');
  }
}
