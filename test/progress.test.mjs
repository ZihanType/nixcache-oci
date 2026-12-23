import assert from 'node:assert/strict';
import test from 'node:test';
import { formatProgress } from '../actions/progress.mjs';

test('结构化阶段计时只允许固定阶段和非负计数，丢弃额外文本', () => {
  const event = {prefix:'发布进度',stage:'校验平台回执',status:'完成',finished:1,total:1,ms:17,
    hits:1,misses:0,invalid:0,stored:1,writeErrors:0,get:0,head:1,writes:0,deletes:0,
    retries:0,retryMs:0,waitMs:0,unexpected:'private'};
  assert.match(formatProgress(event), /校验平台回执.*17 ms/);
  assert.doesNotMatch(formatProgress(event), /private/);
  for (const invalid of [{ms:-1},{get:'8'},{stage:'未知'},{prefix:'::error::'},{status:'完成\nprivate'}]) {
    assert.equal(formatProgress({...event,...invalid}),null);
  }
});
