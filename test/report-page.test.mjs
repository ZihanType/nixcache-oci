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

test('网关查询成功但无记录时才显示空结果，失败和未查询单独处理', () => {
  const data = {start:'2026-12-22', end:'2026-12-23', issues:[], uploads:[], inventory:[], retention:[], reuse:[]};
  const empty = render({...data,worker:[]});
  assert.match(empty('main').text, /没有网关请求记录/);
  assert.equal(empty('alerts').text, '');
  const failed = render({...data,worker:null,issues:['请先运行 cf auth login']});
  assert.match(failed('alerts').text, /cf auth login/);
  assert.doesNotMatch(failed('main').text, /没有网关请求记录/);
  assert.doesNotMatch(render(data)('main').text, /网关/);
});

test('离线报告按平台、用途、单位和日期筛选，保留真实零值与缺失提示', () => {
  const rate = coverage => ({coverage,private:0,all:null,counts:{unknown:1}});
  const day = '2026-12-22';
  const get = render({
    start:day, end:'2026-12-23', issues:['部分缺失'], uploads:[], inventory:[],
    retention:[{runtime:3,build:1,probe:3,requests:0,averageBytes:0,peakBytes:0,endBytes:0}],
    worker:[{day,requests:1,metadata:1,archives:0,head:0,private:0,official:0,redirect:0,errorRate:0,meanMs:19,miss:1}],
    reuse:[{day,platform:'all',purpose:'all',paths:rate(52),bytes:rate(10)},
      {day,platform:'Linux',purpose:'regular',paths:rate(81),bytes:rate(67)}]
  });
  assert.equal(get('alerts').textContent, '部分缺失');
  assert.match(get('main').text, /52\.00%/);
  assert.match(get('main').text, /0\.00%/);
  assert.match(get('main').text, /暂无数据/);
  assert.match(get('main').text, /19\.0 ms/);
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
