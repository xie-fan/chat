import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// For rule-level checks inspect the sources the app actually bundles. The
// rendered-control companion suite checks the independently compiled selectors.
const STYLES_CSS = [
  "./styles/critical.css",
  "./styles/global.css",
  "./ui/ChatScreen.module.css",
  "./ui/chat/ChatView.module.css",
  "./ui/chat/ConvList.module.css",
  "./ui/me/MePanel.module.css",
  "./ui/supervisor/supervisor.module.css",
].map((p) => readFileSync(new URL(p, import.meta.url), "utf8"))
  .join("\n")
  .replace(/:global\((\.[\w-]+)\)/g, "$1");
const THEME_SETTING_TSX = readFileSync(new URL("./ui/me/ThemeSetting.tsx", import.meta.url), "utf8");

interface RGBA {
  r: number;
  g: number;
  b: number;
  a: number;
}

type TokenMap = Record<string, string>;
type ThemeMode = "light" | "dark";
type AccentMode = "indigo" | "emerald" | "ocean";

const WCAG_AA_NORMAL = 4.5;
const WCAG_AA_NON_TEXT = 3.0;

function stripComments(css: string): string {
  return css.replace(/\/\*[\s\S]*?\*\//g, "");
}

function normalizeSelector(sel: string): string {
  return sel.replace(/\s+/g, " ").trim();
}

function parseDeclarations(body: string): TokenMap {
  const out: TokenMap = {};
  for (const decl of body.split(";")) {
    const colon = decl.indexOf(":");
    if (colon === -1) continue;
    const prop = decl.slice(0, colon).trim();
    const val = decl.slice(colon + 1).trim();
    if (prop && val) out[prop] = val;
  }
  return out;
}

interface ParsedRule {
  media: string | null;
  selector: string;
  declarations: TokenMap;
}

/** Lightweight balanced-brace CSS parser for top-level and @media rule blocks. */
function parseCssRules(css: string): ParsedRule[] {
  const clean = stripComments(css);
  const rules: ParsedRule[] = [];

  function walk(src: string, media: string | null) {
    let i = 0;
    while (i < src.length) {
      while (i < src.length && /\s/.test(src[i])) i++;
      if (i >= src.length) break;

      const open = src.indexOf("{", i);
      if (open === -1) break;
      const header = normalizeSelector(src.slice(i, open));

      let depth = 1;
      let j = open + 1;
      while (j < src.length && depth > 0) {
        if (src[j] === "{") depth++;
        else if (src[j] === "}") depth--;
        j++;
      }
      const body = src.slice(open + 1, j - 1);

      if (header.startsWith("@media")) {
        walk(body, header);
      } else if (!header.startsWith("@")) {
        rules.push({
          media,
          selector: header,
          declarations: parseDeclarations(body),
        });
      }
      i = j;
    }
  }

  walk(clean, null);
  return rules;
}

function extractTokens(rules: ParsedRule[], selector: string, media: string | null = null): TokenMap {
  const target = normalizeSelector(selector);
  const targetMedia = media ? normalizeSelector(media) : null;
  const merged: TokenMap = {};
  for (const r of rules) {
    if (r.media !== targetMedia) continue;
    const selectors = r.selector.split(",").map(normalizeSelector);
    if (selectors.includes(target)) {
      for (const [k, v] of Object.entries(r.declarations)) {
        if (k.startsWith("--")) merged[k] = v;
      }
    }
  }
  return merged;
}

function resolveToken(tokens: TokenMap, name: string, seen = new Set<string>()): string {
  const raw = tokens[name];
  if (!raw) throw new Error(`Missing CSS token: ${name}`);
  if (seen.has(name)) throw new Error(`Circular CSS token reference: ${name}`);
  seen.add(name);

  const varMatch = raw.match(/^var\(\s*(--[a-zA-Z0-9-]+)(?:\s*,\s*([^)]+))?\s*\)$/);
  if (varMatch) {
    const ref = varMatch[1];
    if (tokens[ref]) return resolveToken(tokens, ref, seen);
    if (varMatch[2]) return varMatch[2].trim();
    throw new Error(`Unresolved CSS token ${ref} referenced by ${name}`);
  }
  return raw;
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

  throw new Error(`Unsupported color syntax: ${input}`);
}

