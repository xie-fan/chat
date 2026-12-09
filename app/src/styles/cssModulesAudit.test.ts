import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

const APP_ROOT = process.cwd();
const UI_ROOT = path.resolve(APP_ROOT, "src/ui");
const GLOBAL_CSS_PATH = path.resolve(APP_ROOT, "src/styles/global.css");
const CRITICAL_CSS_PATH = path.resolve(APP_ROOT, "src/styles/critical.css");

function walk(dir: string, ext: string): string[] {
  const out: string[] = [];
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name);
    if (ent.isDirectory()) out.push(...walk(p, ext));
    else if (p.endsWith(ext)) out.push(p);
  }
  return out;
}

/**
 * Extracts local (non-:global) class names from top-level and nested (@media/@supports)
 * CSS selectors, skipping @keyframes blocks and declaration bodies.
 */
function extractLocalCssClasses(cssText: string): Set<string> {
  const clean = cssText
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/"[^"]*"|'[^']*'/g, '""')
    .replace(/:global\([^)]*\)/g, "");
  const local = new Set<string>();

  function parseBlock(text: string) {
    let i = 0;
    while (i < text.length) {
      let buf = "";
      while (i < text.length && text[i] !== "{" && text[i] !== ";") {
        buf += text[i++];
      }
      if (i >= text.length) break;
      if (text[i] === ";") {
        i++;
        continue;
      }
      i++; // consume '{'
      let depth = 1;
      const start = i;
      while (i < text.length && depth > 0) {
        if (text[i] === "{") depth++;
        else if (text[i] === "}") depth--;
        i++;
      }
      const inner = text.slice(start, i - 1);
      const header = buf.trim();
      if (header.startsWith("@keyframes") || header.startsWith("@-webkit-keyframes")) {
        continue;
      }
      if (header.startsWith("@")) {
        parseBlock(inner);
      } else {
        for (const m of header.matchAll(/\.([A-Za-z_-][A-Za-z0-9_-]*)/g)) {
          local.add(m[1]);
        }
      }
    }
  }

  parseBlock(clean);
  return local;
}

/**
 * Extracts static class tokens from a cx(...) call expression, properly handling
 * nested quotes inside template literal ${...} expressions (e.g. `foo${cond ? " on" : ""}`).
 */
