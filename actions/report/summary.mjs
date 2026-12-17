import assert from 'node:assert/strict';
import { readFileSync, writeFileSync, appendFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { renderReport, renderUploadReport } from './format.mjs';

export function expectedUploadSources(jobs, { prepareStep, captureStep, publishStep, gcStep, buildPrefix }) {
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
    const executed = name => name && job.steps?.some(step => step.name === name && step.conclusion !== 'skipped');
    const attempt = job.run_attempt;
    let key, label;
    if (executed(prepareStep)) {
      key = `nixcache-upload-prepare-attempt-${attempt}`;
      label = `缓存初始化（第 ${attempt} 次运行）`;
    } else if (executed(captureStep)) {
      const match = job.name.startsWith(buildPrefix) && /^([a-z0-9_-]+)$/.exec(job.name.slice(buildPrefix.length).trim());
      assert.ok(match, '未知构建平台');
      const [, system] = match;
      key = `nixcache-upload-build-${system}-attempt-${attempt}`;
      label = `${system} 上传（第 ${attempt} 次运行）`;
    } else if (executed(publishStep)) {
      key = `nixcache-upload-publish-attempt-${attempt}`;
      label = `索引发布（第 ${attempt} 次运行）`;
    } else if (executed(gcStep)) {
      key = `nixcache-upload-gc-attempt-${attempt}`;
      label = `GC 元数据上传（第 ${attempt} 次运行）`;
    }
    if (key) sources.set(key, {key, label});
  }
  return [...sources.values()];
}


if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [, , mode, file, output] = process.argv;
  const data = JSON.parse(readFileSync(file));
  if (mode === 'expected') {
    const sources = expectedUploadSources(data, {
      prepareStep:process.env.PREPARE_STEP, captureStep:process.env.CAPTURE_STEP, publishStep:process.env.PUBLISH_STEP,
      gcStep:process.env.GC_STEP, buildPrefix:process.env.BUILD_PREFIX,
    });
    writeFileSync(output, JSON.stringify(Object.fromEntries(sources.map(({key,label}) => [key,label]))));
  } else {
    const summary = data.inventory ? renderReport(data) : renderUploadReport(data);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, summary);
    console.log(summary);
  }
}
