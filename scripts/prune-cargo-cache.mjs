// 构建任务的 post 步骤完成后，核实新缓存确实可见，再轮换本分支的旧缓存。
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

// 只处理本仓库复合 Action 写入的键。工具链和构建输入参与恢复，不参与分组清理。
const keyPattern = /^(?:(cargo-download)|(cargo-(?:X64|ARM64)-(?:lint|unit|wasm|worker|release))-[a-f0-9]+(?:-[a-z0-9.-]+)?)-(\d+)-(\d+)$/;

export function obsoleteCaches(entries, ref, run, attempt) {
  const current = new Map();
  const older = [];
  for (const entry of entries) {
    if (entry.ref !== ref || !Number.isSafeInteger(entry.id) || !(entry.size_in_bytes > 0)) continue;
    const match = keyPattern.exec(entry.key);
    if (!match) continue;
    const [, download, build, id, retry] = match;
    const group = download ?? build;
    if (id === run && retry === attempt) {
      current.set(group, entry);
    } else if (BigInt(id) < BigInt(run) || (id === run && Number(retry) < Number(attempt))) {
      older.push({ group, entry });
    }
  }
  return older.filter(({ group, entry }) => {
    const saved = current.get(group);
    return saved && Date.parse(entry.created_at) < Date.parse(saved.created_at);
  }).map(({ entry }) => entry.id);
}

export function prune(env, api) {
  const { GITHUB_REF: ref, GITHUB_RUN_ID: run, GITHUB_RUN_ATTEMPT: attempt } = env;
  if (!['push', 'workflow_dispatch'].includes(env.GITHUB_EVENT_NAME) || !ref?.startsWith('refs/heads/')) return;

  // 先取完所有分页再删除，避免删除前一页后跳过后一页的记录。
  const endpoint = 'repos/{owner}/{repo}/actions/caches';
  const pages = JSON.parse(api('--paginate', '--slurp', '--method', 'GET', endpoint,
    '-f', `ref=${ref}`, '-f', 'key=cargo-', '-F', 'per_page=100'));
  const entries = pages.flatMap(page => page.actions_caches);
  for (const id of obsoleteCaches(entries, ref, run, attempt)) {
    api('--method', 'DELETE', `${endpoint}/${id}`);
    console.log(`已删除本分支旧 Cargo 缓存 ${id}`);
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  prune(process.env, (...args) => execFileSync('gh', ['api', ...args], { encoding: 'utf8' }));
}
