#!/usr/bin/env bash
export NIXCACHE_UNSIGNED=true
# test-purge.sh — End-to-end integration test for Cache Purge & Invalidation Workflow

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
cd "$PROJECT_DIR"

echo "=== Starting NixCache Purge & Invalidation Integration Test ==="

TMP_DIR=$(mktemp -d /tmp/nixcache-purge-test-XXXXXX)
export GITHUB_ENV="$TMP_DIR/github_env"
export GITHUB_OUTPUT="$TMP_DIR/github_output"
export GITHUB_PATH="$TMP_DIR/github_path"
touch "$GITHUB_ENV" "$GITHUB_OUTPUT" "$GITHUB_PATH"
unset NIX_CONFIG || true

REGISTRY_PORT=5015
REGISTRY_PID=""

cleanup() {
    echo ">>> Cleaning up test resources..."
    if [[ -n "${REGISTRY_PID:-}" ]]; then
        kill -9 "$REGISTRY_PID" 2>/dev/null || true
    fi
    pkill -9 -f "run_registry.py.*${REGISTRY_PORT}" 2>/dev/null || true
    podman rm -f "nixcache-registry-${REGISTRY_PORT}" 2>/dev/null || docker rm -f "nixcache-registry-${REGISTRY_PORT}" 2>/dev/null || true
    rm -rf /tmp/nixcache-test-registry-purge "$TMP_DIR"
    echo ">>> Cleanup complete."
}
trap cleanup EXIT

# 1. Start clean OCI Registry Container
echo ">>> Launching OCI registry on port ${REGISTRY_PORT}..."
pkill -9 -f "run_registry.py.*${REGISTRY_PORT}" 2>/dev/null || true
podman rm -f "nixcache-registry-${REGISTRY_PORT}" 2>/dev/null || docker rm -f "nixcache-registry-${REGISTRY_PORT}" 2>/dev/null || true
rm -rf /tmp/nixcache-test-registry-purge
mkdir -p /tmp/nixcache-test-registry-purge

python3 "$SCRIPT_DIR/run_registry.py" "$REGISTRY_PORT" /tmp/nixcache-test-registry-purge &
REGISTRY_PID=$!

for _ in {1..20}; do
    if curl -fs "http://127.0.0.1:${REGISTRY_PORT}/v2/" >/dev/null 2>&1; then
        break
    fi
    sleep 0.5
done

# 2. Build nixcache-builder binary
source test/ghcr-tools.sh

export NIXCACHE_REPO="testorg/testrepo"
export GITHUB_TOKEN="dummy-token"

# 3. Promote a dummy receipt to establish initial baseline cache-index
RECEIPT_DIR="/tmp/nixcache-test-registry-purge/receipts"
mkdir -p "$RECEIPT_DIR"
# Create dummy blobs in registry storage
mkdir -p /tmp/nixcache-test-registry-purge/blobs
touch /tmp/nixcache-test-registry-purge/blobs/sha256_0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0
touch /tmp/nixcache-test-registry-purge/blobs/sha256_1d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0
touch /tmp/nixcache-test-registry-purge/blobs/sha256_2d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0

