import { describe, expect, it } from "vitest";
import {
  apkProgressPercent,
  apkProgressText,
  assetFor,
  assetLabel,
  formatUpdateNotes,
  hasInstaller,
  isApkPermissionDenied,
  isApkSignatureError,
  isNewer,
} from "./update";

describe("isNewer", () => {
  it.each([
    ["0.2.0", "0.1.0", true],
    ["1.2.10", "1.2.9", true],
    ["1.0.0", "1.0.0", false],
    ["0.9.9", "1.0.0", false],
    ["1.1", "1.0.5", true],
    ["1.0.0", "1.0", false],
  ])("isNewer(%s, %s) = %s", (a, b, want) => {
    expect(isNewer(a, b)).toBe(want);
  });
});

describe("安装包挑选", () => {
  const names = [
    "Chat_0.2.0_amd64.AppImage",
    "Chat_0.2.0_amd64.AppImage.sig",
    "Chat_0.2.0_amd64.deb",
    "Chat_0.2.0_arm64.apk",
    "Chat_0.2.0_x64-setup.exe",
    "Chat_0.2.0_x64-setup.exe.sig",
    "Chat_0.2.0_universal.dmg",
  ];
  it.each([
    ["Windows", "Chat_0.2.0_x64-setup.exe"],
    ["Android", "Chat_0.2.0_arm64.apk"],
    ["Linux", "Chat_0.2.0_amd64.AppImage"],
    ["macOS", "Chat_0.2.0_universal.dmg"],
    ["iOS", undefined],
  ])("%s → %s", (os, want) => {
    expect(assetFor(os, names)).toBe(want);
  });
  it("签名文件不列给人下载", () => {
    expect(names.map(assetLabel).filter(Boolean)).toEqual([
      "Linux（AppImage）",
      "Linux（deb）",
      "Android",
      "Windows",
      "macOS",
    ]);
  });
});

describe("hasInstaller", () => {
  it("本平台包传完（桌面带 .sig）才算有", () => {
    const linuxOnly = ["Chat_0.2.1_amd64.AppImage", "Chat_0.2.1_amd64.AppImage.sig"];
    expect(hasInstaller("Linux", linuxOnly)).toBe(true);
    expect(hasInstaller("Windows", linuxOnly)).toBe(false);
    expect(hasInstaller("Windows", ["Chat_0.2.1_x64-setup.exe"])).toBe(false);
    expect(hasInstaller("Android", ["Chat_0.2.1.apk"])).toBe(true);
    expect(hasInstaller("macOS", ["Chat_0.2.1_universal.dmg"])).toBe(false);
  });
});

describe("isApkPermissionDenied", () => {
  it.each([
    ["PERMISSION_DENIED:未允许安装未知来源应用", true],
    [new Error("PERMISSION_DENIED:x"), true],
    ["下载失败（HTTP 500）", false],
    ["INSTALL_FAILED:系统没有可用的安装器", false],
    [new Error("网络错误"), false],
    [null, false],
    [undefined, false],
  ])("%j → %s", (e, want) => {
    expect(isApkPermissionDenied(e)).toBe(want);
  });
});

// Signature Mismatch（系统错误 -7 = INSTALL_FAILED_UPDATE_INCOMPATIBLE）→ 卸载一次文案
describe("isApkSignatureError", () => {
  it.each([
    ["INSTALL_FAILED_UPDATE_INCOMPATIBLE", true],
    ["INSTALL_FAILED: signatures do not match the previously installed version", true],
    ["adb install 失败：Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: -7]", true],
    [new Error("签名不一致"), true],
    ["INSTALL_FAILED:系统没有可用的安装器", false],
    ["PERMISSION_DENIED:未允许安装未知来源应用", false],
    ["安装失败：安装包不存在", false],
    ["下载失败（HTTP 500）", false],
    ["design error in config", false],
    ["assigned to device slot", false],
    ["version 1.2.3-7 is old", false], // 版本号里的 -7 不算
    ["下载失败（HTTP -70）", false],
    [null, false],
    [undefined, false],
  ])("%j → %s", (e, want) => {
    expect(isApkSignatureError(e)).toBe(want);
  });
});

const MB = 1024 * 1024;