/** Alpha-blends a foreground/overlay RGBA color onto an opaque background RGB color. */
function compositeOver(overlay: RGBA, base: RGBA): RGBA {
  const a = overlay.a;
  return {
    r: overlay.r * a + base.r * (1 - a),
    g: overlay.g * a + base.g * (1 - a),
    b: overlay.b * a + base.b * (1 - a),
    a: 1,
  };
}

/** WCAG 2.2 relative luminance (https://www.w3.org/TR/WCAG22/#dfn-relative-luminance). */
function relativeLuminance(c: RGBA): number {
  const channel = (v: number) => {
    const s = v / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
}

/** WCAG 2.2 contrast ratio (https://www.w3.org/TR/WCAG22/#dfn-contrast-ratio). */
function contrastRatio(fg: RGBA, bg: RGBA): number {
  const effectiveFg = fg.a < 1 ? compositeOver(fg, bg) : fg;
  const l1 = relativeLuminance(effectiveFg);
  const l2 = relativeLuminance(bg);
  const lighter = Math.max(l1, l2);
  const darker = Math.min(l1, l2);
  return (lighter + 0.05) / (darker + 0.05);
}

const RULES = parseCssRules(STYLES_CSS);
const DARK_MEDIA = "@media (prefers-color-scheme: dark)";

function computeThemeTokens(
  theme: ThemeMode,
  accent: AccentMode,
  darkModeSelector: "explicit" | "media" = "explicit",
): TokenMap {
  const tokens: TokenMap = { ...extractTokens(RULES, ":root") };

  if (theme === "dark") {
    const darkBase =
      darkModeSelector === "explicit"
        ? extractTokens(RULES, ':root[data-theme="dark"]')
        : extractTokens(RULES, ':root:not([data-theme="light"])', DARK_MEDIA);
    Object.assign(tokens, darkBase);
  }

  if (accent !== "indigo") {
    Object.assign(tokens, extractTokens(RULES, `:root[data-accent="${accent}"]`));
    if (theme === "dark") {
      const darkAccent =
        darkModeSelector === "explicit"
          ? extractTokens(RULES, `:root[data-theme="dark"][data-accent="${accent}"]`)
          : extractTokens(
              RULES,
              `:root:not([data-theme="light"])[data-accent="${accent}"]`,
              DARK_MEDIA,
            );
      Object.assign(tokens, darkAccent);
    }
  }

  return tokens;
}

describe("WCAG 2.2 Level AA contrast tokens (the real Critical CSS and module sources)", () => {
  it("keeps [data-theme='dark'] and @media (prefers-color-scheme: dark) token definitions identical", () => {
    for (const accent of ["indigo", "emerald", "ocean"] as const) {
      const explicitDark = computeThemeTokens("dark", accent, "explicit");
      const mediaDark = computeThemeTokens("dark", accent, "media");
      expect(mediaDark).toEqual(explicitDark);
    }
  });

  const combinations: Array<[ThemeMode, AccentMode]> = [
    ["light", "indigo"],
    ["light", "emerald"],
    ["light", "ocean"],
    ["dark", "indigo"],
    ["dark", "emerald"],
    ["dark", "ocean"],
  ];

  describe.each(combinations)("theme=%s accent=%s", (theme, accent) => {
    const tokens = computeThemeTokens(theme, accent, "explicit");
    const color = (tokenName: string) => parseColor(resolveToken(tokens, tokenName));

    const surfaces = [
      "--bg-app",
      "--bg-rail",
      "--bg-panel",
      "--bg-elevated",
      "--bg-subtle",
      "--bubble-in",
    ] as const;

    it("meets >= 4.5:1 for text tokens (--text-main, --text-secondary, --text-muted) on all surfaces", () => {
      for (const fgToken of ["--text-main", "--text-secondary", "--text-muted", "--muted", "--rail-fg"] as const) {
        const fg = color(fgToken);
        for (const bgToken of surfaces) {
          const ratio = contrastRatio(fg, color(bgToken));
          expect(ratio, `${theme}/${accent}: ${fgToken} on ${bgToken}`).toBeGreaterThanOrEqual(
            WCAG_AA_NORMAL,
          );
        }
      }
    });

    it("meets >= 4.5:1 for foreground semantic tokens (--accent-fg, --danger-fg, --ok-fg, --link) on all surfaces", () => {
      for (const fgToken of [
        "--accent-fg",
        "--rail-fg-on",
        "--avatar-fg",
        "--danger-fg",
        "--ok-fg",
        "--link",
      ] as const) {
        const fg = color(fgToken);
        for (const bgToken of surfaces) {
          const ratio = contrastRatio(fg, color(bgToken));
          expect(ratio, `${theme}/${accent}: ${fgToken} on ${bgToken}`).toBeGreaterThanOrEqual(
            WCAG_AA_NORMAL,
          );
        }
      }
    });

    it("meets >= 4.5:1 for --accent-fg on alpha-blended --accent-soft rail and panel overlays", () => {
      const fg = color("--accent-fg");
      const soft = color("--accent-soft");
      for (const baseSurface of ["--bg-rail", "--bg-panel"] as const) {
        const blended = compositeOver(soft, color(baseSurface));
        const ratio = contrastRatio(fg, blended);
        expect(
          ratio,
          `${theme}/${accent}: --accent-fg on --accent-soft over ${baseSurface}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
      }
    });

    it("meets >= 4.5:1 for filled primary buttons, hover states, outgoing bubbles, and status badges", () => {
      const onAccent = color("--on-accent");
      const onDanger = color("--on-danger");

      expect(
        contrastRatio(onAccent, color("--accent-bg")),
        `${theme}/${accent}: --on-accent on --accent-bg`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(onAccent, color("--accent-bg-hover")),
        `${theme}/${accent}: --on-accent on --accent-bg-hover`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(onAccent, color("--green")),
        `${theme}/${accent}: --on-accent on legacy --green`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(onAccent, color("--green-dk")),
        `${theme}/${accent}: --on-accent on legacy --green-dk`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(color("--bubble-out-text"), color("--bubble-out")),
        `${theme}/${accent}: --bubble-out-text on --bubble-out`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(color("--link-mine"), color("--bubble-out")),
        `${theme}/${accent}: --link-mine on --bubble-out`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(onDanger, color("--danger-bg")),
        `${theme}/${accent}: --on-danger on --danger-bg`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);

      expect(
        contrastRatio(parseColor("#FFFFFF"), color("--ok-bg")),
        `${theme}/${accent}: #FFFFFF on --ok-bg`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 4.5:1 for muted unread badge (--badge-muted-fg on --badge-muted-bg)", () => {
      expect(
        contrastRatio(color("--badge-muted-fg"), color("--badge-muted-bg")),
        `${theme}/${accent}: --badge-muted-fg on --badge-muted-bg`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for --focus-outline against --bg-panel and --bg-elevated", () => {
      const outline = color("--focus-outline");
      for (const surface of ["--bg-panel", "--bg-elevated"] as const) {
        expect(
          contrastRatio(outline, color(surface)),
          `${theme}/${accent}: --focus-outline on ${surface}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      }
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for --focus-outline-on-accent against --bubble-out", () => {
      expect(
        contrastRatio(color("--focus-outline-on-accent"), color("--bubble-out")),
        `${theme}/${accent}: --focus-outline-on-accent on --bubble-out`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
    });

    it("meets >= 3:1 (WCAG 2.2 SC 1.4.11) for --pending-outline against --bg-canvas and --bg-app", () => {
      const pendingOutline = color("--pending-outline");
      expect(pendingOutline.a, `${theme}/${accent}: --pending-outline must be opaque`).toBe(1);
      for (const surface of ["--bg-canvas", "--bg-app"] as const) {
        expect(
          contrastRatio(pendingOutline, color(surface)),
          `${theme}/${accent}: --pending-outline on ${surface}`,
        ).toBeGreaterThanOrEqual(WCAG_AA_NON_TEXT);
      }
    });

    it("meets >= 4.5:1 for outgoing bubble secondary text (--bubble-out-muted composited on --bubble-out)", () => {
      const bubbleOut = color("--bubble-out");
      expect(
        contrastRatio(color("--bubble-out-muted"), bubbleOut),
        `${theme}/${accent}: --bubble-out-muted on --bubble-out`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });

    it("meets >= 4.5:1 for outgoing mention pill (--mention-mine-fg on --mention-mine-bg over --bubble-out)", () => {
      const bubbleOut = color("--bubble-out");
      const pillBg = compositeOver(color("--mention-mine-bg"), bubbleOut);
      expect(
        contrastRatio(color("--mention-mine-fg"), pillBg),
        `${theme}/${accent}: --mention-mine-fg on --mention-mine-bg over --bubble-out`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    });
  });

  it("binds .unread.muted, focus-visible outlines, outgoing bubble metadata, and outgoing mentions to dedicated tokens", () => {
    const findRule = (selector: string) =>
      RULES.find(
        (r) =>
          r.media === null &&
          r.selector
            .split(",")
            .map(normalizeSelector)
            .includes(normalizeSelector(selector)),
      );

    const mutedBadge = findRule(".unread.muted");
    expect(mutedBadge?.declarations["background"]).toBe("var(--badge-muted-bg)");
    expect(mutedBadge?.declarations["color"]).toBe("var(--badge-muted-fg)");

    for (const sel of [
      "input.switch:focus-visible",
      ".seg-opt:has(input:focus-visible)",
      ".record-card-trigger:focus-visible",
      ".poll-act:focus-visible",
      ".poll-opt:focus-visible",
    ]) {
      const rule = findRule(sel);
      expect(rule?.declarations["outline"], `Expected ${sel} to use --focus-outline`).toContain(
        "var(--focus-outline)",
      );
    }

    for (const sel of [
      "input:focus",
      "textarea:focus",
      ".auth-field input:focus",
      ".conv-search-bar .search:focus",
      ".composer-box:focus-within",
    ]) {
      const rule = findRule(sel);
      expect(
        rule?.declarations["border-color"],
        `Expected ${sel} to use --focus-outline`,
      ).toBe("var(--focus-outline)");
    }

    for (const sel of [
      ".msg-row.mine .record-card-trigger:focus-visible",
      ".msg-row.mine .poll-act:focus-visible",
      ".msg-row.mine .poll-opt:focus-visible",
    ]) {
      const rule = findRule(sel);
      expect(
        rule?.declarations["outline"],
        `Expected ${sel} to use --focus-outline-on-accent`,
      ).toMatch(/var\(--focus-outline-on-accent[),]/);
    }

    // Ensure no :focus / :focus-visible / :focus-within rule falls back to button fill tokens
    for (const r of RULES) {
      if (!/:focus(?:-visible|-within)?\b/.test(r.selector)) continue;
      for (const prop of ["outline", "outline-color", "border-color"] as const) {
        const val = r.declarations[prop];
        if (!val) continue;
        expect(
          val,
          `Focus rule "${r.selector}" (${prop}) must not use button fill token`,
        ).not.toMatch(/var\(--(?:green|accent-bg)\b/);
      }
    }

    const minePollAct = findRule(".msg-row.mine .poll-act");
    expect(minePollAct?.declarations["color"]).toBe("var(--on-accent)");

    for (const sel of [
      ".msg-row.mine .edited-mark",
      ".msg-row.mine .fwd-from",
      ".msg-row.mine .bubble .muted",
      ".msg-row.mine .meeting-card-link",
    ]) {
      const rule = findRule(sel);
      expect(rule?.declarations["color"], `Expected ${sel} to use --bubble-out-muted`).toBe(
        "var(--bubble-out-muted)",
      );
    }

    const mineMention = findRule(".msg-row.mine .mt");
    expect(mineMention?.declarations["color"]).toBe("var(--mention-mine-fg)");
    expect(mineMention?.declarations["background"]).toBe("var(--mention-mine-bg)");

    const pendingBubble = findRule(".bubble.pending");
    expect(pendingBubble?.declarations["outline"]).toContain("dashed");
    expect(pendingBubble?.declarations["outline"]).toContain("var(--pending-outline)");
    expect(pendingBubble?.declarations["outline"]).not.toContain("--accent-ring");

    const dotOn = findRule(".dot.on");
    expect(dotOn?.declarations["background"]).toBe("var(--ok-fg)");

    const stepBar = findRule(".sup-step-bar");
    expect(stepBar?.declarations["background"]).toBe("var(--bg-panel)");

    const stepBarHover = findRule(".sup-step-bar.is-clickable:has(.sup-step-trigger:hover)");
    expect(stepBarHover?.declarations["background"]).toBe("var(--bg-subtle)");

    const stepBarError = findRule(".sup-step-bar.is-error");
    expect(stepBarError?.declarations["background"]).toBe("var(--danger-soft-bg)");

    const stepBarErrorHover = findRule(
      ".sup-step-bar.is-error.is-clickable:has(.sup-step-trigger:hover)",
    );
    expect(stepBarErrorHover?.declarations["background"]).toBe("var(--danger-soft-bg-hover)");

    const stepChip = findRule(".sup-step-chip");
    expect(stepChip?.declarations["background"]).toBe("var(--bg-panel)");
    expect(stepChip?.declarations["color"]).toBe("var(--accent-fg)");

    const stepErrDetail = findRule(".sup-step-item.is-error .sup-step-item-detail");
    expect(stepErrDetail?.declarations["opacity"]).toBe("1");

    const expiredChip = findRule(".reuse-chip.expired");
    expect(expiredChip?.declarations["border-style"]).toBe("dashed");
    expect(expiredChip?.declarations["opacity"]).toBeUndefined();
  });

  it("meets >= 4.5:1 for .rail-btn .badge.amber", () => {
    const amberRule = RULES.find(
      (r) => r.media === null && normalizeSelector(r.selector) === ".rail-btn .badge.amber",
    );
    expect(amberRule, "Expected .rail-btn .badge.amber rule in ChatScreen.module.css").toBeDefined();
    const bg = parseColor(amberRule!.declarations["background"]);
    const rawFg = amberRule!.declarations["color"];
    const tokens = computeThemeTokens("light", "indigo");
    const fg = parseColor(
      rawFg.startsWith("var(")
        ? resolveToken(tokens, rawFg.slice(4, -1).trim())
        : rawFg,
    );
    expect(contrastRatio(fg, bg)).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
  });

  it("keeps ThemeSetting.tsx accent preview swatches aligned with accessible --accent-bg tokens", () => {
    const swatchRegex = /v:\s*"(indigo|emerald|ocean)"[^}]*color:\s*"(#[0-9A-Fa-f]{6})"/g;
    const found = new Map<AccentMode, string>();
    for (const m of THEME_SETTING_TSX.matchAll(swatchRegex)) {
      found.set(m[1] as AccentMode, m[2].toUpperCase());
    }
    expect(found.size).toBe(3);

    for (const [accent, swatchHex] of found.entries()) {
      const tokens = computeThemeTokens("light", accent);
      const expectedBg = resolveToken(tokens, "--accent-bg").toUpperCase();
      expect(swatchHex, `ThemeSetting swatch for ${accent}`).toBe(expectedBg);
      expect(
        contrastRatio(parseColor("#FFFFFF"), parseColor(swatchHex)),
        `ThemeSetting swatch ${accent} (${swatchHex}) vs #FFFFFF`,
      ).toBeGreaterThanOrEqual(WCAG_AA_NORMAL);
    }
  });
});
