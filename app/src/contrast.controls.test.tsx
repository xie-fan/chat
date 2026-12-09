// @vitest-environment happy-dom
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { flushSync } from "react-dom";
import { createRoot, type Root } from "react-dom/client";
import type { ReactNode } from "react";
import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { setState } from "./store";
import type { ConversationView, MessageView } from "./types";
import PollCard from "./ui/chat/PollCard";
import SupervisorStepBar from "./ui/supervisor/SupervisorStepBar";

import chatStyles from "./ui/chat/ChatView.module.css";
import chatCss from "./ui/chat/ChatView.module.css?inline";
import convStyles from "./ui/chat/ConvList.module.css";
import convCss from "./ui/chat/ConvList.module.css?inline";
import workspaceStyles from "./ui/acp/AcpWorkspaceView.module.css";
import workspaceCss from "./ui/acp/AcpWorkspaceView.module.css?inline";
import supervisorStyles from "./ui/supervisor/supervisor.module.css";
import supervisorCss from "./ui/supervisor/supervisor.module.css?inline";
import settingsStyles from "./ui/me/MePanel.module.css";
import settingsCss from "./ui/me/MePanel.module.css?inline";

const STYLES_CSS = [
  readFileSync(resolve(process.cwd(), "src/styles/critical.css"), "utf8"),
  readFileSync(resolve(process.cwd(), "src/styles/global.css"), "utf8"),
  chatCss, convCss, workspaceCss, supervisorCss, settingsCss,
].join("\n");

type StyleMap = Record<string, string>;
let fixtureModules: StyleMap[] = [];

function scopedClass(name: string) {
  const owner = fixtureModules.find((module) => Object.prototype.hasOwnProperty.call(module, name));
  return owner?.[name] ?? name;
}
function scopedSelector(selector: string) {
  return selector.replace(/\.([\w-]+)/g, (_, name: string) => `.${scopedClass(name)}`);
}
function setFixtureHtml(modules: StyleMap[], html: string) {
  fixtureModules = modules;
  document.body.innerHTML = html.replace(/class="([^"]*)"/g, (_, tokens: string) =>
    `class="${tokens.split(/\s+/).map(scopedClass).join(" ")}"`,
  );
}
function query<T extends Element = HTMLElement>(parent: ParentNode, selector: string) {
  return parent.querySelector<T>(scopedSelector(selector));
}
function queryAll<T extends Element = HTMLElement>(parent: ParentNode, selector: string) {
  return parent.querySelectorAll<T>(scopedSelector(selector));
}

const WCAG_AA_NORMAL = 4.5;
const WCAG_AA_NON_TEXT = 3.0;

type ThemeMode = "light" | "dark";
type AccentMode = "indigo" | "emerald" | "ocean";

interface RGBA {
  r: number;
  g: number;
  b: number;
  a: number;
}

function parseColor(input: string): RGBA {
  const s = input.trim();
  if (s === "" || s === "transparent") {
    return { r: 0, g: 0, b: 0, a: 0 };
  }
  const hex = s.match(/^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/);
  if (hex) {
    const digits = hex[1];
    if (digits.length === 3) {
      return {
        r: parseInt(digits[0] + digits[0], 16),
        g: parseInt(digits[1] + digits[1], 16),
        b: parseInt(digits[2] + digits[2], 16),
        a: 1,
      };
    }
    return {
      r: parseInt(digits.slice(0, 2), 16),
      g: parseInt(digits.slice(2, 4), 16),
      b: parseInt(digits.slice(4, 6), 16),
      a: 1,
    };
  }

  const rgba = s.match(
    /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)$/,
  );
  if (rgba) {
    return {
      r: Number(rgba[1]),
      g: Number(rgba[2]),
      b: Number(rgba[3]),
      a: rgba[4] !== undefined ? Number(rgba[4]) : 1,
    };
  }

  throw new Error(`Unsupported computed color: "${input}"`);
}

function compositeOver(overlay: RGBA, base: RGBA): RGBA {
  const a = overlay.a;
  return {
    r: overlay.r * a + base.r * (1 - a),
    g: overlay.g * a + base.g * (1 - a),
    b: overlay.b * a + base.b * (1 - a),
    a: 1,
  };
}

