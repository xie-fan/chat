// @vitest-environment happy-dom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { admin, ApiError, clearSession, saveSession, setServer } from "../../api";
import { resetSessionState, setState } from "../../store";
import type { AdminModelView, AdminProviderView, AdminUserView, UserPublic } from "../../types";
import { adminPersonalAgentApi } from "./personalAgentAdminApi";
import AdminModelsPanel from "./AdminModelsPanel";

vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);

const adminUser: UserPublic = {
  id: "u-admin",
  username: "admin",
  display_name: "Admin",
  role: "admin",
  last_seen_at: null,
};

const provider1: AdminProviderView = {
  id: "p-1",
  name: "OpenAI 兼容网关",
  protocol: "openai_chat",
  base_url: "https://gateway.example.com/v1",
  has_api_key: true,
  enabled: true,
  extra_config: {},
  created_at: "2027-01-01T00:00:00Z",
  updated_at: "2027-01-01T00:00:00Z",
};

const model1: AdminModelView = {
  id: "m-1",
  provider_id: "p-1",
  provider_name: "OpenAI 兼容网关",
  provider_protocol: "openai_chat",
  provider_enabled: true,
  has_api_key: true,
  model_id: "gpt-5.4",
  display_name: "GPT-5.4",
  model_kind: "llm",
  protocol: "openai_chat",
  capabilities: { vision: true, tools: true, streaming: true, thinking: false, audio_input: false },
  context_limit: 128000,
  max_output_tokens: 8192,
  enabled: true,
  created_at: "2027-01-01T00:00:00Z",
  updated_at: "2027-01-01T00:00:00Z",
};

const model2: AdminModelView = {
  ...model1,
  id: "m-2",
  model_id: "whisper-large-v3",
  display_name: "Whisper v3",
  model_kind: "stt",
  protocol: "openai_stt",
  capabilities: { vision: false, tools: false, streaming: false, thinking: false, audio_input: true },
  context_limit: 0,
  max_output_tokens: 0,
};

const usersFixture: AdminUserView[] = [
  {
    id: "u-a",
    username: "alice",
    display_name: "Alice",
    role: "user",
    disabled_at: null,
    last_seen_at: null,
    created_at: "2027-01-01T00:00:00Z",
    online: true,
  },
  {
    id: "u-b",
    username: "bob",
    display_name: "Bob",
    role: "user",
    disabled_at: null,
    last_seen_at: null,
    created_at: "2027-01-01T00:00:00Z",
    online: false,
  },
];

let container: HTMLDivElement;
let root: Root;

function setInputValue(el: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement, value: string) {
  const proto =
    el instanceof HTMLTextAreaElement
      ? HTMLTextAreaElement.prototype
      : el instanceof HTMLSelectElement
        ? HTMLSelectElement.prototype
        : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
  setter?.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
  el.dispatchEvent(new Event("change", { bubbles: true }));
}

beforeEach(async () => {
  localStorage.clear();
  sessionStorage.clear();
  setServer("https://pa-admin.example");
  await saveSession({
    access_token: "tok-adm",
    refresh_token: "ref-adm",
    access_expires_in: 3600,
    user: adminUser,
  });
  setState(resetSessionState());
  setState({ me: adminUser });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  clearSession();
  setState(resetSessionState());
  vi.restoreAllMocks();
});

