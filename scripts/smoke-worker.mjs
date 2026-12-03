// 仅检查 Runner 本地核心入口，不访问线上 Worker 或注册表。
for (let attempt = 0; attempt < 40; attempt++) {
  try {
    const response = await fetch('http://127.0.0.1:8787/nix-cache-info', { signal: AbortSignal.timeout(1000) });
    if (response.ok && (await response.text()).includes('StoreDir: /nix/store')) {
      console.log('Worker 核心已在本地运行时完成真实请求。');
      process.exit(0);
    }
  } catch {}
  await new Promise(resolve => setTimeout(resolve, 1000));
}
throw new Error('Worker 核心未能在本地运行时就绪');