function relativeLuminance(c: RGBA): number {
  const channel = (v: number) => {
    const s = v / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
}

function contrastRatio(fg: RGBA, bg: RGBA): number {
  const effectiveFg = fg.a < 1 ? compositeOver(fg, bg) : fg;
  const l1 = relativeLuminance(effectiveFg);
  const l2 = relativeLuminance(bg);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

function resolveCssValue(raw: string): string {
  const trimmed = raw.trim();
  const varMatch = trimmed.match(/^var\(\s*(--[a-zA-Z0-9-]+)(?:\s*,\s*([^)]+))?\s*\)$/);
  if (!varMatch) return trimmed;
  const rootStyle = getComputedStyle(document.documentElement);
  const next = rootStyle.getPropertyValue(varMatch[1]).trim();
  if (next) return resolveCssValue(next);
  if (varMatch[2]) return resolveCssValue(varMatch[2]);
  throw new Error(`Unresolved CSS variable: ${trimmed}`);
}

function computedColor(
  el: Element,
  prop: "color" | "backgroundColor" | "borderColor" | "outlineColor",
): RGBA {
  const raw = getComputedStyle(el)[prop];
  return parseColor(resolveCssValue(raw));
}

function computedOpacity(el: Element): number {
  const raw = getComputedStyle(el).opacity;
  if (!raw) return 1;
  const n = Number(raw);
  return Number.isFinite(n) ? n : 1;
}

function applyOpacityOver(color: RGBA, base: RGBA, opacity: number): RGBA {
  const effectiveAlpha = color.a * opacity;
  if (effectiveAlpha >= 1) return { ...color, a: 1 };
  return compositeOver({ ...color, a: effectiveAlpha }, base);
}

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function extractRuleDeclarations(selector: string): Record<string, string> {
  const re = new RegExp(`(?:^|[},\\s])${escapeRegExp(scopedSelector(selector))}\\s*(?:,[^{]*)?\\{([^}]*)\\}`, "gm");
  const decls: Record<string, string> = {};
  let match: RegExpExecArray | null;
  while ((match = re.exec(STYLES_CSS)) !== null) {
    for (const part of match[1].split(";")) {
      const idx = part.indexOf(":");
      if (idx === -1) continue;
      const key = part.slice(0, idx).trim().toLowerCase();
      const val = part.slice(idx + 1).trim();
      if (key && val) decls[key] = val;
    }
  }
  return decls;
}

function parseOutlineColor(outlineShorthand: string): RGBA {
  const varMatch = outlineShorthand.match(/var\([^)]+\)/);
  if (varMatch) return parseColor(resolveCssValue(varMatch[0]));
  const colorMatch = outlineShorthand.match(/#[0-9a-fA-F]{3,6}|rgba?\([^)]+\)/);
  if (colorMatch) return parseColor(colorMatch[0]);
  throw new Error(`Could not extract outline color from: "${outlineShorthand}"`);
}

function setTheme(theme: ThemeMode, accent: AccentMode) {
  document.documentElement.setAttribute("data-theme", theme);
  document.documentElement.setAttribute("data-accent", accent);
}

const CONV: ConversationView = {
  id: "c1",
  kind: "group",
  name: "Test Group",
  owner_id: "u-me",
  peer: null,
  member_count: 2,
  last_seq: 1,
  unread_count: 0,
  has_mention: false,
  last_message: null,
  created_at: "2026-01-01T00:00:00Z",
};

function makePollMessage(overrides: Partial<NonNullable<MessageView["poll"]>> = {}): MessageView {
  return {
    id: "m1",
    conversation_id: "c1",
    seq: 1,
    sender_id: "u-me",
    sender_name: "Me",
    sender_username: "me",
    kind: "poll",
    content: "Lunch?",
    attachment: null,
    mentions: [],
    created_at: "2026-01-01T00:00:00Z",
    poll: {
      question: "Lunch?",
      allow_multiple: false,
      anonymous: false,
      closed_at: null,
      expired: false,
      expires_at: null,
      version: 0,
      total_voters: 1,
      my_option_ids: ["o1"],
      options: [
        { id: "o1", index: 0, label: "Ramen", count: 1, voters: ["u-me"] },
        { id: "o2", index: 1, label: "Sushi", count: 0, voters: [] },
      ],
      ...overrides,
    },
  };
}

beforeAll(() => {
  const style = document.createElement("style");
  style.textContent = STYLES_CSS;
  document.head.appendChild(style);
  setState((st) => ({
    ...st,
    me: {
      id: "u-me",
      username: "me",
      display_name: "Me",
      role: "user",
      avatar_version: 0,
      has_avatar: false,
      last_seen_at: null,
    },
  }));
});

const controlRoots: Root[] = [];

function renderControl(parent: Element, control: ReactNode) {
  const root = createRoot(parent);
  controlRoots.push(root);
  flushSync(() => root.render(control));
}

function unmountControls() {
  for (const root of controlRoots.splice(0)) root.unmount();
}

function renderExpandedStepBar(isError: boolean): { canvas: Element; bar: Element } {
  fixtureModules = [supervisorStyles, chatStyles];
  const canvas = document.createElement("div");
  canvas.className = scopedClass("msg-scroll");
  document.body.appendChild(canvas);
  renderControl(canvas,
    <SupervisorStepBar
      supervisorName="机器主管"
      activity={{
        conversation_id: "contrast-fixture",
        run_id: "contrast-run",
        phase: isError ? "error" : "thinking",
        label: isError ? "执行失败" : "正在思考",
        detail: isError ? "上游模型请求超时" : "正在检索工作区文件",
        thinking_actual: isError ? null : "high",
        is_error: isError,
        ts: Date.now(),
      }}
      onCancel={isError ? undefined : () => {}}
      onDismissError={isError ? () => {} : undefined}
    />,
  );
  const bar = query(canvas, ".sup-step-bar")!;
  flushSync(() => query<HTMLButtonElement>(bar, ".sup-step-trigger")!.click());
  expect(bar.classList.contains(scopedClass("is-expanded"))).toBe(true);
  return { canvas, bar };
}

afterEach(() => {
  unmountControls();
  document.body.innerHTML = "";
  fixtureModules = [];
});

const COMBINATIONS: Array<[ThemeMode, AccentMode]> = [
  ["light", "indigo"],
  ["light", "emerald"],
  ["light", "ocean"],
  ["dark", "indigo"],
  ["dark", "emerald"],
  ["dark", "ocean"],
];

describe("Rendered control WCAG 2.2 contrast (happy-dom + Vite-compiled scoped CSS)", () => {
  describe.each(COMBINATIONS)("theme=%s accent=%s", (theme, accent) => {
    it("meets >= 4.5:1 for rendered PollCard withdraw/close buttons and status text inside outgoing and incoming bubbles", () => {
      setTheme(theme, accent);

      for (const mine of [true, false]) {
        unmountControls();
        setFixtureHtml([chatStyles], `
          <div class="msg-row${mine ? " mine" : ""}">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble" data-testid="active-bubble"></div>
              </div>
            </div>
          </div>
          <div class="msg-row${mine ? " mine" : ""}">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble" data-testid="closed-bubble"></div>
              </div>
            </div>
          </div>
        `);

        const activeBubble = query(document, '[data-testid="active-bubble"]')!;
        const closedBubble = query(document, '[data-testid="closed-bubble"]')!;
        // PollCard's close permission comes from the live store. Static SSR
        // reads Zustand's initial snapshot, where the signed-in member is absent.
        for (const [bubble, closed] of [[activeBubble, false], [closedBubble, true]] as const) {
          renderControl(
            bubble,
            <PollCard
              m={{
                ...makePollMessage(closed ? { closed_at: "2026-01-02T00:00:00Z" } : {}),
                sender_id: mine ? "u-me" : "u-other",
              }}
              conv={CONV}
              members={[]}
              busy={false}
              setBusy={() => {}}
              onErr={() => {}}
            />,
          );
        }
        const activeBubbleBg = computedColor(activeBubble, "backgroundColor");

        const actButtons = [...queryAll(activeBubble, "button.poll-act")];
        expect(actButtons.map((b) => b.textContent?.trim())).toEqual(["撤票", "关闭投票"]);
        for (const btn of actButtons) {
          const ratio = contrastRatio(computedColor(btn, "color"), activeBubbleBg);
          expect(
            ratio,
            `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-act "${btn.textContent}"`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
        }

        const meta = query(activeBubble, ".poll-meta")!;
        expect(
          contrastRatio(computedColor(meta, "color"), activeBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-meta`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const foot = query(activeBubble, ".poll-foot")!;
        expect(
          contrastRatio(computedColor(foot, "color"), activeBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-foot`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const closedBubbleBg = computedColor(closedBubble, "backgroundColor");
        const closedBadge = query(closedBubble, ".poll-foot .muted")!;
        expect(closedBadge.textContent?.trim()).toBe("已关闭");
        expect(
          contrastRatio(computedColor(closedBadge, "color"), closedBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-foot .muted (已关闭)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for rendered outgoing and incoming meeting cards, outgoing bubble metadata, mentions, links, and muted unread badge", () => {
      setTheme(theme, accent);

      setFixtureHtml([chatStyles, convStyles], `
        <div class="msg-row mine">
          <div class="msg-body">
            <div class="bubble-wrap">
              <div class="bubble" data-testid="mine-bubble">
                <div class="fwd-from">转发自 Alice</div>
                <span class="mt">@bob</span>
                <a class="rt-link" href="https://example.com">link</a>
                <span class="edited-mark">（已编辑）</span>
                <div class="meeting-card">
                  <div class="meeting-card-title">视频会议</div>
                  <div class="meeting-card-link">https://meet.example.com/abc</div>
                </div>
              </div>
            </div>
          </div>
        </div>
        <div class="msg-row">
          <div class="msg-body">
            <div class="bubble-wrap">
              <div class="bubble" data-testid="incoming-bubble">
                <div class="meeting-card">
                  <div class="meeting-card-title">视频会议</div>
                  <div class="meeting-card-link">https://meet.example.com/abc</div>
                </div>
              </div>
            </div>
          </div>
        </div>
        <span class="unread muted">3</span>
      `);

      const bubble = query(document, '[data-testid="mine-bubble"]')!;
      const bubbleBg = computedColor(bubble, "backgroundColor");

      for (const sel of [".fwd-from", ".edited-mark", ".rt-link"]) {
        const el = query(bubble, sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), bubbleBg),
          `${theme}/${accent}: .msg-row.mine ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const meetingCard = query(bubble, ".meeting-card")!;
      const meetingCardBg = compositeOver(computedColor(meetingCard, "backgroundColor"), bubbleBg);
      for (const sel of [".meeting-card-title", ".meeting-card-link"]) {
        const el = query(meetingCard, sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), meetingCardBg),
          `${theme}/${accent}: .msg-row.mine .meeting-card ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const incomingBubble = query(document, '[data-testid="incoming-bubble"]')!;
      const incomingBubbleBg = computedColor(incomingBubble, "backgroundColor");
      const incomingMeetingCard = query(incomingBubble, ".meeting-card")!;
      const incomingMeetingCardBg = compositeOver(
        computedColor(incomingMeetingCard, "backgroundColor"),
        incomingBubbleBg,
      );
      for (const sel of [".meeting-card-title", ".meeting-card-link"]) {
        const el = query(incomingMeetingCard, sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), incomingMeetingCardBg),
          `${theme}/${accent}: incoming .meeting-card ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const mention = query(bubble, ".mt")!;
      const mentionBg = compositeOver(computedColor(mention, "backgroundColor"), bubbleBg);
      expect(
        contrastRatio(computedColor(mention, "color"), mentionBg),
        `${theme}/${accent}: .msg-row.mine .mt`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      const unreadMuted = query(document, ".unread.muted")!;
      expect(
        contrastRatio(
          computedColor(unreadMuted, "color"),
          computedColor(unreadMuted, "backgroundColor"),
        ),
        `${theme}/${accent}: .unread.muted`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for focused regular input, textarea, auth input, and search input borders", () => {
      setTheme(theme, accent);

      setFixtureHtml([], `
        <div class="panel" style="background: var(--bg-panel)">
          <input type="text" data-testid="plain-input" />
          <textarea data-testid="plain-textarea"></textarea>
          <div class="auth-field"><input type="text" data-testid="auth-input" /></div>
          <div class="conv-search-bar"><input class="search" type="text" data-testid="search-input" /></div>
        </div>
      `);

      const panelBg = computedColor(query(document, ".panel")!, "backgroundColor");
      const expectedFocusColor = parseColor(resolveCssValue("var(--focus-outline)"));
      for (const id of ["plain-input", "plain-textarea", "auth-input", "search-input"]) {
        const el = query<HTMLElement>(document, `[data-testid="${id}"]`)!;
        el.focus();
        const border = computedColor(el, "borderColor");
        expect(border, `${theme}/${accent}: focused ${id} must match --focus-outline`).toEqual(
          expectedFocusColor,
        );
        const inputBg = computedColor(el, "backgroundColor");
        expect(
          contrastRatio(border, inputBg),
          `${theme}/${accent}: focused ${id} border vs input bg`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
        expect(
          contrastRatio(border, panelBg),
          `${theme}/${accent}: focused ${id} border vs panel bg`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      }
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for .online-dot against its border, --bg-panel, and --bg-elevated", () => {
      setTheme(theme, accent);

      setFixtureHtml([convStyles], `
        <div class="conv-list">
          <div class="conv-item">
            <div class="avatar"><i class="online-dot"></i></div>
          </div>
        </div>
      `);

      const dot = query(document, ".online-dot")!;
      const dotBg = computedColor(dot, "backgroundColor");
      const dotBorder = computedColor(dot, "borderColor");
      const panelBg = parseColor(resolveCssValue("var(--bg-panel)"));
      const elevatedBg = parseColor(resolveCssValue("var(--bg-elevated)"));

      expect(
        contrastRatio(dotBg, dotBorder),
        `${theme}/${accent}: .online-dot vs border`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      expect(
        contrastRatio(dotBg, panelBg),
        `${theme}/${accent}: .online-dot vs --bg-panel`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      expect(
        contrastRatio(dotBg, elevatedBg),
        `${theme}/${accent}: .online-dot vs --bg-elevated`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
    });

    it("meets >= 4.5:1 for outgoing reply quote .rq-name and .rq-text composited over .reply-quote and .bubble", () => {
      setTheme(theme, accent);

      setFixtureHtml([chatStyles], `
        <div class="msg-row mine">
          <div class="msg-body">
            <div class="bubble-wrap">
              <div class="bubble" data-testid="reply-bubble">
                <button type="button" class="reply-quote">
                  <span class="rq-name">Alice</span>
                  <span class="rq-text">Quoted message preview</span>
                </button>
                <span>Reply body</span>
              </div>
            </div>
          </div>
        </div>
      `);

      const bubble = query(document, '[data-testid="reply-bubble"]')!;
      const bubbleBg = computedColor(bubble, "backgroundColor");
      const quote = query(bubble, ".reply-quote")!;
      const quoteBg = compositeOver(computedColor(quote, "backgroundColor"), bubbleBg);

      for (const sel of [".rq-name", ".rq-text"]) {
        const el = query(quote, sel)!;
        const effectiveFg = applyOpacityOver(
          computedColor(el, "color"),
          quoteBg,
          computedOpacity(el),
        );
        expect(
          contrastRatio(effectiveFg, quoteBg),
          `${theme}/${accent}: .msg-row.mine ${sel} over composited .reply-quote`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for .sup-inline-badge and text group/supervisor .avatar inside selected .conv-item.on", () => {
      setTheme(theme, accent);

      setFixtureHtml([convStyles], `
        <div class="conv-list">
          <div class="conv-item on" data-testid="selected-conv">
            <div class="avatar" data-testid="group-avatar">群</div>
            <div class="avatar sup-avatar" data-testid="sup-avatar">AI</div>
            <div class="conv-mid">
              <span class="conv-title">主管</span>
              <span class="sup-inline-badge" data-testid="sup-badge">主管</span>
            </div>
          </div>
        </div>
      `);

      const listBg = computedColor(query(document, ".conv-list")!, "backgroundColor");
      const convOn = query(document, '[data-testid="selected-conv"]')!;
      const convOnBg = compositeOver(computedColor(convOn, "backgroundColor"), listBg);

      for (const id of ["group-avatar", "sup-avatar", "sup-badge"]) {
        const el = query(document, `[data-testid="${id}"]`)!;
        const elBg = compositeOver(computedColor(el, "backgroundColor"), convOnBg);
        expect(
          contrastRatio(computedColor(el, "color"), elBg),
          `${theme}/${accent}: .conv-item.on ${id} over stacked background`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for .sup-inline-badge inside resting .acp-sess-item and selected .acp-sess-item.on", () => {
      setTheme(theme, accent);

      setFixtureHtml([workspaceStyles], `
        <aside class="acp-side">
          <div class="acp-session-list">
            <div class="acp-sess-item" data-testid="acp-sess-resting">
              <div class="muted acp-sess-cwd">
                /workspace
                <span class="sup-inline-badge" data-testid="acp-badge-resting">运行中</span>
              </div>
            </div>
            <div class="acp-sess-item on" data-testid="acp-sess-selected">
              <div class="muted acp-sess-cwd">
                /workspace
                <span class="sup-inline-badge" data-testid="acp-badge-selected">运行中</span>
              </div>
            </div>
          </div>
        </aside>
      `);

      const sideBg = parseColor(resolveCssValue("var(--bg-panel)"));
      for (const [rowId, badgeId, label] of [
        ["acp-sess-resting", "acp-badge-resting", "resting .acp-sess-item"],
        ["acp-sess-selected", "acp-badge-selected", "selected .acp-sess-item.on"],
      ] as const) {
        const row = query(document, `[data-testid="${rowId}"]`)!;
        const rowBg = compositeOver(computedColor(row, "backgroundColor"), sideBg);
        const badge = query(document, `[data-testid="${badgeId}"]`)!;
        const badgeBg = compositeOver(computedColor(badge, "backgroundColor"), rowBg);
        expect(
          contrastRatio(computedColor(badge, "color"), badgeBg),
          `${theme}/${accent}: .sup-inline-badge inside ${label}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("keeps .bubble.pending visually distinguishable from sent bubbles (>= 3:1 dashed outline on real .msg-scroll canvas) while maintaining >= 4.5:1 text and button contrast", () => {
      setTheme(theme, accent);

      setFixtureHtml([chatStyles], `
        <div class="msg-scroll" data-testid="msg-canvas">
          <div class="msg-row mine">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble" data-testid="sent-bubble">已发送消息</div>
              </div>
            </div>
          </div>
          <div class="msg-row mine">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble pending" data-testid="pending-bubble">
                  <div class="meeting-card">
                    <div class="meeting-card-title">视频会议</div>
                    <div class="meeting-card-link">https://meet.example.com/abc</div>
                    <div class="meeting-card-actions">
                      <button type="button" class="primary" data-testid="pending-join">加入</button>
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      `);

      const msgCanvas = query(document, '[data-testid="msg-canvas"]')!;
      const canvasBg = computedColor(msgCanvas, "backgroundColor");
      const appBg = parseColor(resolveCssValue("var(--bg-app)"));
      expect(
        canvasBg,
        `${theme}/${accent}: .msg-scroll canvas must resolve to --bg-canvas`,
      ).toEqual(parseColor(resolveCssValue("var(--bg-canvas)")));

      const sentBubble = query(document, '[data-testid="sent-bubble"]')!;
      const pendingBubble = query(document, '[data-testid="pending-bubble"]')!;
      const sentStyle = getComputedStyle(sentBubble);
      const pendingStyle = getComputedStyle(pendingBubble);

      // Sent vs pending must be visually distinguishable (dashed high-contrast outline vs no outline)
      expect(
        ["", "none"],
        `${theme}/${accent}: sent .bubble should not have a dashed pending outline`,
      ).toContain(sentStyle.outlineStyle);
      expect(
        pendingStyle.outlineStyle,
        `${theme}/${accent}: .bubble.pending must use a dashed outline`,
      ).toBe("dashed");
      expect(
        pendingStyle.outlineStyle,
        `${theme}/${accent}: .bubble.pending outlineStyle must differ from sent .bubble`,
      ).not.toBe(sentStyle.outlineStyle);
      expect(
        Number.parseFloat(pendingStyle.outlineWidth),
        `${theme}/${accent}: .bubble.pending outlineWidth must be >= 2px for crisp visibility`,
      ).toBeGreaterThanOrEqual(2);
      expect(
        Number.parseFloat(pendingStyle.outlineOffset),
        `${theme}/${accent}: .bubble.pending outlineOffset must separate outline from bubble fill`,
      ).toBeGreaterThan(0);

      const bubbleOpacity = computedOpacity(pendingBubble);
      const pendingOutlineRaw = computedColor(pendingBubble, "outlineColor");
      expect(
        pendingOutlineRaw.a,
        `${theme}/${accent}: .bubble.pending outlineColor must be opaque`,
      ).toBe(1);
      const pendingOutlineColor = applyOpacityOver(pendingOutlineRaw, canvasBg, bubbleOpacity);
      expect(
        pendingOutlineColor,
        `${theme}/${accent}: .bubble.pending outlineColor must resolve to --pending-outline`,
      ).toEqual(parseColor(resolveCssValue("var(--pending-outline)")));
      expect(
        contrastRatio(pendingOutlineColor, canvasBg),
        `${theme}/${accent}: .bubble.pending dashed outline vs .msg-scroll (--bg-canvas)`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      expect(
        contrastRatio(pendingOutlineColor, appBg),
        `${theme}/${accent}: .bubble.pending dashed outline vs --bg-app`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      const bubbleBg = applyOpacityOver(
        computedColor(pendingBubble, "backgroundColor"),
        canvasBg,
        bubbleOpacity,
      );
      const bubbleFg = applyOpacityOver(
        computedColor(pendingBubble, "color"),
        canvasBg,
        bubbleOpacity,
      );
      expect(
        contrastRatio(bubbleFg, bubbleBg),
        `${theme}/${accent}: .bubble.pending text composited over --bg-app`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      const card = query(pendingBubble, ".meeting-card")!;
      const cardLocalBg = compositeOver(
        computedColor(card, "backgroundColor"),
        computedColor(pendingBubble, "backgroundColor"),
      );
      const cardEffectiveBg = applyOpacityOver(cardLocalBg, canvasBg, bubbleOpacity);

      for (const sel of [".meeting-card-title", ".meeting-card-link"]) {
        const el = query(card, sel)!;
        const fgLocal = compositeOver(computedColor(el, "color"), cardLocalBg);
        const fgEffective = applyOpacityOver(fgLocal, canvasBg, bubbleOpacity);
        expect(
          contrastRatio(fgEffective, cardEffectiveBg),
          `${theme}/${accent}: .bubble.pending ${sel} composited over --bg-app`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const joinBtn = query(card, '[data-testid="pending-join"]')!;
      const joinLocalBg = compositeOver(computedColor(joinBtn, "backgroundColor"), cardLocalBg);
      const joinEffectiveBg = applyOpacityOver(joinLocalBg, canvasBg, bubbleOpacity);
      const joinFgEffective = applyOpacityOver(
        computedColor(joinBtn, "color"),
        canvasBg,
        bubbleOpacity,
      );
      expect(
        contrastRatio(joinFgEffective, joinEffectiveBg),
        `${theme}/${accent}: .bubble.pending Join button composited over --bg-app`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 4.5:1 for .sup-state-pill (.tone-run, .tone-ok, .tone-err, .tone-warn) inside resting and hovered .sup-task-row", () => {
      setTheme(theme, accent);

      setFixtureHtml([supervisorStyles], `
        <div class="sup-drawer-panel">
          <button type="button" class="sup-task-row">
            <span class="sup-state-pill tone-run">运行中</span>
            <span class="sup-state-pill tone-ok">已完成</span>
            <span class="sup-state-pill tone-err">失败</span>
            <span class="sup-state-pill tone-warn">待审批</span>
          </button>
        </div>
      `);

      const drawerBg = computedColor(
        query(document, ".sup-drawer-panel")!,
        "backgroundColor",
      );
      const row = query(document, ".sup-task-row")!;
      const restingRowBg = compositeOver(computedColor(row, "backgroundColor"), drawerBg);

      const hoverDecls = extractRuleDeclarations(".sup-task-row:hover");
      expect(hoverDecls.background, ".sup-task-row:hover background rule must exist").toBeTruthy();
      const hoverRowBg = compositeOver(parseColor(resolveCssValue(hoverDecls.background)), drawerBg);

      for (const tone of ["tone-run", "tone-ok", "tone-err", "tone-warn"] as const) {
        const pill = query(row, `.sup-state-pill.${tone}`)!;
        const pillFg = computedColor(pill, "color");
        const pillBgRaw = computedColor(pill, "backgroundColor");

        const restingPillBg = compositeOver(pillBgRaw, restingRowBg);
        expect(
          contrastRatio(pillFg, restingPillBg),
          `${theme}/${accent}: .sup-state-pill.${tone} (resting .sup-task-row)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const hoverPillBg = compositeOver(pillBgRaw, hoverRowBg);
        expect(
          contrastRatio(pillFg, hoverPillBg),
          `${theme}/${accent}: .sup-state-pill.${tone} (hovered .sup-task-row:hover)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for .acp-mini-badge.is-live and .acp-tool-kind-badge.kind-execute in resting and hovered .acp-acc-summary", () => {
      setTheme(theme, accent);

      setFixtureHtml([workspaceStyles], `
        <details class="acp-accordion acp-tool-card is-running">
          <summary class="acp-acc-summary">
            <span class="acp-tool-kind-badge kind-execute">执行</span>
            <span class="acp-mini-badge is-live">执行中</span>
          </summary>
        </details>
      `);

      const accordionBg = computedColor(
        query(document, ".acp-accordion")!,
        "backgroundColor",
      );
      const hoverDecls = extractRuleDeclarations(".acp-acc-summary:hover");
      expect(
        hoverDecls.background,
        ".acp-acc-summary:hover background rule must exist",
      ).toBeTruthy();
      const hoverSummaryBg = compositeOver(
        parseColor(resolveCssValue(hoverDecls.background)),
        accordionBg,
      );

      for (const sel of [".acp-tool-kind-badge.kind-execute", ".acp-mini-badge.is-live"]) {
        const badge = query(document, sel)!;
        const fg = computedColor(badge, "color");
        const rawBg = computedColor(badge, "backgroundColor");

        const restingBg = compositeOver(rawBg, accordionBg);
        expect(
          contrastRatio(fg, restingBg),
          `${theme}/${accent}: ${sel} (resting summary)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const hoveredBg = compositeOver(rawBg, hoverSummaryBg);
        expect(
          contrastRatio(fg, hoveredBg),
          `${theme}/${accent}: ${sel} (hovered summary)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 (normal & hover) and >= 3:1 (:focus-visible) for button.sup-diff-ln.is-quoteable across context, added, deleted, and highlighted diff lines", () => {
      setTheme(theme, accent);

      setFixtureHtml([supervisorStyles], `
        <div class="sup-drawer-dialog">
          <div class="sup-drawer-panel">
            <div class="sup-pre sup-diff-pre">
              <div class="sup-diff-line sup-diff-row" data-testid="row-context">
                <button type="button" class="sup-diff-ln is-new is-quoteable">10</button>
              </div>
              <div class="sup-diff-line is-add sup-diff-row" data-testid="row-add">
                <button type="button" class="sup-diff-ln is-new is-quoteable">11</button>
              </div>
              <div class="sup-diff-line is-del sup-diff-row" data-testid="row-del">
                <button type="button" class="sup-diff-ln is-new is-quoteable">12</button>
              </div>
              <div class="sup-diff-line sup-diff-row is-highlight" data-testid="row-highlight">
                <button type="button" class="sup-diff-ln is-new is-quoteable">13</button>
              </div>
            </div>
          </div>
        </div>
      `);

      const preBg = computedColor(query(document, ".sup-pre")!, "backgroundColor");
      const hoverDecls = extractRuleDeclarations("button.sup-diff-ln.is-quoteable:hover");
      expect(hoverDecls.color, "button.sup-diff-ln.is-quoteable:hover color must exist").toBeTruthy();
      expect(
        hoverDecls.background,
        "button.sup-diff-ln.is-quoteable:hover background must exist",
      ).toBeTruthy();
      const hoverFgRaw = parseColor(resolveCssValue(hoverDecls.color));
      const hoverBgRaw = parseColor(resolveCssValue(hoverDecls.background));

      const focusDecls = extractRuleDeclarations(".sup-drawer-dialog button:focus-visible");
      expect(
        focusDecls.outline,
        ".sup-drawer-dialog button:focus-visible outline must exist",
      ).toBeTruthy();
      const focusOutlineRaw = parseOutlineColor(focusDecls.outline);

      for (const kind of ["context", "add", "del", "highlight"] as const) {
        const row = query(document, `[data-testid="row-${kind}"]`)!;
        const rowBgRaw = computedColor(row, "backgroundColor");
        if (kind === "highlight") {
          expect(
            rowBgRaw,
            `${theme}/${accent}: .sup-diff-row.is-highlight must apply amber highlight background`,
          ).toEqual({ r: 245, g: 158, b: 11, a: 0.24 });
        }
        const rowBg = compositeOver(rowBgRaw, preBg);
        const btn = query(row, "button.sup-diff-ln.is-quoteable")!;
        const btnOpacity = computedOpacity(btn);

        // Normal state
        const normalFg = applyOpacityOver(computedColor(btn, "color"), rowBg, btnOpacity);
        expect(
          contrastRatio(normalFg, rowBg),
          `${theme}/${accent}: .sup-diff-ln normal on ${kind} diff line`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        // Hover state
        const hoverOpacity = hoverDecls.opacity ? Number(hoverDecls.opacity) : btnOpacity;
        const hoverBg = applyOpacityOver(hoverBgRaw, rowBg, hoverOpacity);
        const hoverFg = applyOpacityOver(hoverFgRaw, hoverBg, hoverOpacity);
        expect(
          contrastRatio(hoverFg, hoverBg),
          `${theme}/${accent}: .sup-diff-ln:hover on ${kind} diff line`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        // Focus-visible outline state
        const effectiveOutline = applyOpacityOver(focusOutlineRaw, rowBg, btnOpacity);
        expect(
          contrastRatio(effectiveOutline, rowBg),
          `${theme}/${accent}: .sup-diff-ln:focus-visible outline on ${kind} diff line`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      }
    });

    it("meets >= 4.5:1 for .sup-appr-warn composited over amber .sup-appr-bar and --bg-app", () => {
      setTheme(theme, accent);

      setFixtureHtml([supervisorStyles], `
        <div class="chat-canvas" style="background: var(--bg-app)">
          <div class="sup-appr-bar">
            <div class="sup-appr-main">
              <span class="sup-appr-warn">路径越界</span>
            </div>
          </div>
        </div>
      `);

      const appBg = parseColor(resolveCssValue("var(--bg-app)"));
      const bar = query(document, ".sup-appr-bar")!;
      const barBg = compositeOver(computedColor(bar, "backgroundColor"), appBg);
      const warn = query(bar, ".sup-appr-warn")!;
      const warnBg = compositeOver(computedColor(warn, "backgroundColor"), barBg);
      const warnFg = computedColor(warn, "color");

      expect(
        contrastRatio(warnFg, warnBg),
        `${theme}/${accent}: .sup-appr-warn over amber .sup-appr-bar and --bg-app`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for SecuritySettings device .dot.on against --bg-panel, --bg-elevated, and --bg-app", () => {
      setTheme(theme, accent);

      setFixtureHtml([settingsStyles], `
        <div class="set-row sess-row">
          <div class="set-main">
            <div class="sess-head">
              <span class="dot on" data-testid="device-dot-on"></span>
              <b>MacBook Pro</b>
            </div>
          </div>
        </div>
      `);

      const dot = query(document, '[data-testid="device-dot-on"]')!;
      const dotBg = computedColor(dot, "backgroundColor");
      expect(dotBg, `${theme}/${accent}: .dot.on must resolve to --ok-fg`).toEqual(
        parseColor(resolveCssValue("var(--ok-fg)")),
      );

      for (const surface of ["--bg-panel", "--bg-elevated", "--bg-app"] as const) {
        const bg = parseColor(resolveCssValue(`var(${surface})`));
        expect(
          contrastRatio(dotBg, bg),
          `${theme}/${accent}: .dot.on vs ${surface}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      }
    });

    it("meets >= 4.5:1 for .sup-step-chip, .sup-step-link.is-danger (停止), and step text inside resting and hovered .sup-step-bar over --bg-canvas and --dot-grid", () => {
      setTheme(theme, accent);

      const { canvas, bar } = renderExpandedStepBar(false);
      const canvasBg = computedColor(canvas, "backgroundColor");
      const dotGrid = parseColor(resolveCssValue("var(--dot-grid)"));
      const canvasDotBg = compositeOver(dotGrid, canvasBg);
      const restingBarBgRaw = computedColor(bar, "backgroundColor");
      expect(
        restingBarBgRaw.a,
        `${theme}/${accent}: .sup-step-bar resting background must be opaque so --dot-grid cannot bleed through`,
      ).toBe(1);

      const hoverDecls = extractRuleDeclarations(
        ".sup-step-bar.is-clickable:has(.sup-step-trigger:hover)",
      );
      expect(
        hoverDecls.background,
        ".sup-step-bar.is-clickable:has(.sup-step-trigger:hover) background must exist",
      ).toBeTruthy();
      const hoverBarBgRaw = parseColor(resolveCssValue(hoverDecls.background));
      expect(
        hoverBarBgRaw.a,
        `${theme}/${accent}: .sup-step-bar hover background must be opaque so --dot-grid cannot bleed through`,
      ).toBe(1);

      const chip = query(bar, ".sup-step-chip")!;
      const chipFg = computedColor(chip, "color");
      const chipBgRaw = computedColor(chip, "backgroundColor");

      for (const [surfaceName, baseBg] of [
        ["--bg-canvas", canvasBg],
        ["--dot-grid over --bg-canvas", canvasDotBg],
      ] as const) {
        const restingBarBg = compositeOver(restingBarBgRaw, baseBg);
        const hoverBarBg = compositeOver(hoverBarBgRaw, baseBg);

        const restingChipBg = compositeOver(chipBgRaw, restingBarBg);
        expect(
          contrastRatio(chipFg, restingChipBg),
          `${theme}/${accent}: .sup-step-chip (resting .sup-step-bar over ${surfaceName})`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const hoverChipBg = compositeOver(chipBgRaw, hoverBarBg);
        expect(
          contrastRatio(chipFg, hoverChipBg),
          `${theme}/${accent}: .sup-step-chip (hovered .sup-step-bar over ${surfaceName})`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        for (const [selector, label] of [
          [".sup-step-who", ".sup-step-who"],
          [".sup-step-label", ".sup-step-label"],
          [".sup-step-elapsed", ".sup-step-elapsed"],
          [".sup-step-item-detail", ".sup-step-item-detail"],
          [".sup-step-link.is-danger", ".sup-step-link.is-danger (停止)"],
        ] as const) {
          const el = query(bar, selector)!;
          const fg = computedColor(el, "color");
          const opacity = computedOpacity(el);

          const restingFg = applyOpacityOver(fg, restingBarBg, opacity);
          expect(
            contrastRatio(restingFg, restingBarBg),
            `${theme}/${accent}: ${label} (resting .sup-step-bar over ${surfaceName})`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

          const hoverFg = applyOpacityOver(fg, hoverBarBg, opacity);
          expect(
            contrastRatio(hoverFg, hoverBarBg),
            `${theme}/${accent}: ${label} (hovered .sup-step-bar over ${surfaceName})`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
        }
      }
    });

    it("meets >= 4.5:1 for .sup-step-item-detail, title, and dismiss link inside resting and hovered .sup-step-bar.is-error over --bg-canvas, --dot-grid, and --bg-app", () => {
      setTheme(theme, accent);

      const { canvas, bar } = renderExpandedStepBar(true);
      const canvasBg = computedColor(canvas, "backgroundColor");
      const dotGrid = parseColor(resolveCssValue("var(--dot-grid)"));
      const canvasDotBg = compositeOver(dotGrid, canvasBg);
      const appBg = parseColor(resolveCssValue("var(--bg-app)"));
      const barBgRaw = computedColor(bar, "backgroundColor");
      expect(
        barBgRaw.a,
        `${theme}/${accent}: .sup-step-bar.is-error resting background must be opaque so --dot-grid cannot bleed through`,
      ).toBe(1);

      const hoverDecls = extractRuleDeclarations(
        ".sup-step-bar.is-error.is-clickable:has(.sup-step-trigger:hover)",
      );
      expect(
        hoverDecls.background,
        ".sup-step-bar.is-error.is-clickable:has(.sup-step-trigger:hover) background must exist",
      ).toBeTruthy();
      const hoverBarBgRaw = parseColor(resolveCssValue(hoverDecls.background));
      expect(
        hoverBarBgRaw.a,
        `${theme}/${accent}: .sup-step-bar.is-error hover background must be opaque so --dot-grid cannot bleed through`,
      ).toBe(1);

      for (const [surfaceName, baseBg] of [
        ["--bg-canvas", canvasBg],
        ["--dot-grid over --bg-canvas", canvasDotBg],
        ["--bg-app", appBg],
      ] as const) {
        const restingBarBg = compositeOver(barBgRaw, baseBg);
        const hoverBarBg = compositeOver(hoverBarBgRaw, baseBg);

        for (const [selector, label] of [
          [".sup-step-who", ".sup-step-who"],
          [".sup-step-label", ".sup-step-label"],
          [".sup-step-item.is-error .sup-step-item-detail", ".sup-step-item-detail"],
          [".sup-step-link[aria-label]", ".sup-step-link (✕)"],
        ] as const) {
          const el = query(bar, selector)!;
          const fgRaw = computedColor(el, "color");
          const opacity = computedOpacity(el);

          const restingFg = applyOpacityOver(fgRaw, restingBarBg, opacity);
          expect(
            contrastRatio(restingFg, restingBarBg),
            `${theme}/${accent}: .sup-step-bar.is-error ${label} (resting over ${surfaceName})`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

          const hoverFg = applyOpacityOver(fgRaw, hoverBarBg, opacity);
          expect(
            contrastRatio(hoverFg, hoverBarBg),
            `${theme}/${accent}: .sup-step-bar.is-error ${label} (hovered over ${surfaceName})`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
        }
      }
    });

    it("meets >= 4.5:1 for .reuse-chip.expired .rc-expired (and .rc-name / .rc-x) without container opacity dimming", () => {
      setTheme(theme, accent);

      setFixtureHtml([chatStyles], `
        <div class="composer" data-testid="composer">
          <div class="reuse-chip expired" data-testid="expired-chip">
            <span class="rc-ic">📎</span>
            <span class="rc-name">screenshot.png</span>
            <span class="rc-expired">附件已过期</span>
            <button type="button" class="rc-x">✕</button>
          </div>
        </div>
      `);

      const panelBg = parseColor(resolveCssValue("var(--bg-panel)"));
      const chip = query(document, '[data-testid="expired-chip"]')!;
      const chipOpacity = computedOpacity(chip);
      const chipBg = applyOpacityOver(computedColor(chip, "backgroundColor"), panelBg, chipOpacity);

      for (const sel of [".rc-expired", ".rc-name", ".rc-x"] as const) {
        const el = query(chip, sel)!;
        const effectiveFg = applyOpacityOver(
          computedColor(el, "color"),
          chipBg,
          chipOpacity * computedOpacity(el),
        );
        expect(
          contrastRatio(effectiveFg, chipBg),
          `${theme}/${accent}: .reuse-chip.expired ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });
  });
});
