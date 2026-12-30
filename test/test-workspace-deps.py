"""检查根清单只管理依赖来源和版本，各成员显式选择功能。"""

import json
from pathlib import Path
import subprocess
import tomllib

metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
))
errors = []
root = Path(metadata["workspace_root"]) / "Cargo.toml"
workspace = tomllib.loads(root.read_text(encoding="utf-8"))["workspace"]
for name, spec in workspace["dependencies"].items():
    if not isinstance(spec, dict) or spec.get("default-features") is not False or "features" in spec:
        errors.append(f"{root} {name} 必须设置 default-features = false，功能由成员选择")

for package in metadata["packages"]:
    path = Path(package["manifest_path"])
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    if package["name"] == "nixcache":
        # TryFromBigIntError 仅在 std 下实现 Error。Linux 的 secret-service 会间接启用它。
        bigint = data["dependencies"].get("num-bigint", {})
        if not isinstance(bigint, dict) or "std" not in bigint.get("features", []):
            errors.append(f"{path} 报告转换错误需要显式启用 num-bigint 的 std 功能")
    for scope in [data, *data.get("target", {}).values()]:
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            for name, spec in scope.get(section, {}).items():
                if not isinstance(spec, dict) or spec.get("workspace") is not True or "version" in spec:
                    errors.append(f"{path} [{section}] {name} 必须使用 workspace = true 继承依赖")
                elif spec.get("default-features") or "default" in spec.get("features", []):
                    errors.append(f"{path} [{section}] {name} 应逐项启用所需功能")
if errors:
    raise SystemExit("\n".join(errors))
