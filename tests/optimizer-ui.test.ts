// 省 token 控制台的前端契约
// 重点不是像素，而是：入口存在、计划可预览、桌面端能走 Tauri 命令、
// 不再保留第二套 RTK 安装开关。

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const dash = readFileSync(resolve(ROOT, 'web/dashboard.html'), 'utf8');
const rust = readFileSync(resolve(ROOT, 'menubar/src-tauri/src/main.rs'), 'utf8');

test('看板有省 token 控制台、计划弹窗和回滚入口', () => {
  assert.match(dash, /data-od-id="optimizer"/);
  assert.match(dash, /id="optPlanModal"/);
  assert.match(dash, /id="optRollbackBtn"/);
  assert.match(dash, /id="optHosts"/);
  assert.match(dash, /function renderOptimizer\(/);
  assert.match(dash, /function pollOptJob\(/);
});

test('桌面端省 token 走 Tauri optimizer_cmd，而不是在 Rust 里复制安装逻辑', () => {
  assert.match(dash, /optimizer_cmd/);
  assert.match(rust, /async fn optimizer_cmd\(/);
  assert.match(rust, /optimizer_cmd\s*\n\s*\]\)/);
  assert.match(rust, /"optimize"\.into\(\),\s*action\.into\(\),\s*"--json"\.into\(\)/);
});

test('设置弹窗不再提供第二套 RTK 安装开关', () => {
  assert.ok(!dash.includes('id="mInstallRtk"'), '旧 RTK 勾选应迁移到省 token 控制台');
  assert.match(dash, /mOpenOptimizer/);
  assert.match(dash, /installRtk/); // 仅允许作为兼容字段出现在保存 payload 清理逻辑里
  assert.ok(
    !/settings\.autoCompact\.installRtk\s*=/.test(dash),
    '设置面板不能再写 installRtk',
  );
});
