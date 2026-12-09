// @vitest-environment happy-dom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetSessionState, setState } from "../store";
import type { AcpHost, ConversationView, UserPublic } from "../types";
import FilePreview from "./FilePreview";
import { DialogHost, confirmDialog, dismissAllDialogs } from "./Modal";
import ModalDialog from "./ModalDialog";
import ForwardModal from "./chat/ForwardModal";
import NewGroupModal from "./chat/NewGroupModal";
import NewPollModal from "./chat/NewPollModal";
import AccountSwitcherCard from "./me/AccountSwitcherCard";
import HostGrantsModal from "./supervisor/HostGrantsModal";

vi.mock("../api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api")>()),
  currentAccountId: () => "active-account",
  savedAccounts: () => [
    {
      id: "active-account",
      serverUrl: "https://chat.example.com",
      user: { id: "u1", username: "alice", display_name: "Alice" },
    },
  ],
  listServers: () => [],
  getServer: () => "https://chat.example.com",
  acp: {
    listGrants: vi.fn(async () => []),
    upsertGrant: vi.fn(),
    deleteGrant: vi.fn(),
  },
}));

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLDivElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
  Object.defineProperty(window, "innerWidth", { configurable: true, writable: true, value: 1280 });
  Object.defineProperty(window, "innerHeight", { configurable: true, writable: true, value: 800 });
});

afterEach(() => {
  act(() => dismissAllDialogs());
  act(() => root.unmount());
  host.remove();
  setState(resetSessionState());
  vi.restoreAllMocks();
});

const pressEsc = () =>
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  });

