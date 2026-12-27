// 发行版内部不能动态引用同标签的另一个 Action。统一生成计量和上传步骤，保留各入口的执行条件。
import { readFileSync, writeFileSync } from 'node:fs';

const observe = "env.NIXCACHE_OBSERVE == 'true'";
const rules = {
  backup: ['backup'],
  cost: ['${{ inputs.stage }}'],
  finish: ['renewal', observe+" && steps.finish.outputs.retry != 'true'"],
  freeze: ["${{ inputs.retry == 'true' && 'restore' || 'freeze' }}", observe],
  gc: ['gc', "inputs.check-permissions != 'true'"],
  proxy: ['build', "inputs.operation == 'stop' && "+observe+" && env.NIXCACHE_SYSTEM != ''"],
  report: ['inventory', "inputs.kind == 'inventory'"],
  verify: ['verify', observe],
};
const marker = '    # 以下步骤由 actions/report/cost-steps.mjs 生成';
const end = '    # 生成步骤结束';
for (const [name,[stage,when]] of Object.entries(rules)) {
  const file = new URL('../'+name+'/action.yml',import.meta.url);
  const source = readFileSync(file,'utf8');
  const [prefix,previous,...extra] = source.split(marker);
  if (previous===undefined || extra.length) throw Error(name+' 缺少唯一的成本步骤标记');
  const [,suffix,...trailing] = previous.split(end);
  if (suffix===undefined || trailing.length) throw Error(name+' 缺少唯一的结束标记');
  const platform = stage==='build'?'-${{ env.NIXCACHE_SYSTEM }}':'';
  const updated = prefix+marker+`
    - name: 汇总本阶段的匿名成本
      id: cost
      if: always()${when?' && '+when:''}
      continue-on-error: true
      shell: bash
      env:
        COST_STAGE: ${stage}
      run: node "$GITHUB_ACTION_PATH/../report/cost.mjs" "$COST_STAGE"
    - name: 保存用量核对依据
      if: always() && steps.cost.outcome == 'success'
      continue-on-error: true
      uses: actions/upload-artifact@v7
      with:
        name: nixcache-cost-${stage}${platform}-attempt-\${{ github.run_attempt }}
        path: \${{ runner.temp }}/cost-${stage}.json
        retention-days: 30
        if-no-files-found: warn
`+end+suffix;
  if (source!==updated) {
    if (process.argv.includes('--check')) throw Error(name+' 需要重新生成成本步骤');
    writeFileSync(file,updated);
  }
}
