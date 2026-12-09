// @vitest-environment happy-dom
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, beforeAll, describe, expect, it } from "vitest";
import { setState } from "./store";
import type { ConversationView, MessageView } from "./types";
import PollCard from "./ui/chat/PollCard";

const STYLES_CSS = readFileSync(resolve(process.cwd(), "src/styles.css"), "utf8");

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

function computedColor(el: Element, prop: "color" | "backgroundColor" | "borderColor"): RGBA {
  const raw = getComputedStyle(el)[prop];
  return parseColor(resolveCssValue(raw));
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

afterEach(() => {
  document.body.innerHTML = "";
});

const COMBINATIONS: Array<[ThemeMode, AccentMode]> = [
  ["light", "indigo"],
  ["light", "emerald"],
  ["light", "ocean"],
  ["dark", "indigo"],
  ["dark", "emerald"],
  ["dark", "ocean"],
];

describe("Rendered control WCAG 2.2 contrast (happy-dom + real styles.css)", () => {
  describe.each(COMBINATIONS)("theme=%s accent=%s", (theme, accent) => {
    it("meets >= 4.5:1 for rendered PollCard withdraw/close buttons and status text inside outgoing and incoming bubbles", () => {
      setTheme(theme, accent);

      const activePollHtml = renderToStaticMarkup(
        <PollCard
          m={makePollMessage()}
          conv={CONV}
          members={[]}
          busy={false}
          setBusy={() => {}}
          onErr={() => {}}
        />,
      );
      const closedPollHtml = renderToStaticMarkup(
        <PollCard
          m={makePollMessage({ closed_at: "2026-01-02T00:00:00Z" })}
          conv={CONV}
          members={[]}
          busy={false}
          setBusy={() => {}}
          onErr={() => {}}
        />,
      );

      for (const mine of [true, false]) {
        document.body.innerHTML = `
          <div class="msg-row${mine ? " mine" : ""}">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble" data-testid="active-bubble">${activePollHtml}</div>
              </div>
            </div>
          </div>
          <div class="msg-row${mine ? " mine" : ""}">
            <div class="msg-body">
              <div class="bubble-wrap">
                <div class="bubble" data-testid="closed-bubble">${closedPollHtml}</div>
              </div>
            </div>
          </div>
        `;

        const activeBubble = document.querySelector('[data-testid="active-bubble"]')!;
        const activeBubbleBg = computedColor(activeBubble, "backgroundColor");

        const actButtons = [...activeBubble.querySelectorAll("button.poll-act")];
        expect(actButtons.map((b) => b.textContent?.trim())).toEqual(["撤票", "关闭投票"]);
        for (const btn of actButtons) {
          const ratio = contrastRatio(computedColor(btn, "color"), activeBubbleBg);
          expect(
            ratio,
            `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-act "${btn.textContent}"`,
          ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
        }

        const meta = activeBubble.querySelector(".poll-meta")!;
        expect(
          contrastRatio(computedColor(meta, "color"), activeBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-meta`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const foot = activeBubble.querySelector(".poll-foot")!;
        expect(
          contrastRatio(computedColor(foot, "color"), activeBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-foot`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

        const closedBubble = document.querySelector('[data-testid="closed-bubble"]')!;
        const closedBubbleBg = computedColor(closedBubble, "backgroundColor");
        const closedBadge = closedBubble.querySelector(".poll-foot .muted")!;
        expect(closedBadge.textContent?.trim()).toBe("已关闭");
        expect(
          contrastRatio(computedColor(closedBadge, "color"), closedBubbleBg),
          `${theme}/${accent} (${mine ? "mine" : "incoming"}): .poll-foot .muted (已关闭)`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for rendered outgoing and incoming meeting cards, outgoing bubble metadata, mentions, links, and muted unread badge", () => {
      setTheme(theme, accent);

      document.body.innerHTML = `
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
      `;

      const bubble = document.querySelector('[data-testid="mine-bubble"]')!;
      const bubbleBg = computedColor(bubble, "backgroundColor");

      for (const sel of [".fwd-from", ".edited-mark", ".rt-link"]) {
        const el = bubble.querySelector(sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), bubbleBg),
          `${theme}/${accent}: .msg-row.mine ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const meetingCard = bubble.querySelector(".meeting-card")!;
      const meetingCardBg = compositeOver(computedColor(meetingCard, "backgroundColor"), bubbleBg);
      for (const sel of [".meeting-card-title", ".meeting-card-link"]) {
        const el = meetingCard.querySelector(sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), meetingCardBg),
          `${theme}/${accent}: .msg-row.mine .meeting-card ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const incomingBubble = document.querySelector('[data-testid="incoming-bubble"]')!;
      const incomingBubbleBg = computedColor(incomingBubble, "backgroundColor");
      const incomingMeetingCard = incomingBubble.querySelector(".meeting-card")!;
      const incomingMeetingCardBg = compositeOver(
        computedColor(incomingMeetingCard, "backgroundColor"),
        incomingBubbleBg,
      );
      for (const sel of [".meeting-card-title", ".meeting-card-link"]) {
        const el = incomingMeetingCard.querySelector(sel)!;
        expect(
          contrastRatio(computedColor(el, "color"), incomingMeetingCardBg),
          `${theme}/${accent}: incoming .meeting-card ${sel}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }

      const mention = bubble.querySelector(".mt")!;
      const mentionBg = compositeOver(computedColor(mention, "backgroundColor"), bubbleBg);
      expect(
        contrastRatio(computedColor(mention, "color"), mentionBg),
        `${theme}/${accent}: .msg-row.mine .mt`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      const unreadMuted = document.querySelector(".unread.muted")!;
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

      document.body.innerHTML = `
        <div class="panel" style="background: var(--bg-panel)">
          <input type="text" data-testid="plain-input" />
          <textarea data-testid="plain-textarea"></textarea>
          <div class="auth-field"><input type="text" data-testid="auth-input" /></div>
          <div class="conv-search-bar"><input class="search" type="text" data-testid="search-input" /></div>
        </div>
      `;

      const panelBg = computedColor(document.querySelector(".panel")!, "backgroundColor");
      const expectedFocusColor = parseColor(resolveCssValue("var(--focus-outline)"));
      for (const id of ["plain-input", "plain-textarea", "auth-input", "search-input"]) {
        const el = document.querySelector<HTMLElement>(`[data-testid="${id}"]`)!;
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
  });
});
