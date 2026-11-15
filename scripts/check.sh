#!/usr/bin/env bash
# 构建机自检入口（agent-task-open-issues §2.3 / §5）。
# 用法：在仓库根目录执行 `bash scripts/check.sh`
# 注意：先执行 `bt-debugd stop`（Windows 下运行中的 exe 会被锁定，cargo 无法替换）。
# 退出码：0 = 全部通过（或固件测试按规则跳过），非 0 = 有失败项。
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT" || exit 2

# cargo 不在 PATH 时补上用户级安装路径（本机环境）。
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

fail=0
step() { printf '\n=== %s ===\n' "$1"; }
ok()   { printf '[PASS] %s\n' "$1"; }
bad()  { printf '[FAIL] %s\n' "$1"; fail=1; }

step "cargo build --workspace"
if cargo build --workspace --manifest-path backend/Cargo.toml; then ok "cargo build"; else bad "cargo build"; fi

step "cargo test --workspace"
if cargo test --workspace --manifest-path backend/Cargo.toml; then ok "cargo test"; else bad "cargo test"; fi

step "pnpm build (frontend)"
if [ -d frontend/node_modules ]; then
  if (cd frontend && pnpm build); then ok "pnpm build"; else bad "pnpm build"; fi
else
  echo "[SKIP] frontend/node_modules 不存在；先执行 (cd frontend && pnpm install)"
  bad "pnpm build 未执行"
fi

step "firmware C tests"
if [ -d firmware ]; then
  if make -C firmware test; then ok "firmware test"; else bad "firmware test"; fi
else
  echo "[SKIP] firmware/ 不在仓库中：金样帧由 firmware/src/btdbg.c 生成，本仓库以"
  echo "       backend/bin/bt-debugd/tests/interop_golden.rs 的固化字节为准（禁止手改期望值）。"
  echo "       模拟固件只有 Rust 引擎，任务文档要求的 sim --engine c 无法实现。"
fi

printf '\n=== 结果 ===\n'
if [ "$fail" -eq 0 ]; then
  echo "全部通过"
else
  echo "存在失败项"
fi
exit "$fail"