function extractCxStaticTokens(callExpr: string): string[] {
  const tokens: string[] = [];
  let i = 0;
  while (i < callExpr.length) {
    const ch = callExpr[i];
    if (ch === '"' || ch === "'") {
      // Skip string literals that are comparison operands (e.g. s.tab === "contacts" ? " on" : "")
      const before = callExpr.slice(0, i).trimEnd();
      const isComparisonOperand = /(?:===|!==|==|!=|\.includes\()$|\b(?:in)\b$/.test(before);
      const quote = ch;
      let buf = "";
      i++;
      while (i < callExpr.length && callExpr[i] !== quote) {
        if (callExpr[i] === "\\") i++;
        buf += callExpr[i++] ?? "";
      }
      i++; // closing quote
      if (!isComparisonOperand) {
        for (const tok of buf.split(/\s+/).filter(Boolean)) {
          tokens.push(tok);
        }
      }
    } else if (ch === "`") {
      let buf = "";
      i++;
      while (i < callExpr.length && callExpr[i] !== "`") {
        if (callExpr[i] === "\\") {
          buf += callExpr[i + 1] ?? "";
          i += 2;
          continue;
        }
        if (callExpr[i] === "$" && callExpr[i + 1] === "{") {
          // Flush current static text before ${...}, skipping trailing dynamic prefix like "sup-role-"
          const parts = buf.split(/\s+/);
          for (let p = 0; p < parts.length; p++) {
            const tok = parts[p];
            if (!tok) continue;
            // If this is the last token right before ${ and ends with '-', it's a dynamic prefix
            if (p === parts.length - 1 && tok.endsWith("-")) continue;
            tokens.push(tok);
          }
          buf = "";
          // Parse inside ${...} recursively for nested string literals (e.g. ? " on" : "")
          i += 2;
          let depth = 1;
          const exprStart = i;
          while (i < callExpr.length && depth > 0) {
            if (callExpr[i] === "{") depth++;
            else if (callExpr[i] === "}") depth--;
            i++;
          }
          const innerExpr = callExpr.slice(exprStart, i - 1);
          tokens.push(...extractCxStaticTokens(innerExpr));
          continue;
        }
        buf += callExpr[i++];
      }
      i++; // closing backtick
      for (const tok of buf.split(/\s+/).filter(Boolean)) {
        tokens.push(tok);
      }
    } else {
      i++;
    }
  }
  return tokens;
}

describe("CSS Modules static integrity audit", () => {
  const globalClasses = new Set<string>([
    ...extractLocalCssClasses(fs.readFileSync(GLOBAL_CSS_PATH, "utf8")),
    ...extractLocalCssClasses(fs.readFileSync(CRITICAL_CSS_PATH, "utf8")),
  ]);

  const moduleFiles = walk(UI_ROOT, ".module.css");
  const moduleClassesMap = new Map<string, Set<string>>();
  const classOwners = new Map<string, string[]>();

  for (const mf of moduleFiles) {
    const abs = path.resolve(mf);
    const rel = path.relative(APP_ROOT, abs);
    const classes = extractLocalCssClasses(fs.readFileSync(abs, "utf8"));
    moduleClassesMap.set(abs, classes);
    for (const c of classes) {
      const list = classOwners.get(c) ?? [];
      list.push(rel);
      classOwners.set(c, list);
    }
  }

  const tsxFiles = walk(UI_ROOT, ".tsx").filter((f) => !f.endsWith(".test.tsx"));

  it("ensures every cx(...) class token resolves in the file's imported CSS Module or global/critical CSS (no cross-module mismatches)", () => {
    const violations: string[] = [];

    for (const tf of tsxFiles) {
      const src = fs.readFileSync(tf, "utf8");
      const impMatch = src.match(/import\s+\w+\s+from\s+["']([^"']+\.module\.css)["']/);
      if (!impMatch) continue;
      const modAbs = path.resolve(path.dirname(tf), impMatch[1]);
      const modClasses = moduleClassesMap.get(modAbs) ?? new Set<string>();
      const relTsx = path.relative(APP_ROOT, tf);

      let idx = 0;
      while ((idx = src.indexOf("cx(", idx)) !== -1) {
        if (idx > 0 && /[A-Za-z0-9_$]/.test(src[idx - 1])) {
          idx += 3;
          continue;
        }
        let i = idx + 3;
        let depth = 1;
        while (i < src.length && depth > 0) {
          if (src[i] === "(") depth++;
          else if (src[i] === ")") depth--;
          i++;
        }
        const callBody = src.slice(idx + 3, i - 1);
        const lineNo = src.slice(0, idx).split("\n").length;

        for (const tok of extractCxStaticTokens(callBody)) {
          if (modClasses.has(tok) || globalClasses.has(tok)) continue;
          const owners = classOwners.get(tok);
          if (owners && owners.length > 0) {
            violations.push(
              `${relTsx}:${lineNo} passes "${tok}" to cx() using ${impMatch[1]}, but ".${tok}" is only defined in ${owners.join(", ")}`,
            );
          }
        }
        idx = i;
      }
    }

    expect(violations).toEqual([]);
  });

  it("ensures no *.module.css selector references a local class owned by a different CSS Module", () => {
    const modUsedIdentifiers = new Map<string, Set<string>>();
    for (const mf of moduleFiles) {
      modUsedIdentifiers.set(path.resolve(mf), new Set<string>());
    }
    for (const tf of tsxFiles) {
      const src = fs.readFileSync(tf, "utf8");
      const impMatch = src.match(/import\s+\w+\s+from\s+["']([^"']+\.module\.css)["']/);
      if (!impMatch) continue;
      const modAbs = path.resolve(path.dirname(tf), impMatch[1]);
      const used = modUsedIdentifiers.get(modAbs);
      if (!used) continue;
      for (const m of src.matchAll(/[A-Za-z_-][A-Za-z0-9_-]*/g)) {
        used.add(m[0]);
      }
    }

    const violations: string[] = [];
    for (const mf of moduleFiles) {
      const abs = path.resolve(mf);
      const rel = path.relative(APP_ROOT, abs);
      const classes = moduleClassesMap.get(abs) ?? new Set<string>();
      const used = modUsedIdentifiers.get(abs) ?? new Set<string>();
      for (const c of classes) {
        if (used.has(c)) continue;
        const otherOwners = (classOwners.get(c) ?? []).filter((o) => path.resolve(APP_ROOT, o) !== abs);
        if (otherOwners.length > 0) {
          violations.push(
            `${rel} defines/references local selector ".${c}" which is unused by its importers and owned by ${otherOwners.join(", ")}`,
          );
        }
      }
    }

    expect(violations).toEqual([]);
  });

  it("ensures DOM selector queries in src/ui/ do not query CSS-Module-hashed class names", () => {
    const violations: string[] = [];
    const uiSourceFiles = [
      ...walk(UI_ROOT, ".tsx"),
      ...walk(UI_ROOT, ".ts"),
    ].filter((f) => !f.endsWith(".test.tsx") && !f.endsWith(".test.ts"));

    for (const sf of uiSourceFiles) {
      const src = fs.readFileSync(sf, "utf8");
      const rel = path.relative(APP_ROOT, sf);
      for (const m of src.matchAll(/\b(?:closest|querySelector|querySelectorAll|matches)\(\s*(["'`])([^"'`]+)\1/g)) {
        const selector = m[2];
        const lineNo = src.slice(0, m.index).split("\n").length;
        for (const cm of selector.matchAll(/\.([A-Za-z_-][A-Za-z0-9_-]*)/g)) {
          const cls = cm[1];
          const owners = classOwners.get(cls);
          if (owners && owners.length > 0 && !globalClasses.has(cls)) {
            violations.push(
              `${rel}:${lineNo} queries ".${cls}" in ${m[0]}, which is hashed in ${owners.join(", ")} (use a data-* attribute instead)`,
            );
          }
        }
      }
    }

    expect(violations).toEqual([]);
  });
});
