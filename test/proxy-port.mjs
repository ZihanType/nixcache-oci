// 测试使用单独的回环端口，避免连到开发机上的常驻个人代理。
import { once } from 'node:events';
import { createServer } from 'node:net';

const listener = createServer().listen(0, '127.0.0.1');
await once(listener, 'listening');
export const port = String(listener.address().port);
export const url = 'http://127.0.0.1:' + port;
listener.close();
await once(listener, 'close');
