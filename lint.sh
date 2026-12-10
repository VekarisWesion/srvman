#!/bin/sh
# 在本仓库跑 rustfmt 与 clippy。
#
#   ./lint.sh           检查，发现问题时以 1 退出
#   ./lint.sh --write   用 rustfmt 格式化；clippy 只检查、不改代码
#   ./lint.sh --ready   先格式化，再对同一范围检查
#
# 环境变量（括号内为默认值）：
#
#   CARGO_HOME  Rust 安装根目录（~/.cargo），其 bin 会被加进 PATH
#   CARGO       可执行文件（PATH 中的 cargo）
#
set -eu

MODE=check
case "${1:-}" in
  "") ;;
  --write) MODE=write ;;
  --ready) MODE=ready ;;
  -h | --help)
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    printf '未知参数：%s（用 --help 查看用法）\n' "$1" >&2
    exit 2
    ;;
esac

ROOT=$(cd -P -- "$(dirname -- "$0")" && pwd)
CARGO_HOME=${CARGO_HOME:-"$HOME/.cargo"}
PATH=$CARGO_HOME/bin:$PATH
CARGO=${CARGO:-$(command -v cargo || true)}

if [ -z "$CARGO" ] || [ ! -x "$CARGO" ]; then
  printf '找不到 cargo：确认 Rust 已安装，或设置 CARGO=/path/to/cargo\n' >&2
  exit 2
fi

cd "$ROOT"

# rustfmt：检查用 --check，--write/--ready 时直接格式化。
printf '\n==> rustfmt\n'
if [ "$MODE" = check ]; then
  if ! "$CARGO" fmt --check; then
    printf '\n!! rustfmt 格式不符，用 ./lint.sh --write 修复\n'
    exit 1
  fi
else
  "$CARGO" fmt
fi

# clippy：警告视为失败，避免"能过就行"慢慢堆成技术债。
printf '\n==> clippy\n'
"$CARGO" clippy --all-targets -- -D warnings