cat << 'RECEIPT_JSON' > "$RECEIPT_DIR/receipt-x86.json"
{
  "version": 8,
  "system": "x86_64-linux",
  "repo": "testorg/testrepo",
  "origin": {
    "run_id": 100,
    "job_id": "x86"
  },
  "timestamp": "2026-08-29T10:00:00Z",
  "new_entries": {
    "0000000000000000000000000000app1": {
      "name": "my-app-1.0",
      "system": "x86_64-linux",
      "narinfo_meta": {
        "store_path": "/nix/store/0000000000000000000000000000app1-my-app-1.0",
        "nar_basename": "app1.nar.xz",
        "compression": "xz",
        "file_hash": "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
        "file_size": 500,
        "nar_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "nar_size": 500,
        "references": [
          "0000000000000000000000000000lib1-my-lib-1.0"
        ],
        "deriver": null,
        "signatures": [],
        "ca": null
      },
      "nar_digest": "sha256:0d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
      "nar_size": 500,
      "added": "2026-08-29T10:00:00Z",
      "origin": {
        "run_id": 100,
        "job_id": "x86"
      }
    },
    "0000000000000000000000000000lib1": {
      "name": "my-lib-1.0",
      "system": "x86_64-linux",
      "narinfo_meta": {
        "store_path": "/nix/store/0000000000000000000000000000lib1-my-lib-1.0",
        "nar_basename": "lib1.nar.xz",
        "compression": "xz",
        "file_hash": "sha256:1d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
        "file_size": 300,
        "nar_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "nar_size": 300,
        "references": [
          "0000000000000000000000000000car1-glibc-2.38"
        ],
        "deriver": null,
        "signatures": [],
        "ca": null
      },
      "nar_digest": "sha256:1d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
      "nar_size": 300,
      "added": "2026-08-29T10:00:00Z",
      "origin": {
        "run_id": 100,
        "job_id": "x86"
      }
    },
    "0000000000000000000000000000car1": {
      "name": "glibc-2.38",
      "system": "x86_64-linux",
      "narinfo_meta": {
        "store_path": "/nix/store/0000000000000000000000000000car1-glibc-2.38",
        "nar_basename": "car1.nar.xz",
        "compression": "xz",
        "file_hash": "sha256:2d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
        "file_size": 200,
        "nar_hash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "nar_size": 200,
        "references": [],
        "deriver": null,
        "signatures": [],
        "ca": null
      },
      "nar_digest": "sha256:2d1b50428e2194f481ad1cf387f3b8908861cf12674e1d743a6d9627fb2e2ff0",
      "nar_size": 200,
      "added": "2026-08-29T10:00:00Z",
      "origin": {
        "run_id": 100,
        "job_id": "x86"
      }
    }
  },
  "active_gc_roots": [
    "0000000000000000000000000000app1"
  ],
  "stats": {
    "discovered_outputs": 3,
    "built_paths": 3,
    "substituted_paths": 0,
    "uploaded_blobs": 3,
    "total_bytes_uploaded": 1000
  },
  "upload_complete": true,
  "observed_paths": [
    "0000000000000000000000000000app1",
    "0000000000000000000000000000lib1",
    "0000000000000000000000000000car1"
  ],
  "capture": {
    "roots": [],
    "runtime": [],
    "paths": [
      {
        "path": "/nix/store/0000000000000000000000000000app1-my-app-1.0",
        "narHash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "narSize": 500,
        "references": [
          "0000000000000000000000000000lib1-my-lib-1.0"
        ]
      },
      {
        "path": "/nix/store/0000000000000000000000000000lib1-my-lib-1.0",
        "narHash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "narSize": 300,
        "references": [
          "0000000000000000000000000000car1-glibc-2.38"
        ]
      },
      {
        "path": "/nix/store/0000000000000000000000000000car1-glibc-2.38",
        "narHash": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "narSize": 200,
        "references": []
      }
    ]
  }
}
RECEIPT_JSON
if [[ -n "${GITHUB_RUN_ATTEMPT-}" ]]; then
  sed -i "/\"capture\": {/a\\    \\\"attempt\\\": $GITHUB_RUN_ATTEMPT," "$RECEIPT_DIR/receipt-x86.json"
fi

echo ">>> Promoting initial receipt to establish baseline index..."
"$BUILDER_BIN" promote --receipt "$RECEIPT_DIR/receipt-x86.json" --target-tag cache-index

read_index() {
    curl -fsS -H 'Accept: application/vnd.oci.image.index.v1+json' \
        "http://127.0.0.1:${REGISTRY_PORT}/v2/${NIXCACHE_REPO}/nix-cache/manifests/cache-index"
}
before=$(read_index)

# 三条旧回执记录的添加时间都是 10:00 UTC。单边筛选不含边界，双边筛选包含两端。
boundary=2026-08-29T18:00:00+08:00
expect_matches() {
    local expected=$1 actual
    shift
    actual=$(RUST_LOG=off "$BUILDER_BIN" list --format json "$@" | jq -r '.matched_entries')
    if [[ "$actual" != "$expected" ]]; then
        echo "时间筛选 $* 期望匹配 $expected 条，实际匹配 $actual 条" >&2
        exit 1
    fi
}
expect_matches 0 --older-than "$boundary"
expect_matches 3 --older-than 2026-08-29T18:00:00.000000001+08:00
expect_matches 0 --newer-than "$boundary"
expect_matches 3 --newer-than "$boundary" --older-than "$boundary"
"$BUILDER_BIN" purge --older-than "$boundary"
[[ "$(read_index)" == "$before" ]] || { echo "清理错误地删除了截止时刻的条目" >&2; exit 1; }

# 4. Test Dry-Run Purge for lib1 with Cascade Dependents
echo ">>> Testing Purge in Dry-Run mode for *lib1*..."
"$BUILDER_BIN" purge --patterns "*lib1*" --cascade dependents --dry-run
preview=$(read_index)
[[ "$before" == "$preview" ]] || { echo "预览意外改写了生产索引" >&2; exit 1; }

# 5. Test Actual Purge for lib1 with Cascade Dependents
echo ">>> Executing actual Purge for *lib1* with cascade dependents..."
"$BUILDER_BIN" purge --patterns "*lib1*" --cascade dependents
after=$(read_index)
[[ "$before" != "$after" ]] || { echo "按条件清理未更新生产索引" >&2; exit 1; }

# 本地服务只模拟 OCI 接口，整包删除由 GitHub Packages 的模拟测试覆盖。
"$BUILDER_BIN" purge --all --dry-run
preview=$(read_index)
[[ "$after" == "$preview" ]] || { echo "整包预览意外改写了生产索引" >&2; exit 1; }

echo "=== NixCache Purge & Invalidation Integration Test PASSED Successfully! ==="
