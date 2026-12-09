import type { ButtonHTMLAttributes, HTMLAttributes, MouseEvent, ReactNode } from "react";

export interface InteractiveRowProps extends Omit<HTMLAttributes<HTMLDivElement>, "onClick"> {
  /** Primary action triggered by clicking or pressing Enter/Space on the native button. */
  onActivate: (e: MouseEvent<HTMLButtonElement>) => void;
  /** Optional accessible name for the primary trigger when visible text alone is insufficient. */
  triggerLabel?: string;
  /** Optional disclosure state for collapsible row headers. */
  ariaExpanded?: boolean;
  /** Additional CSS class(es) applied to the primary `<button type="button">`. */
  triggerClassName?: string;
  /** Additional attributes forwarded to the primary `<button type="button">`. */
  triggerProps?: Omit<
    ButtonHTMLAttributes<HTMLButtonElement>,
    "type" | "onClick" | "aria-label" | "aria-expanded" | "className"
  > & { "data-testid"?: string };
  /** Secondary interactive controls rendered as siblings outside the primary button. */
  actions?: ReactNode;
  /** Primary row content rendered inside the native `<button type="button">`. */
  children: ReactNode;
}

/**
 * Accessible composite row pairing a native `<button type="button">` primary trigger
 * with an optional sibling `actions` slot so interactive controls are never nested
 * inside another button (WCAG 2.2 SC 2.1.1 / SC 4.1.2).
 */
export default function InteractiveRow({
  onActivate,
  triggerLabel,
  ariaExpanded,
  triggerClassName,
  triggerProps,
  actions,
  className,
  children,
  ...rowProps
}: InteractiveRowProps) {
  return (
    <div {...rowProps} className={className ? `interactive-row ${className}` : "interactive-row"}>
      <button
        {...triggerProps}
        type="button"
        className={
          triggerClassName
            ? `interactive-row-trigger ${triggerClassName}`
            : "interactive-row-trigger"
        }
        aria-label={triggerLabel}
        aria-expanded={ariaExpanded}
        onClick={onActivate}
      >
        {children}
      </button>
      {actions}
    </div>
  );
}