describe("AdminModelsPanel", () => {
  it("never prefills or persists provider API keys, clears draft on leave, and supports explicit clear_api_key", async () => {
    vi.spyOn(adminPersonalAgentApi, "listProviders").mockResolvedValue([provider1]);
    vi.spyOn(adminPersonalAgentApi, "listModels").mockResolvedValue([model1]);
    vi.spyOn(admin, "users").mockResolvedValue(usersFixture);
    const updateSpy = vi
      .spyOn(adminPersonalAgentApi, "updateProvider")
      .mockResolvedValue({ ...provider1, has_api_key: false });

    await act(async () => {
      root.render(<AdminModelsPanel />);
    });

    const editBtn = container.querySelector<HTMLButtonElement>(
      `[data-testid="provider-row-${provider1.id}"] button`,
    )!;
    await act(async () => {
      editBtn.click();
    });

    const keyInput = container.querySelector<HTMLInputElement>("#am-prov-key")!;
    expect(keyInput.value).toBe("");
    expect(keyInput.type).toBe("password");

    // 输入敏感草稿后取消离开，草稿立即销毁且不写入本地存储
    await act(async () => {
      setInputValue(keyInput, "sk-never-persist-12345");
    });
    expect(JSON.stringify(localStorage)).not.toContain("sk-never-persist");
    expect(JSON.stringify(sessionStorage)).not.toContain("sk-never-persist");

    const cancelBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "取消",
    )!;
    await act(async () => {
      cancelBtn.click();
    });

    // 重新打开编辑：输入框必须为空
    await act(async () => {
      editBtn.click();
    });
    expect(container.querySelector<HTMLInputElement>("#am-prov-key")!.value).toBe("");

    // 勾选「清除已保存的 API 密钥」并提交 -> 发送 clear_api_key: true 且不含 api_key
    const clearBox = [...container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')].find(
      (cb) => cb.parentElement?.textContent?.includes("清除已保存的 API 密钥"),
    )!;
    await act(async () => {
      clearBox.click();
    });
    expect(container.querySelector<HTMLInputElement>("#am-prov-key")!.disabled).toBe(true);

    const form = container.querySelector<HTMLFormElement>('[data-testid="admin-provider-modal"] form')!;
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(updateSpy).toHaveBeenCalledTimes(1);
    const [, body] = updateSpy.mock.calls[0];
    expect(body.clear_api_key).toBe(true);
    expect("api_key" in body).toBe(false);
  });

  it("handles user multi-model grants with stale user switch guard and atomic replace", async () => {
    vi.spyOn(adminPersonalAgentApi, "listProviders").mockResolvedValue([provider1]);
    vi.spyOn(adminPersonalAgentApi, "listModels").mockResolvedValue([model1, model2]);
    const usersSpy = vi.spyOn(admin, "users").mockResolvedValue(usersFixture);

    let resolveAlice!: (v: { user_id: string; model_ids: string[]; models: AdminModelView[] }) => void;
    const alicePending = new Promise<{ user_id: string; model_ids: string[]; models: AdminModelView[] }>(
      (r) => {
        resolveAlice = r;
      },
    );
    vi.spyOn(adminPersonalAgentApi, "getUserGrants").mockImplementation(async (uid) => {
      if (uid === "u-a") return alicePending;
      return { user_id: "u-b", model_ids: [model2.id], models: [model2] };
    });
    const replaceSpy = vi
      .spyOn(adminPersonalAgentApi, "replaceUserGrants")
      .mockResolvedValue({ user_id: "u-b", model_ids: [model1.id, model2.id], models: [model1, model2] });

    await act(async () => {
      root.render(<AdminModelsPanel />);
    });

    expect(usersSpy).toHaveBeenCalledWith("", 0, { humanOnly: true });
    const userButtons = container.querySelectorAll<HTMLButtonElement>('[role="option"]');
    expect(userButtons).toHaveLength(2);

    // 先点 Alice（响应挂起），迅速改点 Bob（立刻返回）
    await act(async () => {
      userButtons[0].click();
    });
    await act(async () => {
      userButtons[1].click();
    });

    // Alice 的陈旧响应到达后不得覆盖 Bob 的勾选
    await act(async () => {
      resolveAlice({ user_id: "u-a", model_ids: [model1.id], models: [model1] });
      await Promise.resolve();
    });

    const editor = container.querySelector('[data-testid="admin-grant-editor"]')!;
    const checkboxes = editor.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(checkboxes[0].checked).toBe(false);
    expect(checkboxes[1].checked).toBe(true);

    // 勾选 model1 并保存授权 -> 一次 PUT 原子更新两项
    await act(async () => {
      checkboxes[0].click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="am-save-grants"]')!.click();
    });
    expect(replaceSpy).toHaveBeenCalledTimes(1);
    expect(replaceSpy.mock.calls[0][0]).toBe("u-b");
    expect(new Set(replaceSpy.mock.calls[0][1])).toEqual(new Set([model1.id, model2.id]));
  });

  it("blocks non-admin access and gracefully reports old server 404", async () => {
    setState({ me: { ...adminUser, role: "user" } });
    await act(async () => {
      root.render(<AdminModelsPanel />);
    });
    expect(container.textContent).toContain("仅管理员可维护");

    vi.spyOn(adminPersonalAgentApi, "listProviders").mockRejectedValue(
      new ApiError(404, "unknown_api", { code: "unknown_api", hasErrorField: true }),
    );
    vi.spyOn(adminPersonalAgentApi, "listModels").mockResolvedValue([]);
    vi.spyOn(admin, "users").mockResolvedValue([]);
    await act(async () => {
      setState({ me: adminUser });
    });
    expect(container.querySelector('[data-testid="admin-models-unsupported"]')).not.toBeNull();
  });

  it("enforces model protocol family rules and prevents double-click on provider toggle", async () => {
    const geminiProv: AdminProviderView = {
      ...provider1,
      id: "p-gem",
      name: "Gemini Relay",
      protocol: "gemini",
    };
    vi.spyOn(adminPersonalAgentApi, "listProviders").mockResolvedValue([provider1, geminiProv]);
    vi.spyOn(adminPersonalAgentApi, "listModels").mockResolvedValue([]);
    vi.spyOn(admin, "users").mockResolvedValue([]);

    let resolveToggle!: (v: AdminProviderView) => void;
    const togglePending = new Promise<AdminProviderView>((r) => {
      resolveToggle = r;
    });
    const toggleSpy = vi
      .spyOn(adminPersonalAgentApi, "updateProvider")
      .mockReturnValue(togglePending);
    const createModelSpy = vi
      .spyOn(adminPersonalAgentApi, "createModel")
      .mockResolvedValue({ ...model2, id: "m-new", provider_id: "p-1" });

    await act(async () => {
      root.render(<AdminModelsPanel />);
    });

    // 连续双击供应商启停开关只发一次请求
    const sw = container.querySelector<HTMLInputElement>(
      `[data-testid="provider-row-${provider1.id}"] input[role="switch"]`,
    )!;
    await act(async () => {
      sw.click();
      sw.click();
    });
    expect(toggleSpy).toHaveBeenCalledTimes(1);
    expect(sw.disabled).toBe(true);
    await act(async () => {
      resolveToggle({ ...provider1, enabled: false });
      await Promise.resolve();
    });
    expect(sw.disabled).toBe(false);

    // 打开创建模型弹窗：OpenAI 家族切 STT 自动锁定 openai_stt，切 Gemini 供应商锁定 gemini
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="am-add-model"]')!.click();
    });
    const provSel = container.querySelector<HTMLSelectElement>("#am-model-provider")!;
    const kindSel = container.querySelector<HTMLSelectElement>("#am-model-kind")!;
    const protoSel = container.querySelector<HTMLSelectElement>("#am-model-proto")!;

    await act(async () => {
      setInputValue(kindSel, "stt");
    });
    expect([...protoSel.options].map((o) => o.value)).toEqual(["openai_stt"]);

    await act(async () => {
      setInputValue(provSel, geminiProv.id);
    });
    expect([...protoSel.options].map((o) => o.value)).toEqual(["gemini"]);

    await act(async () => {
      setInputValue(provSel, provider1.id);
      setInputValue(container.querySelector<HTMLInputElement>("#am-model-id")!, "whisper-v3");
    });
    const form = container.querySelector<HTMLFormElement>('[data-testid="admin-model-modal"] form')!;
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(createModelSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        provider_id: provider1.id,
        model_id: "whisper-v3",
        model_kind: "stt",
        protocol: "openai_stt",
      }),
    );
  });
});