describe("apkProgressPercent", () => {
  it.each([
    [5 * MB, 20 * MB, 25],
    [0, 20 * MB, 0],
    [30 * MB, 20 * MB, 100], // 封顶
    [5 * MB, -1, null], // 服务器没给长度
    [5 * MB, 0, null],
  ])("(%d, %d) → %s", (received, total, want) => {
    expect(apkProgressPercent(received, total)).toBe(want);
  });
});

describe("apkProgressText", () => {
  it("已知总长度 → 百分比 + 已收/总量", () => {
    expect(apkProgressText(5 * MB, 20 * MB)).toBe("已下载 5.0 / 20.0 MB（25%）");
  });
  it("未知总长度 → 只报已收", () => {
    expect(apkProgressText(3 * MB, -1)).toBe("已下载 3.0 MB");
    expect(apkProgressText(0, -1)).toBe("已下载 0.0 MB");
  });
});

describe("formatUpdateNotes", () => {
  it("剥离 release/版本号前缀，并将长条目折叠到 detail", () => {
    const raw = [
      "release: v0.14.1 - 直连模型列表自动获取、本地 CLI 真实思考档位探测与热会话思考缓存修复",
      "",
      "- 直连模型 API（builtin_api）：支持 OpenAI 兼容 GET /models 自动获取模型列表（本机直连与远端 Owner RPC），支持 reasoning_effort 配置与下发。",
      "- 本地 CLI（ACP CLI / Pi RPC）：自动探测并持久化各模型真实思考档位，在主管设置、模型档位、Agent 管理与直连工作台按所选模型动态联动显示。",
      "- 本地 CLI 热会话（WarmAcpSession）：修复切换思考档位后缓存未更新导致切回原档位被跳过的问题。",
    ].join("\n");
    const res = formatUpdateNotes(raw, "0.14.1");
    expect(res).toEqual({
      summary: ["直连模型列表自动获取、本地 CLI 真实思考档位探测与热会话思考缓存修复"],
      detail: expect.stringContaining("- 直连模型 API（builtin_api）"),
    });
  });

  it("剥离 conventional commit 前缀与末尾版本号/PR 号", () => {
    const raw = "fix(supervisor): 修复主管唤醒无回复问题 (v0.11.1)\n\n根因与修复：\n- 补齐 schema 字段";
    expect(formatUpdateNotes(raw, "0.11.1")).toEqual({
      summary: ["修复主管唤醒无回复问题"],
      detail: "根因与修复：\n- 补齐 schema 字段",
    });
  });

  it("优先只提取 ## 更新说明 小节，忽略工程/测试细节", () => {
    const raw = [
      "feat(chat): 优化消息操作栏 (#68)",
      "",
      "## 更新说明",
      "- 优化消息悬浮操作栏样式，修复短消息文字换行",
      "- 精简应用更新说明展示",
      "",
      "## 验证范围",
      "- vitest 全量通过",
    ].join("\n");
    expect(formatUpdateNotes(raw, "0.14.2")).toEqual({
      summary: ["优化消息悬浮操作栏样式，修复短消息文字换行", "精简应用更新说明展示"],
      detail: "",
    });
  });

  it("短条目直接展示，不生成多余详情折叠", () => {
    const raw = "v0.14.2\n本次更新：\n- 优化消息操作栏\n- 修复断线重连提示";
    expect(formatUpdateNotes(raw, "0.14.2")).toEqual({
      summary: ["优化消息操作栏", "修复断线重连提示"],
      detail: "",
    });
  });

  it("超过 3 条的纯列表保留前两条摘要并折叠完整列表", () => {
    const raw = ["- 优化 1", "- 优化 2", "- 优化 3", "- 优化 4"].join("\n");
    expect(formatUpdateNotes(raw, "0.14.2")).toEqual({
      summary: ["优化 1", "优化 2"],
      detail: raw,
    });
  });

  it("仅含版本号或空白时返回 null", () => {
    expect(formatUpdateNotes("", "0.14.1")).toBeNull();
    expect(formatUpdateNotes("v0.14.1\n", "0.14.1")).toBeNull();
    expect(formatUpdateNotes("Release v0.14.1", "0.14.1")).toBeNull();
  });
});
