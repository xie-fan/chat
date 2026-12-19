import chatEmptyDarkUrl from "../assets/chat-empty-dark.webp";
import chatEmptyLightUrl from "../assets/chat-empty-light.webp";
import { readThemeChoice, resolveRenderedDark } from "../theme";
import { BellIcon, ChatBubbleIcon, ContactsIcon, SearchIcon } from "./icons";

export type EmptyStateVariant = "home" | "chats" | "contacts" | "search" | "requests";

function initialDarkHint(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return resolveRenderedDark(readThemeChoice(window.localStorage));
  } catch {
    return false;
  }
}

function renderVariantIcon(variant: Exclude<EmptyStateVariant, "home">) {
  switch (variant) {
    case "search":
      return <SearchIcon size={22} />;
    case "requests":
      return <BellIcon />;
    case "contacts":
      return <ContactsIcon />;
    case "chats":
    default:
      return <ChatBubbleIcon />;
  }
}

/** Empty / search-empty / chat-home illustration state. */
export default function EmptyState({
  title,
  hint,
  detail,
  variant = "chats",
  testId = "empty-state",
}: {
  title: string;
  hint?: string;
  detail?: string;
  variant?: EmptyStateVariant;
  testId?: string;
}) {
  const sub = hint ?? detail;
  if (variant === "home") {
    const preferDark = initialDarkHint();
    return (
      <div className="empty-state empty-state-home" data-testid={testId}>
        <span className="empty-art" aria-hidden="true">
          <img
            className="empty-art-img empty-art-light"
            src={chatEmptyLightUrl}
            alt=""
            width={560}
            height={420}
            decoding="async"
            {...({ fetchpriority: preferDark ? "low" : "high" } as Record<string, string>)}
            loading={preferDark ? "lazy" : undefined}
          />
          <img
            className="empty-art-img empty-art-dark"
            src={chatEmptyDarkUrl}
            alt=""
            width={560}
            height={420}
            decoding="async"
            {...({ fetchpriority: preferDark ? "high" : "low" } as Record<string, string>)}
            loading={preferDark ? undefined : "lazy"}
          />
        </span>
        <div className="empty-title">{title}</div>
        {sub && <div className="empty-hint-sm">{sub}</div>}
      </div>
    );
  }

  return (
    <div className="empty-state" data-testid={testId}>
      <span className="empty-icon" aria-hidden="true">
        {renderVariantIcon(variant)}
      </span>
      <div className="empty-title">{title}</div>
      {sub && <div className="empty-hint-sm">{sub}</div>}
    </div>
  );
}
