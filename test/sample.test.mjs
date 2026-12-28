import test from 'node:test';
import {readFileSync} from 'node:fs';
import assert from 'node:assert/strict';
import { renderSample, sample } from '../actions/capture/sample.mjs';
test('覆盖率不等于复用，已有路径、未知来源、直连外部和探针分列',()=>{
  const paths = Array.from({length:6},(_,n)=>({path:'/nix/store/'+String(n).repeat(32)+'-output',
    narSize:20, references:[], signatures:['test']}));
  const id = p=>p.path.slice(11,43);
  const raw = JSON.stringify({capture:{paths,runtime:[paths[0].path],probe:paths[5].path},
    outcomes:Object.fromEntries(paths.map(p=>[id(p),{kind:'reused'}])),system:'x86_64-linux'});
  const baseline = Object.fromEntries(paths.map((p,i)=>[id(p),{archive:'abc',stored:12,verified:i!==3,covered:true,served:true}]));
  const result = sample(raw,baseline,{before:[paths[0].path],copies:{
    [paths[1].path]:'proxy',[paths[2].path]:'external',[paths[3].path]:'proxy'}});
  assert.deepEqual(result.paths.map(p=>p.source),['local','private','other','unknown','unknown','probe']);
  assert.ok(result.paths.every(p=>p.covered));
  const missing = sample(raw,baseline,{});
  assert.equal(missing.paths[1].source,'missing');
  assert.match(renderSample(missing), /私有复制 未知，其中同轮跨机 未知，重跑 未知/);
  assert.match(renderSample(result), /私有复制 1 \/ 4，其中同轮跨机 0，重跑 0/);
});

test('私有下载核对归档和发布者，构建前覆盖与跨机、重跑分别计数', () => {
  const paths = Array.from({length:7}, (_,n) => ({
    path:'/nix/store/'+String(n).repeat(32)+'-output', narSize:20, references:[], signatures:['test']
  }));
  const id = p => p.path.slice(11,43);
  const map = f => Object.fromEntries(paths.map((p,i)=>[id(p),f(i)]));
  const origin = {run_id:42,run_attempt:2,runner_id:'reader'};
  const raw = JSON.stringify({origin,system:'x86_64-linux',capture:{paths,runtime:[],private:map(i=>({entry:{
    nar_digest:'abc',narinfo_meta:{file_size:12},origin:{
      run_id:i===0?41:42,run_attempt:i===4?1:2,runner_id:i===6?'reader':'writer'
    }
  }}))},outcomes:map(()=>({kind:'reused'}))});
  const evidence = {before:[],copies:Object.fromEntries(paths.filter((_,i)=>i!==2&&i!==3).map(p=>[p.path,'proxy']))};
  const result = sample(raw,map(i=>({archive:'abc',stored:12,verified:true,covered:i===0||i===4,served:i!==5})),evidence,
    {records:[{path:paths[3].path,observedAtMs:1,outcome:'reused'}]});
  const expected = JSON.parse(readFileSync('crates/nixcache/src/report/reuse-sample.json','utf8'));
  assert.deepEqual(result.paths.map(({source,covered})=>({source,covered})),expected);
});

test('本机候选路径即使复用已有正文也计算核实延迟，覆盖与跨机命中不混入', () => {
  const paths = [1,2,3].map(n=>({path:'/nix/store/'+String(n).repeat(32)+'-item', narSize:10, references:[]}));
  const rows = f => Object.fromEntries(paths.map((p,i)=>[p.path.slice(11,43), f(i)]));
  const origin = {run_id:7,run_attempt:1,runner_id:'writer'};
  const raw = JSON.stringify({origin,system:'x86_64-linux',capture:{runtime:[],paths,
    private:rows(i=>({staged:i!==2,entry:{origin:i===1 ? {...origin,runner_id:'other'} : origin,added:'1970-01-01T00:00:01.200Z'}}))},
    outcomes:rows(()=>({kind:'reused'}))});
  const baseline = rows(i=>({archive:'existing',stored:12,verified:true,covered:i===2,served:false}));
  const records = paths.map(item=>({path:item.path,built:true,outcome:'prepared',observedAtMs:1100,finishedAtMs:1200}));
  const {timing} = sample(raw,baseline,{before:[],startedAtMs:1000,finishedAtMs:1200},
    {records,closedAtMs:1300,uploads:[{event:'journal',version:1}]});
  assert.deepEqual(timing.latencyMs,[100]);
  assert.equal(timing.unknown,0);
  assert.equal(timing.uploadBytes,0);
});

test('后台准备失败后才补漏的产物保留构建来源，核实时间未知', () => {
  const id = '1'.repeat(32);
  const path = '/nix/store/' + id + '-retry';
  const origin = {run_id:7,run_attempt:1,runner_id:'a'};
  const raw = JSON.stringify({origin,capture:{runtime:[],paths:[{path,narSize:10,references:[]}],
    private:{[id]:{staged:true,entry:{origin}}}},outcomes:{[id]:{kind:'uploaded'}}});
  const result = sample(raw,{[id]:{archive:'abc',stored:12}},{before:[],startedAtMs:0,finishedAtMs:1200},
    {records:[{path,built:true,outcome:'deferred',observedAtMs:100,finishedAtMs:400}],closedAtMs:1400});
  assert.equal(result.paths[0].source,'built');
  assert.deepEqual(result.timing.latencyMs,[]);
  assert.equal(result.timing.unknown,1);
});

test('跨构建结束的请求分段计量，并行传输取时间并集，漏通知延迟未知', () => {
  const paths = [1,2].map(n=>({path:'/nix/store/'+String(n).repeat(32)+'-item',narSize:20,references:[]}));
  const fields = f => Object.fromEntries(paths.map(p=>[p.path.slice(11,43), f()]));
  const origin = {run_id:7,run_attempt:1,runner_id:'a'};
  const raw = JSON.stringify({origin,system:'x86_64-linux',capture:{runtime:[],paths,
    private:fields(()=>({entry:{origin,added:'1970-01-01T00:00:01.125Z'}}))}, outcomes:fields(()=>({kind:'uploaded'}))});
  const uploads = [{event:'journal',version:1}, {event:'begin',id:'a'}, {event:'begin',id:'b'},
    {event:'end',id:'b',body_bytes:80,timeline:[[1030,40],[1060,40]]},
    {event:'end',id:'a',body_bytes:90,timeline:[[1010,30],[1080,20],[1100,40]]}];
  const sampleRun = () => sample(raw,fields(()=>({archive:'abc',stored:12,verified:false,covered:false,served:false})),{before:[],startedAtMs:1000,finishedAtMs:1100},
    {uploads,records:[{path:paths[0].path,observedAtMs:1025,finishedAtMs:1125,outcome:'prepared'}],closedAtMs:1250});
  const result = sampleRun();
  assert.deepEqual(result.timing,{buildMs:100,uploadBytes:130,overlapMs:90,finishMs:150,
    latencyMs:[100],unknown:1});
  uploads.pop();
  assert.equal(sampleRun().timing.uploadBytes,null);
});
