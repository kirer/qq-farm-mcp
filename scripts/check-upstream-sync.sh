#!/usr/bin/env bash
# 一键检查上游 Node (main / core/) 相对 Rust (agent / rust/) 的未同步差异。
# 用法：在仓库根目录执行 `bash rust/scripts/check-upstream-sync.sh [base_ref] [target_ref]`
#   - 默认 base_ref 从 rust/AGENTS.md 的 `last_synced_main:` 字段自动读取
#   - 默认 target_ref 为 `main`

set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
cd "$REPO_ROOT"

AGENTS_FILE="rust/AGENTS.md"
BASE_REF="${1:-}"
TARGET_REF="${2:-main}"

if [[ -z "$BASE_REF" ]]; then
  BASE_REF="$(sed -n 's/^.*last_synced_main:[[:space:]]*`\([0-9a-fA-F]\{7,40\}\)`.*/\1/p' "$AGENTS_FILE" | head -n 1)"
fi

if [[ -z "$BASE_REF" ]]; then
  echo "[错误] 无法从 $AGENTS_FILE 读取 last_synced_main，请手动传入基准提交号。" >&2
  exit 1
fi

echo "========================================"
echo "上游同步巡检: ${BASE_REF:0:12} .. ${TARGET_REF}"
echo "========================================"

echo
echo "## 1. 上游新增提交 (${BASE_REF:0:7}..${TARGET_REF})"
COMMITS="$(git log --oneline "${BASE_REF}..${TARGET_REF}" || true)"
if [[ -z "$COMMITS" ]]; then
  echo "  (无新增提交，已是最新)"
else
  printf '%s\n' "$COMMITS" | sed 's/^/  /'
fi

echo
echo "## 2. 上游 core/ 变更文件清单"
CORE_CHANGES="$(git diff --name-status "${BASE_REF}..${TARGET_REF}" -- core/ || true)"
if [[ -z "$CORE_CHANGES" ]]; then
  echo "  (core/ 无变更)"
else
  printf '%s\n' "$CORE_CHANGES" | sed 's/^/  /'
fi

echo
echo "## 3. P0 检查：客户端版本号 (Node vs Rust)"
NODE_VER="$(sed -n 's/.*"version":[[:space:]]*"\([^"]*\)".*/\1/p' core/src/gameConfig/GameClientReference.json 2>/dev/null | head -n 1 || true)"
if [[ -z "$NODE_VER" ]]; then
  NODE_VER="$(sed -n "s/.*VERIFIED_CLIENT_VERSION[[:space:]]*=[[:space:]]*['\"]\([^'\"]*\)['\"].*/\1/p" core/src/runtime/client-runtime-version.js | head -n 1 || true)"
fi
RUST_VER="$(sed -n 's/.*DEFAULT_CLIENT_VERSION.*"\([^"]*\)".*/\1/p' rust/crates/gateway/src/lib.rs | head -n 1 || true)"
echo "  Node : ${NODE_VER:-<未找到>}"
echo "  Rust : ${RUST_VER:-<未找到>}"
if [[ -n "$NODE_VER" && "$NODE_VER" == "$RUST_VER" ]]; then
  echo "  状态 : 一致 ✓"
else
  echo "  状态 : 不一致！请同步 rust/crates/gateway/src/lib.rs"
fi

echo
echo "## 4. P0 检查：TSDK WASM SHA-256 双端比对 (QQ + WeChat)"
NODE_QQ_SHA="$(awk '/qq:/,/}/' core/src/utils/tsdk-runtime.js | sed -n "s/.*sha256:[[:space:]]*['\"]\([0-9a-fA-F]*\)['\"].*/\1/p" | head -n 1 || true)"
NODE_WX_SHA="$(awk '/wx:/,/}/' core/src/utils/tsdk-runtime.js | sed -n "s/.*sha256:[[:space:]]*['\"]\([0-9a-fA-F]*\)['\"].*/\1/p" | head -n 1 || true)"
RUST_QQ_WASM_SHA="$(shasum -a 256 rust/crates/tsdk/assets/tsdk.wasm | awk '{print $1}')"
RUST_WX_WASM_SHA="$(shasum -a 256 rust/crates/tsdk/assets/tsdk-wx.wasm 2>/dev/null | awk '{print $1}' || true)"
RUST_QQ_CONST_SHA="$(awk '/pub const OFFICIAL_SHA256/{getline; gsub(/[^0-9a-fA-F]/, ""); print; exit}' rust/crates/tsdk/src/lib.rs)"
RUST_WX_CONST_SHA="$(awk '/pub const WX_OFFICIAL_SHA256/{getline; gsub(/[^0-9a-fA-F]/, ""); print; exit}' rust/crates/tsdk/src/lib.rs)"
echo "  [QQ] Node  : ${NODE_QQ_SHA:-<未找到>}"
echo "  [QQ] WASM  : $RUST_QQ_WASM_SHA"
echo "  [QQ] Const : $RUST_QQ_CONST_SHA"
if [[ -n "$NODE_QQ_SHA" && "$NODE_QQ_SHA" == "$RUST_QQ_WASM_SHA" && "$RUST_QQ_WASM_SHA" == "$RUST_QQ_CONST_SHA" ]]; then
  echo "  [QQ] 状态  : 三方一致 ✓"
else
  echo "  [QQ] 状态  : 不一致！请核对 core/src/utils/tsdk-runtime.js 并更新 rust/crates/tsdk/"
fi
echo "  [WX] Node  : ${NODE_WX_SHA:-<未找到>}"
echo "  [WX] WASM  : ${RUST_WX_WASM_SHA:-<未找到>}"
echo "  [WX] Const : ${RUST_WX_CONST_SHA:-<未找到>}"
if [[ -n "$NODE_WX_SHA" && "$NODE_WX_SHA" == "$RUST_WX_WASM_SHA" && "$RUST_WX_WASM_SHA" == "$RUST_WX_CONST_SHA" ]]; then
  echo "  [WX] 状态  : 三方一致 ✓"
else
  echo "  [WX] 状态  : 不一致！请核对 core/src/utils/tsdk-wx.wasm 并更新 rust/crates/tsdk/"
fi

echo
echo "## 5. P1 检查：Protobuf 定义差异 (core/src/proto vs rust/crates/proto/proto)"
PROTO_DIFF="$(diff -rq core/src/proto rust/crates/proto/proto | grep -v 'Only in rust/crates/proto/proto: ranchpb.proto' || true)"
if [[ -z "$PROTO_DIFF" ]]; then
  echo "  状态 : 全部一致 ✓（已忽略 Rust 专有的 ranchpb.proto）"
else
  printf '%s\n' "$PROTO_DIFF" | sed 's/^/  /'
  echo "  提示 : milk-tea.proto 与 userpb.proto 在 Rust 侧为了通过 protoc 编译保留了显式 import，属已知差异；仅在 core/src/proto 有新增变更时合并内容。"
fi

echo
echo "## 6. P1/P2 重点文件变动提醒"
for path in \
  core/src/utils/tsdk-runtime.js \
  core/src/services/ranch-codec.js \
  core/src/services/ace-service.js \
  core/src/utils/network.js \
  core/src/utils/qrlogin.js \
  core/src/services/mall.js \
  core/src/services/share.js \
  core/src/services/friend-operation-limits.js \
  core/src/services/ranch-model.js
do
  if git diff --quiet "${BASE_REF}..${TARGET_REF}" -- "$path" 2>/dev/null; then
    :
  else
    echo "  [有变更] $path"
  fi
done
echo "  (未列出的重点文件均无变动)"
