/**
 * Resolves a space-separated class list against a Vite CSS Module dictionary.
 * Scoped module classes map to their hashed names; global utility classes pass through.
 */
export function bindStyles(styles: Record<string, string>) {
  return (classes?: string | null | false): string => {
    if (!classes) return "";
    return classes
      .split(/\s+/)
      .filter(Boolean)
      .map((name) => styles[name] ?? name)
      .join(" ");
  };
}
