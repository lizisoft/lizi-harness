#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
APP_PATH=""

if [[ -d "/Applications/Lizi Studio.app" ]]; then
  APP_PATH="/Applications/Lizi Studio.app"
elif [[ -d "$SCRIPT_DIR/Lizi Studio.app" ]]; then
  APP_PATH="$SCRIPT_DIR/Lizi Studio.app"
  echo "提示：尚未将 Lizi Studio.app 拖入「应用程序」文件夹。"
  echo "本次将直接尝试运行当前位置的应用；建议之后把它拖入「Applications」方便日常使用。"
else
  echo "未找到「Lizi Studio.app」。"
  echo "请先将「Lizi Studio.app」拖入「Applications（应用程序）」文件夹，再重新双击本脚本。"
  exit 1
fi

echo "正在移除 macOS 隔离标记：$APP_PATH"
xattr -dr com.apple.quarantine "$APP_PATH" || true

echo "正在启动栗子工作台..."
open "$APP_PATH"
echo "已启动。请在屏幕顶部菜单栏右侧查找「栗子」图标。"
