import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import test from 'node:test';

// 执行导出页面的内嵌脚本，只提供它实际使用的 DOM 接口，无需网络和浏览器。
class Element {
  children = [];
  textContent = '';
  append(child) { this.children.push(child); }
  replaceChildren() { this.children = []; }
  get childElementCount() { return this.children.length; }
  setAttribute(name, value) { this[name] = value; }
  addEventListener(name, listener) { this[name] = listener; }
  get text() { return this.textContent + this.children.map(child => child.text).join(' '); }
}

function render(data) {
  const html = readFileSync('crates/nixcache/src/report/dashboard.html', 'utf8');
  assert.ok(!/<(?:link|script) [^>]*(?:href|src)=/.test(html));
  const script = html.split('<script>')[1].split('</script>')[0];
  const elements = Object.fromEntries(['main','nav','alerts','from','to','purpose','platform','unit','#data']
    .map(key => [key, new Element()]));
  const get = key => elements[key];
  const create = () => new Element();
  get('purpose').value = 'all';
  get('platform').value = 'all';
  get('unit').value = 'paths';
  get('#data').textContent = JSON.stringify(data);
  runInNewContext(script, {document:{querySelector:get, getElementById:get, createElement:create, createElementNS:create}});
  return get;
}

test('离线报告按平台、用途、单位和日期筛选，保留真实零值与缺失提示', () => {
  const rate = coverage => ({coverage,private:0,all:null,counts:{unknown:1}});
  const day = '2026-12-22';
  const get = render({
    start:day, end:'2026-12-23', issues:['部分缺失'], uploads:[], inventory:[],
    retention:[{runtime:3,build:1,probe:3,requests:0,averageBytes:0,peakBytes:0,endBytes:0}],
    reuse:[{day,platform:'all',purpose:'all',paths:rate(52),bytes:rate(10)},
      {day,platform:'Linux',purpose:'regular',paths:rate(81),bytes:rate(67)}]
  });
  assert.equal(get('alerts').textContent, '部分缺失');
  assert.match(get('main').text, /52\.00%/);
  assert.match(get('main').text, /0\.00%/);
  assert.match(get('main').text, /暂无数据/);
  get('platform').value = 'Linux';
  get('purpose').value = 'regular';
  get('unit').value = 'bytes';
  get('nav').change();
  assert.match(get('main').text, /67\.00%/);
  assert.doesNotMatch(get('main').text, /52\.00%/);
  get('from').value = '2026-12-23';
  get('nav').change();
  assert.doesNotMatch(get('main').text, /67\.00%/);
  assert.match(get('main').text, /3 \/ 1 \/ 3/);
  get('to').value = day;
  get('nav').change();
  assert.match(get('main').text, /开始日期/);
});

test('离线报告并列跨机与重跑、同组样本和两种额度，缺失时显示未知',()=>{
  const day='2026-12-22';
  const paths={coverage:20,private:10,all:10,counts:{unknown:1,crossRunner:3,rerun:2}};
  const scope={queries:55,requests:123,requestsPercent:0.123,cpuP50Ms:0.4,cpuP99Ms:1.6,rowsRead:10,rowsWritten:5};
  const get=render({start:day,end:day,issues:[],uploads:[],inventory:[],retention:[],
    reuse:[{day,platform:'all',purpose:'all',paths}],
    timing:[{day,platform:'macOS',purpose:'regular',run:1,attempt:1,inputGroup:1,cacheGroup:2,buildMs:80,finishMs:75,
      uploadBytes:100,overlapMs:30,latencyP50Ms:null,latencyP99Ms:null,known:0,unknown:3}],
    usage:[{day,run:1,attempt:1,daily:{project:scope,account:{ingestionBytes:0,ingestionPercent:0}},fullRun:{project:scope,account:{}}}]});
  const text=get('main').text;
  assert.match(text,/同轮跨机 3.*重跑 2/);
  assert.match(text,/macOS.*输入组 1.*缓存组 2.*75 ms/);
  assert.match(text,/未知 3/);
  assert.match(text,/账户.*未知.*项目.*123/);
  assert.match(text,/100000 请求、5000000 读行、100000 写行/);
  assert.match(text,/整次运行.*D1 查询 55.*账户共享观测摄入 0.0 B/);
});

test('离线报告列出各库最近样本的采样范围，明确区分很小的正数、零和未知',()=>{
  const day='2026-12-22',earliest='2026-12-21T23:42:57Z',latest='2026-12-22T00:03:10Z';
  const account={storageSample:{bytes:12288,percent:0.00024576,databases:2,earliest,latest}};
  const project={storageSample:{bytes:0,percent:0,databases:1,earliest:latest,latest}};
  const get=render({start:day,end:day,issues:[],uploads:[],inventory:[],retention:[],reuse:[],
    usage:[{day,run:1,attempt:1,daily:{account,project}},{day,run:2,attempt:1,daily:{account:{},project:{}}}]});
  const text=get('main').text;
  assert.match(text,/近 24 小时.*实时.*未知/);
  assert.match(text,/账户.*12\.0 KiB.*<0\.01%.*2 库/);
  assert.ok(text.includes(earliest+' 至 '+latest));
  assert.match(text,/项目.*0\.0 B.*0\.00%.*1 库.*2026-12-22T00:03:10Z/);
  assert.match(text,/运行 2.*D1 存储样本 未知/);
});
