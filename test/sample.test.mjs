import test from 'node:test';
import assert from 'node:assert/strict';
import { sample } from '../actions/capture/sample.mjs';
test('覆盖率不等于复用，已有路径、未知来源、直连外部和探针分列',()=>{
  const paths = Array.from({length:6},(_,n)=>({path:'/nix/store/'+String(n).repeat(32)+'-output',
    narSize:20, references:[], signatures:['test']}));
  const id = p=>p.path.slice(11,43);
  const raw = JSON.stringify({capture:{paths,runtime:[paths[0].path],probe:paths[5].path},
    outcomes:Object.fromEntries(paths.map(p=>[id(p),{kind:'reused'}])),system:'x86_64-linux'});
  const baseline = Object.fromEntries(paths.map((p,i)=>[id(p),['abc',12,i!==3]]));
  const result = sample(raw,baseline,{before:[paths[0].path],copies:{
    [paths[1].path]:'proxy',[paths[2].path]:'external',[paths[3].path]:'proxy'}});
  assert.deepEqual(result.paths.map(p=>p.source),['local','private','other','unknown','unknown','probe']);
  assert.ok(result.paths.every(p=>p.covered));
  assert.equal(sample(raw,baseline,{}).paths[1].source,'missing');
});