describe("ModalDialog primitive and migrated modals", () => {
  it("calls showModal(), exposes accessible name, dismisses on Escape, and restores focus (guarding disconnected triggers)", () => {
    const showModalSpy = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const onClose = vi.fn();

    function Harness() {
      const [open, setOpen] = useState(false);
      const [showTrigger, setShowTrigger] = useState(true);
      return (
        <div>
          {showTrigger && (
            <button
              type="button"
              data-testid="open-trigger"
              onClick={() => setOpen(true)}
            >
              打开
            </button>
          )}
          <button
            type="button"
            data-testid="remove-trigger"
            onClick={() => setShowTrigger(false)}
          >
            移除触发器
          </button>
          {open && (
            <ModalDialog
              label="测试对话框"
              data-testid="sample-dialog"
              onClose={() => {
                onClose();
                setOpen(false);
              }}
            >
              <div className="modal">
                <button type="button" data-testid="inside-btn">
                  内部按钮
                </button>
              </div>
            </ModalDialog>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const trigger = host.querySelector<HTMLButtonElement>('[data-testid="open-trigger"]')!;
    act(() => {
      trigger.focus();
      trigger.click();
    });

    const dlg = host.querySelector<HTMLDialogElement>('[data-testid="sample-dialog"]')!;
    expect(dlg).toBeTruthy();
    expect(dlg.tagName).toBe("DIALOG");
    expect(dlg.open).toBe(true);
    expect(dlg.getAttribute("aria-label")).toBe("测试对话框");
    expect(showModalSpy).toHaveBeenCalled();

    pressEsc();
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(host.querySelector('[data-testid="sample-dialog"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);

    // Re-open, then disconnect the trigger before closing — should not throw
    act(() => {
      trigger.focus();
      trigger.click();
    });
    const removeBtn = host.querySelector<HTMLButtonElement>('[data-testid="remove-trigger"]')!;
    act(() => removeBtn.click());
    expect(host.querySelector('[data-testid="open-trigger"]')).toBeNull();
    expect(() => pressEsc()).not.toThrow();
    expect(host.querySelector('[data-testid="sample-dialog"]')).toBeNull();
  });

  it("ForwardModal, NewGroupModal, NewPollModal, and HostGrantsModal render native <dialog> with aria-labelledby and dismiss on Escape", async () => {
    const conv: ConversationView = {
      id: "c1",
      kind: "self",
      name: "文件传输助手",
      owner_id: "u1",
      peer: null,
      member_count: 1,
      last_message: null,
      unread_count: 0,
      has_mention: false,
      last_seq: 0,
      created_at: "2026-01-01T00:00:00Z",
    };
    const me: UserPublic = {
      id: "u1",
      username: "alice",
      display_name: "Alice",
      role: "user",
      last_seen_at: null,
    };
    const fakeHost: AcpHost = {
      id: "h1",
      name: "dev-box",
      online: true,
      my_role: "owner",
      agents: [],
    } as unknown as AcpHost;

    setState({ me, conversations: [conv], friends: [] });

    const cases: Array<{
      name: string;
      expectedHeading: string;
      render: (onClose: () => void) => JSX.Element;
    }> = [
      {
        name: "ForwardModal",
        expectedHeading: "转发消息",
        render: (onClose) => (
          <ForwardModal
            submit={{ title: "转发消息", run: async () => {} }}
            onClose={onClose}
          />
        ),
      },
      {
        name: "NewGroupModal",
        expectedHeading: "发起群聊",
        render: (onClose) => <NewGroupModal onClose={onClose} />,
      },
      {
        name: "NewPollModal",
        expectedHeading: "发起投票",
        render: (onClose) => <NewPollModal convId="c1" onClose={onClose} />,
      },
      {
        name: "HostGrantsModal",
        expectedHeading: "团队授权 · @dev-box",
        render: (onClose) => <HostGrantsModal host={fakeHost} onClose={onClose} />,
      },
    ];

    for (const c of cases) {
      const trigger = document.createElement("button");
      trigger.textContent = c.name;
      document.body.appendChild(trigger);
      trigger.focus();

      let closed = false;
      function Wrapper() {
        const [open, setOpen] = useState(true);
        return open ? c.render(() => {
          closed = true;
          setOpen(false);
        }) : null;
      }

      await act(async () => {
        root.render(<Wrapper />);
      });

      const dlg = host.querySelector("dialog") as HTMLDialogElement | null;
      expect(dlg, `${c.name} should render <dialog>`).toBeTruthy();
      expect(dlg!.open).toBe(true);
      const labelledBy = dlg!.getAttribute("aria-labelledby");
      expect(labelledBy, `${c.name} should have aria-labelledby`).toBeTruthy();
      const heading = document.getElementById(labelledBy!);
      expect(heading?.textContent).toBe(c.expectedHeading);

      pressEsc();
      expect(closed, `${c.name} should close on Escape`).toBe(true);
      expect(host.querySelector("dialog")).toBeNull();
      expect(document.activeElement).toBe(trigger);

      trigger.remove();
    }
  });

  it("AccountSwitcherCard add-account modal renders native <dialog>, dismisses on Escape, and restores focus", () => {
    const me: UserPublic = {
      id: "u1",
      username: "alice",
      display_name: "Alice",
      role: "user",
      last_seen_at: null,
    };
    setState({ me });
    act(() => root.render(<AccountSwitcherCard />));

    const addBtn = Array.from(host.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("添加账号"),
    )!;
    expect(addBtn).toBeTruthy();

    act(() => {
      addBtn.focus();
      addBtn.click();
    });

    const dlg = host.querySelector("dialog") as HTMLDialogElement;
    expect(dlg).toBeTruthy();
    expect(dlg.open).toBe(true);
    const labelledBy = dlg.getAttribute("aria-labelledby");
    expect(labelledBy).toBeTruthy();
    expect(document.getElementById(labelledBy!)?.textContent).toBe("添加登录账号");

    pressEsc();
    expect(host.querySelector("dialog")).toBeNull();
    expect(document.activeElement).toBe(addBtn);
  });

  it("nested ForwardModal and DialogHost stack above FilePreview and restore focus to FilePreview on Escape", async () => {
    const showModalSpy = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    const trigger = document.createElement("button");
    trigger.textContent = "打开附件";
    document.body.appendChild(trigger);
    trigger.focus();

    function NestedHarness() {
      const [previewOpen, setPreviewOpen] = useState(true);
      const [fwdOpen, setFwdOpen] = useState(false);
      return (
        <>
          {previewOpen && (
            <FilePreview
              variant="chat"
              target={{
                kind: "local-file",
                key: "nested:readme.txt",
                file: new File(["hello"], "readme.txt", { type: "text/plain" }),
              }}
              onClose={() => setPreviewOpen(false)}
              toolbarActions={
                <>
                  <button
                    type="button"
                    data-testid="pv-open-forward"
                    onClick={() => setFwdOpen(true)}
                  >
                    转发
                  </button>
                  <button
                    type="button"
                    data-testid="pv-open-confirm"
                    onClick={() => {
                      void confirmDialog("确认操作？");
                    }}
                  >
                    确认
                  </button>
                </>
              }
            />
          )}
          {fwdOpen && (
            <ForwardModal
              submit={{ title: "转发附件", run: async () => {} }}
              onClose={() => setFwdOpen(false)}
            />
          )}
          <DialogHost />
        </>
      );
    }

    try {
      await act(async () => {
        root.render(<NestedHarness />);
      });

      const pvDialog = host.querySelector<HTMLDialogElement>('[data-testid="file-preview-modal"]')!;
      expect(pvDialog).toBeTruthy();
      expect(pvDialog.tagName).toBe("DIALOG");
      expect(pvDialog.getAttribute("aria-label")).toBe("readme.txt");

      // 1. Open ForwardModal from inside FilePreview
      const fwdBtn = host.querySelector<HTMLButtonElement>('[data-testid="pv-open-forward"]')!;
      act(() => {
        fwdBtn.focus();
        fwdBtn.click();
      });

      const dialogs = host.querySelectorAll("dialog");
      expect(dialogs.length).toBe(2);
      expect(showModalSpy).toHaveBeenCalledTimes(2);

      // Escape closes ONLY ForwardModal and restores focus to fwdBtn inside FilePreview
      pressEsc();
      expect(host.querySelectorAll("dialog").length).toBe(1);
      expect(host.querySelector('[data-testid="file-preview-modal"]')).toBeTruthy();
      expect(document.activeElement).toBe(fwdBtn);

      // 2. Open DialogHost from inside FilePreview
      const confirmBtn = host.querySelector<HTMLButtonElement>('[data-testid="pv-open-confirm"]')!;
      act(() => {
        confirmBtn.focus();
        confirmBtn.click();
      });
      expect(host.querySelector('[data-testid="modal"]')).toBeTruthy();
      expect(host.querySelectorAll("dialog").length).toBe(2);

      // Escape closes ONLY DialogHost and restores focus to confirmBtn inside FilePreview
      pressEsc();
      expect(host.querySelector('[data-testid="modal"]')).toBeNull();
      expect(host.querySelector('[data-testid="file-preview-modal"]')).toBeTruthy();
      expect(document.activeElement).toBe(confirmBtn);

      // 3. Final Escape closes FilePreview and restores focus to original trigger
      pressEsc();
      expect(host.querySelector('[data-testid="file-preview-modal"]')).toBeNull();
      expect(document.activeElement).toBe(trigger);
    } finally {
      trigger.remove();
    }
  });

  it("FilePreview mobile drawer uses native <dialog> (modal when expanded, nonModal when collapsed)", async () => {
    Object.defineProperty(window, "innerWidth", { configurable: true, writable: true, value: 390 });
    Object.defineProperty(window, "innerHeight", { configurable: true, writable: true, value: 844 });
    const showModalSpy = vi.spyOn(HTMLDialogElement.prototype, "showModal");
    let inertWhenShowCalled: boolean | null = null;
    const origShow = HTMLDialogElement.prototype.show;
    const showSpy = vi.spyOn(HTMLDialogElement.prototype, "show").mockImplementation(function (
      this: HTMLDialogElement,
    ) {
      inertWhenShowCalled = this.inert || this.hasAttribute("inert");
      return origShow.call(this);
    });
    const onClose = vi.fn();

    await act(async () => {
      root.render(
        <FilePreview
          variant="chat"
          target={{
            kind: "local-file",
            key: "mob:spec.md",
            file: new File(["# Mobile"], "spec.md", { type: "text/markdown" }),
          }}
          onClose={onClose}
        />,
      );
    });

    const drawer = host.querySelector<HTMLDialogElement>('[data-testid="pv-mobile-drawer"]')!;
    expect(drawer).toBeTruthy();
    expect(drawer.tagName).toBe("DIALOG");
    expect(drawer.getAttribute("aria-label")).toBe("spec.md");
    expect(showModalSpy).toHaveBeenCalled();

    // Collapse by clicking mask -> switches to nonModal show(), marks dialog inert, moves focus to edge pill, and ignores Escape
    const collapseBtn = host.querySelector<HTMLButtonElement>('[data-testid="pv-mobile-collapse"]')!;
    act(() => {
      collapseBtn.focus();
      collapseBtn.click();
    });
    expect(drawer.getAttribute("data-collapsed")).toBe("1");
    expect(drawer.hasAttribute("inert")).toBe(true);
    expect(drawer.inert).toBe(true);
    expect(drawer.getAttribute("aria-hidden")).toBe("true");
    expect(showSpy).toHaveBeenCalled();
    expect(inertWhenShowCalled).toBe(true);

    const pill = host.querySelector<HTMLButtonElement>('[data-testid="pv-edge-pill"]')!;
    expect(document.activeElement).toBe(pill);

    pressEsc();
    expect(onClose).not.toHaveBeenCalled();

    // Re-expand via edge pill -> removes inert, moves focus back into drawer, Escape now closes
    act(() => pill.click());
    expect(drawer.getAttribute("data-collapsed")).toBe("0");
    expect(drawer.hasAttribute("inert")).toBe(false);
    expect(drawer.inert).toBe(false);
    expect(drawer.contains(document.activeElement)).toBe(true);

    pressEsc();
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("FilePreview separates pre-close ghost-click interception from post-close state cleanup", async () => {
    // 1. Mobile drawer: ghost-click guard blocks close button & native cancel,
    //    but once native <dialog> closes (dialog.close() / Escape), onClose MUST still run
    Object.defineProperty(window, "innerWidth", { configurable: true, writable: true, value: 390 });
    Object.defineProperty(window, "innerHeight", { configurable: true, writable: true, value: 844 });
    const mobileOnClose = vi.fn();
    let ignoreClicks = true;

    await act(async () => {
      root.render(
        <FilePreview
          variant="chat"
          target={{
            kind: "local-file",
            key: "mob:guard.txt",
            file: new File(["guard"], "guard.txt", { type: "text/plain" }),
          }}
          shouldIgnoreClick={() => ignoreClicks}
          onClose={mobileOnClose}
        />,
      );
    });

    const drawer = host.querySelector<HTMLDialogElement>('[data-testid="pv-mobile-drawer"]')!;
    expect(drawer.open).toBe(true);

    // Ghost click on close button is blocked BEFORE closing
    const closeBtn = host.querySelector<HTMLButtonElement>('[data-testid="viewer-close"]')!;
    act(() => closeBtn.click());
    expect(drawer.open).toBe(true);
    expect(mobileOnClose).not.toHaveBeenCalled();

    // Cancelable native cancel event is prevented BEFORE closing during ghost-click window
    const cancelEv = new Event("cancel", { cancelable: true });
    act(() => {
      drawer.dispatchEvent(cancelEv);
    });
    expect(cancelEv.defaultPrevented).toBe(true);
    expect(drawer.open).toBe(true);
    expect(mobileOnClose).not.toHaveBeenCalled();

    // Pressing Escape immediately after touch-open (within 350ms ghost-click window) MUST NOT be blocked
    pressEsc();
    expect(drawer.open).toBe(false);
    expect(mobileOnClose).toHaveBeenCalledTimes(1);

    // 2. Desktop modal: backdrop light-dismiss is intercepted before closing,
    //    while Escape immediately after touch-open and native close still work unconditionally
    Object.defineProperty(window, "innerWidth", { configurable: true, writable: true, value: 1280 });
    Object.defineProperty(window, "innerHeight", { configurable: true, writable: true, value: 800 });
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    const desktopOnClose = vi.fn();

    await act(async () => {
      root.render(
        <FilePreview
          variant="chat"
          target={{
            kind: "local-file",
            key: "desk:guard.txt",
            file: new File(["desktop"], "guard.txt", { type: "text/plain" }),
          }}
          shouldIgnoreClick={() => ignoreClicks}
          onClose={desktopOnClose}
        />,
      );
    });

    const modal = host.querySelector<HTMLDialogElement>('[data-testid="file-preview-modal"]')!;
    expect(modal.open).toBe(true);

    // Backdrop click during ghost-click window does NOT close dialog or invoke onClose
    act(() => {
      modal.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
      modal.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(modal.open).toBe(true);
    expect(desktopOnClose).not.toHaveBeenCalled();

    // Escape within ghost-click window MUST close the modal and invoke onClose
    pressEsc();
    expect(modal.open).toBe(false);
    expect(desktopOnClose).toHaveBeenCalledTimes(1);
    ignoreClicks = false;
  });

  it("legacy WebView fallback ignores keyboard clicks inside dialog and nested child modal clicks", () => {
    const parentClose = vi.fn();
    const childClose = vi.fn();
    const insideAction = vi.fn();

    function Harness() {
      const [parentOpen, setParentOpen] = useState(true);
      const [childOpen, setChildOpen] = useState(false);
      return (
        <div>
          {parentOpen && (
            <ModalDialog
              label="父弹窗"
              data-testid="parent-dialog"
              onClose={() => {
                parentClose();
                setParentOpen(false);
              }}
            >
              <div className="modal">
                <button
                  type="button"
                  data-testid="inside-action"
                  onClick={insideAction}
                >
                  添加选项
                </button>
                <button
                  type="button"
                  data-testid="open-child"
                  onClick={() => setChildOpen(true)}
                >
                  打开子弹窗
                </button>
                {childOpen && (
                  <ModalDialog
                    label="子弹窗"
                    data-testid="child-dialog"
                    onClose={() => {
                      childClose();
                      setChildOpen(false);
                    }}
                  >
                    <div className="modal">
                      <button type="button" data-testid="child-btn">
                        子弹窗按钮
                      </button>
                    </div>
                  </ModalDialog>
                )}
              </div>
            </ModalDialog>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const parentDlg = host.querySelector<HTMLDialogElement>('[data-testid="parent-dialog"]')!;
    const rect = {
      left: 300,
      top: 180,
      right: 780,
      bottom: 620,
      width: 480,
      height: 440,
      x: 300,
      y: 180,
      toJSON: () => ({}),
    };
    vi.spyOn(parentDlg, "getBoundingClientRect").mockReturnValue(rect);

    // 1. Keyboard Enter/Space on an inside button fires synthetic click at (0, 0) with detail=0:
    //    MUST NOT be treated as backdrop click
    const insideBtn = host.querySelector<HTMLButtonElement>('[data-testid="inside-action"]')!;
    act(() => {
      insideBtn.focus();
      insideBtn.dispatchEvent(
        new MouseEvent("click", { bubbles: true, clientX: 0, clientY: 0, detail: 0 }),
      );
    });
    expect(insideAction).toHaveBeenCalledTimes(1);
    expect(parentClose).not.toHaveBeenCalled();
    expect(host.querySelector('[data-testid="parent-dialog"]')).toBeTruthy();

    // 2. Synthetic keyboard click directly on dialog with detail=0 and non-zero rect MUST NOT dismiss
    act(() => {
      parentDlg.dispatchEvent(
        new MouseEvent("click", { bubbles: true, clientX: 0, clientY: 0, detail: 0 }),
      );
    });
    expect(parentClose).not.toHaveBeenCalled();
    expect(host.querySelector('[data-testid="parent-dialog"]')).toBeTruthy();

    // 3. Open nested child dialog inside parent dialog; clicking child's backdrop MUST close ONLY child
    const openChildBtn = host.querySelector<HTMLButtonElement>('[data-testid="open-child"]')!;
    act(() => {
      openChildBtn.click();
    });
    const childDlg = host.querySelector<HTMLDialogElement>('[data-testid="child-dialog"]')!;
    expect(childDlg).toBeTruthy();
    vi.spyOn(childDlg, "getBoundingClientRect").mockReturnValue({
      ...rect,
      left: 360,
      top: 220,
      right: 720,
      bottom: 560,
      width: 360,
      height: 340,
      x: 360,
      y: 220,
    });

    act(() => {
      childDlg.dispatchEvent(
        new PointerEvent("pointerdown", { bubbles: true, button: 0, clientX: 20, clientY: 20 }),
      );
      childDlg.dispatchEvent(
        new PointerEvent("pointerup", { bubbles: true, button: 0, clientX: 20, clientY: 20 }),
      );
      childDlg.dispatchEvent(
        new MouseEvent("click", { bubbles: true, button: 0, detail: 1, clientX: 20, clientY: 20 }),
      );
    });
    expect(childClose).toHaveBeenCalledTimes(1);
    expect(host.querySelector('[data-testid="child-dialog"]')).toBeNull();
    expect(parentClose).not.toHaveBeenCalled();
    expect(host.querySelector('[data-testid="parent-dialog"]')).toBeTruthy();

    // 4. Real pointer backdrop gesture on topmost parent dialog DOES close it
    act(() => {
      parentDlg.dispatchEvent(
        new PointerEvent("pointerdown", { bubbles: true, button: 0, clientX: 20, clientY: 20 }),
      );
      parentDlg.dispatchEvent(
        new PointerEvent("pointerup", { bubbles: true, button: 0, clientX: 20, clientY: 20 }),
      );
    });
    expect(parentClose).toHaveBeenCalledTimes(1);
    expect(host.querySelector('[data-testid="parent-dialog"]')).toBeNull();
  });

  it("restores focus cleanly between nested modals and chat composer input, and respects explicit composer focus on close", () => {
    function Harness() {
      const [parentOpen, setParentOpen] = useState(false);
      const [childOpen, setChildOpen] = useState(false);
      return (
        <div>
          <textarea data-testid="chat-composer" />
          <button
            type="button"
            data-testid="open-parent"
            onClick={() => setParentOpen(true)}
          >
            打开弹窗
          </button>
          {parentOpen && (
            <ModalDialog
              label="外层弹窗"
              data-testid="outer-modal"
              onClose={() => setParentOpen(false)}
            >
              <div className="modal">
                <button
                  type="button"
                  data-testid="open-nested"
                  onClick={() => setChildOpen(true)}
                >
                  打开嵌套弹窗
                </button>
                <button
                  type="button"
                  data-testid="reply-to-composer"
                  onClick={() => {
                    const ta = host.querySelector<HTMLTextAreaElement>('[data-testid="chat-composer"]')!;
                    setParentOpen(false);
                    ta.focus();
                  }}
                >
                  回复并聚焦输入
                </button>
              </div>
            </ModalDialog>
          )}
          {childOpen && (
            <ModalDialog
              label="内层确认"
              data-testid="inner-modal"
              onClose={() => setChildOpen(false)}
            >
              <div className="modal">
                <button type="button" data-testid="inner-ok" onClick={() => setChildOpen(false)}>
                  确定
                </button>
              </div>
            </ModalDialog>
          )}
        </div>
      );
    }

    act(() => root.render(<Harness />));
    const composer = host.querySelector<HTMLTextAreaElement>('[data-testid="chat-composer"]')!;
    const openParentBtn = host.querySelector<HTMLButtonElement>('[data-testid="open-parent"]')!;

    // 1. Focus starts in composer -> open outer modal -> open inner modal -> Esc inner -> Esc outer -> back to composer
    act(() => {
      composer.focus();
      openParentBtn.click();
    });
    const openNestedBtn = host.querySelector<HTMLButtonElement>('[data-testid="open-nested"]')!;
    act(() => {
      openNestedBtn.focus();
      openNestedBtn.click();
    });
    expect(host.querySelector('[data-testid="inner-modal"]')).toBeTruthy();

    pressEsc();
    expect(host.querySelector('[data-testid="inner-modal"]')).toBeNull();
    expect(document.activeElement).toBe(openNestedBtn);

    pressEsc();
    expect(host.querySelector('[data-testid="outer-modal"]')).toBeNull();
    expect(document.activeElement).toBe(composer);

    // 2. Open outer modal from button -> click action that explicitly focuses composer and closes modal -> focus stays in composer
    act(() => {
      openParentBtn.focus();
      openParentBtn.click();
    });
    const replyBtn = host.querySelector<HTMLButtonElement>('[data-testid="reply-to-composer"]')!;
    act(() => {
      replyBtn.focus();
      replyBtn.click();
    });
    expect(host.querySelector('[data-testid="outer-modal"]')).toBeNull();
    expect(document.activeElement).toBe(composer);
  });
});
