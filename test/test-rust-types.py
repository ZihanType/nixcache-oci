"""约束整个工作区的 JSON 接收入口和错误返回类型，包含 Rust 测试。"""

from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]
JSON = ROOT / "crates/nixcache-core/src/json.rs"
RULES = {
    "已知 JSON 必须使用类型": r"\bjson!\s*[(\[{]|\b(?:from_value|to_value)\b|serde_json::(?:\{[^}]*\b)?Value\b",
    "不得擦除错误类型": r"\b(?:BoxedError2|ViaRoot|anyhow::Error|Box\s*<\s*dyn\s+(?:[\w:]+::)?Error\b)",
    "不得用 I/O 错误包装业务错误": (
        r"\b(?:io::Error|IoError|Error)::(?:other\b|new\s*\(\s*(?:io::)?ErrorKind::)"
    ),
    "转换错误必须能按类型匹配": r"\btype\s+(?:Err|Error)\s*=\s*(?:String|&'static str)\s*;",
    "不得提供未校验的业务构造入口": r"\bfn\s+(?:new_unchecked|from_unchecked)\s*\(",
}
DECODER = r"serde_json::(?:\{[^}]*\b)?(?:from_reader|from_str|from_slice|Deserializer)\b"


def violations():
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    if workspace.get("lints", {}).get("rust", {}).get("unused_must_use") != "deny":
        yield "工作区编译必须拒绝未使用的解析结果"
    for lint in ("as_conversions", "arithmetic_side_effects"):
        if workspace.get("lints", {}).get("clippy", {}).get(lint) != "deny":
            yield f"工作区必须禁用 clippy::{lint}"
    if "thiserror" in workspace["dependencies"]:
        yield "错误传播统一使用 error2"
    for member in workspace["members"]:
        manifest = tomllib.loads((ROOT / member / "Cargo.toml").read_text())
        if not manifest.get("lints", {}).get("workspace"):
            yield f"{member} 未继承工作区编译检查"
    for path in sorted((ROOT / "crates").rglob("*.rs")):
        text = path.read_text()
        rules = RULES.copy()
        if "src" in path.relative_to(ROOT).parts:
            if path != ROOT / "crates/nixcache/src/diagnostic.rs":
                rules["命令文本和提示必须走输出宏"] = r"\be?print(?:ln)?!\s*[(\[{]"
            if path != ROOT / "crates/nixcache-core/src/output.rs":
                rules["输出目标统一由专用宏定义"] = r'\btarget:\s*"nixcache::|"nixcache::(?:result|public|terminal|diagnostic|private|runtime)"'
        if path != JSON:
            rules["JSON 输入必须先校验重复键"] = DECODER
        for reason, pattern in rules.items():
            for match in re.finditer(pattern, text):
                line = text.count("\n", 0, match.start()) + 1
                yield f"{path.relative_to(ROOT)}:{line} {reason}"


if __name__ == "__main__":
    problems = list(violations())
    if problems:
        raise SystemExit("\n".join(problems))
