// @vitest-environment happy-dom
import { act, StrictMode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ApiError,
  clearSession,
  personalAgentApi,
  resetPersonalAgentUnsupported,
  saveSession,
  setServer,
} from "../../api";
import * as avatarMod from "../../avatar";
import {
  getState,
  personalAgentAccountKeyOf,
  resetSessionState,
  setState,
} from "../../store";
import type { PersonalAgentView, UpdatePersonalAgentReq, UserModelView, UserPublic } from "../../types";
import { applyPersonalAgentView, stopWs } from "../../ws";
import PersonalAgentSettings, {
  resetPersonalAgentModelsCacheForTest,
} from "./PersonalAgentSettings";

vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);

const me: UserPublic = {
  id: "u-owner",
  username: "owner",
  display_name: "Owner",
  role: "user",
  last_seen_at: null,
};

const llm1: UserModelView = {
  id: "m-llm-1",
  provider_id: "p-1",
  provider_name: "Gemini Relay",
  model_id: "gemini-2.5-pro",
  display_name: "Gemini 2.5 Pro",
  model_kind: "llm",
  protocol: "gemini",
  capabilities: { vision: true, tools: true, streaming: true, thinking: true, audio_input: false },
  context_limit: 1000000,
  max_output_tokens: 65536,
};

const llm2: UserModelView = {
  id: "m-llm-2",
  provider_id: "p-2",
  provider_name: "OpenAI Gateway",
  model_id: "gpt-5.4-enterprise-long-model-identifier-001",
  display_name: "GPT-5.4",
  model_kind: "llm",
  protocol: "openai_responses",
  capabilities: { vision: true, tools: true, streaming: true, thinking: false, audio_input: false },
  context_limit: 256000,
  max_output_tokens: 16384,
};

const stt1: UserModelView = {
  id: "m-stt-1",
  provider_id: "p-2",
  provider_name: "OpenAI Gateway",
  model_id: "whisper-large-v3",
  display_name: "Whisper Large v3",
  model_kind: "stt",
  protocol: "openai_stt",
  capabilities: { vision: false, tools: false, streaming: false, thinking: false, audio_input: true },
  context_limit: 0,
  max_output_tokens: 0,
};

function makeView(overrides: Partial<PersonalAgentView> = {}): PersonalAgentView {
  return {
    enabled: true,
    agent_user_id: "pa-user-1",
    dm_id: "pa-dm-1",
    username: "pa_abcdef0123456789",
    display_name: "个人 Agent",
    persona: "简洁回复",
    default_harness: "auto",
    has_avatar: false,
    avatar_version: 0,
    primary_model_id: llm1.id,
    summary_model_id: null,
    summary_follows_primary: true,
    effective_summary_model_id: llm1.id,
    stt_model_id: stt1.id,
    updated_at: "2027-01-01T00:00:01Z",
    ...overrides,
  };
}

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
  resetPersonalAgentUnsupported();
  resetPersonalAgentModelsCacheForTest();
  setServer("https://pa-ui.example");
  await saveSession({
    access_token: "tok",
    refresh_token: "ref",
    access_expires_in: 3600,
    user: me,
  });
  setState(resetSessionState());
  setState({ me, wsReady: true });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  stopWs();
  clearSession();
  setState(resetSessionState());
  resetPersonalAgentUnsupported();
  resetPersonalAgentModelsCacheForTest();
  vi.restoreAllMocks();
});

describe("PersonalAgentSettings", () => {
  it("enables personal agent, opens unique DM, and disables/re-enables reusing same IDs", async () => {
    const unprovisioned = makeView({
      enabled: false,
      agent_user_id: null,
      dm_id: null,
      username: null,
      primary_model_id: null,
      effective_summary_model_id: null,
      stt_model_id: null,
      updated_at: null,
    });
    const enabledView = makeView({ enabled: true, dm_id: "pa-dm-unique", agent_user_id: "pa-u-unique" });
    const disabledView = makeView({ enabled: false, dm_id: "pa-dm-unique", agent_user_id: "pa-u-unique" });

    vi.spyOn(personalAgentApi, "get").mockResolvedValue(unprovisioned);
    vi.spyOn(personalAgentApi, "models").mockResolvedValue([llm1, stt1]);
    const updateSpy = vi
      .spyOn(personalAgentApi, "update")
      .mockResolvedValueOnce(enabledView)
      .mockResolvedValueOnce(disabledView)
      .mockResolvedValueOnce(enabledView);

    await act(async () => {
      root.render(<PersonalAgentSettings />);
    });

    const toggle = container.querySelector<HTMLInputElement>('input[role="switch"]')!;
    expect(toggle.checked).toBe(false);
    expect(container.querySelector('[data-testid="pa-open-dm"]')).toBeNull();

    // 首次启用仅发送 { enabled: true }
    await act(async () => {
      toggle.click();
    });
    expect(updateSpy).toHaveBeenNthCalledWith(1, { enabled: true });
    expect(toggle.checked).toBe(true);

    // 打开唯一私聊
    const openBtn = container.querySelector<HTMLButtonElement>('[data-testid="pa-open-dm"]')!;
    expect(openBtn).not.toBeNull();
    setState({
      conversations: [
        {
          id: "pa-dm-unique",
          kind: "dm",
          name: null,
          owner_id: null,
          peer: { ...me, id: "pa-u-unique", username: "pa_1", display_name: "个人 Agent" },
          member_count: 2,
          last_seq: 0,
          unread_count: 0,
          has_mention: false,
          last_message: null,
          created_at: "2027-01-01T00:00:00Z",
        },
      ],
    });
    await act(async () => {
      openBtn.click();
    });
    expect(getState().tab).toBe("chats");
    expect(getState().activeConv).toBe("pa-dm-unique");

    // 停用再开复用原 dm_id
    await act(async () => {
      toggle.click();
    });
    expect(updateSpy).toHaveBeenNthCalledWith(2, { enabled: false });
    expect(container.querySelector('[data-testid="pa-open-dm"]')).toBeNull();

    await act(async () => {
      toggle.click();
    });
    expect(updateSpy).toHaveBeenNthCalledWith(3, { enabled: true });
    expect(getState().personalAgent?.dm_id).toBe("pa-dm-unique");
  });

  it("enforces PATCH semantics (omitted vs explicit null), kind-filtered model selects, and concurrent edit safety", async () => {
    const initial = makeView();
    const acctKey = personalAgentAccountKeyOf("https://pa-ui.example", me.id);
    setState({
      personalAgent: initial,
      personalAgentAccountKey: acctKey,
      personalAgentStatus: "ready",
    });
    const getSpy = vi.spyOn(personalAgentApi, "get").mockResolvedValue(initial);
    const modelsSpy = vi.spyOn(personalAgentApi, "models").mockResolvedValue([llm1, llm2, stt1]);
    const patches: UpdatePersonalAgentReq[] = [];
    vi.spyOn(personalAgentApi, "update").mockImplementation(async (body) => {
      patches.push(body);
      return {
        ...getState().personalAgent!,
        display_name: body.display_name ?? getState().personalAgent!.display_name,
        persona: body.persona ?? getState().personalAgent!.persona,
        default_harness: body.default_harness ?? getState().personalAgent!.default_harness,
        primary_model_id:
          "primary_model_id" in body ? body.primary_model_id ?? null : getState().personalAgent!.primary_model_id,
        summary_model_id:
          body.summary_follow_primary === true
            ? null
            : "summary_model_id" in body
              ? body.summary_model_id ?? null
              : getState().personalAgent!.summary_model_id,
        summary_follows_primary:
          body.summary_follow_primary !== undefined
            ? body.summary_follow_primary
            : getState().personalAgent!.summary_follows_primary,
        stt_model_id:
          "stt_model_id" in body ? body.stt_model_id ?? null : getState().personalAgent!.stt_model_id,
        updated_at: `2027-01-01T00:00:0${patches.length + 2}Z`,
      };
    });

    await act(async () => {
      root.render(
        <StrictMode>
          <PersonalAgentSettings />
        </StrictMode>,
      );
    });

    // 状态已 ready 时不重复 GET /personal-agent；StrictMode 二次挂载也只拉一次 /models
    expect(getSpy).not.toHaveBeenCalled();
    expect(modelsSpy).toHaveBeenCalledTimes(1);

    // 主模型只含 LLM，STT 只含 STT
    const primarySelect = container.querySelector<HTMLSelectElement>("#pa-primary-model")!;
    const sttSelect = container.querySelector<HTMLSelectElement>("#pa-stt-model")!;
    expect([...primarySelect.options].map((o) => o.value)).toEqual(["", llm1.id, llm2.id]);
    expect([...sttSelect.options].map((o) => o.value)).toEqual(["", stt1.id]);

    // 只改 display_name 和 default_harness -> PATCH 不包含 persona / 模型字段
    const nameInput = container.querySelector<HTMLInputElement>("#pa-display-name")!;
    const harnessSelect = container.querySelector<HTMLSelectElement>("#pa-default-harness")!;
    await act(async () => {
      setInputValue(nameInput, "工作助手");
      setInputValue(harnessSelect, "codex");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-save-btn"]')!.click();
    });
    expect(patches[0]).toEqual({ display_name: "工作助手", default_harness: "codex" });
    expect("primary_model_id" in patches[0]).toBe(false);
    expect("stt_model_id" in patches[0]).toBe(false);

    // 显式清空主模型与语音转写，并单独指定摘要模型 -> 发送显式 null
    const radios = container.querySelectorAll<HTMLInputElement>('input[name="pa-summary-mode"]');
    await act(async () => {
      setInputValue(primarySelect, "");
      setInputValue(sttSelect, "");
      radios[1].click();
    });
    const summarySelect = container.querySelector<HTMLSelectElement>(
      'select[aria-label="选择摘要与压缩模型"]',
    )!;
    await act(async () => {
      setInputValue(summarySelect, llm2.id);
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-save-btn"]')!.click();
    });
    expect(patches[1]).toEqual({
      primary_model_id: null,
      stt_model_id: null,
      summary_follow_primary: false,
      summary_model_id: llm2.id,
    });

    // 编辑 persona 期间，另一设备修改了 display_name -> display_name 自动同步，persona 不被覆盖且无误报冲突
    const personaInput = container.querySelector<HTMLTextAreaElement>("#pa-persona")!;
    await act(async () => {
      setInputValue(personaInput, "本地未保存性格");
    });
    await act(async () => {
      applyPersonalAgentView(
        {
          ...getState().personalAgent!,
          display_name: "手机端改的名",
          updated_at: "2027-01-01T00:01:00Z",
        },
        { broadcast: false },
      );
    });
    expect(nameInput.value).toBe("手机端改的名");
    expect(personaInput.value).toBe("本地未保存性格");
    expect(container.querySelector('[data-testid="pa-conflict-banner"]')).toBeNull();

    // 另一设备也修改了 persona -> 显示冲突提示且保留本地输入，可点击加载最新配置
    await act(async () => {
      applyPersonalAgentView(
        {
          ...getState().personalAgent!,
          persona: "远端性格",
          updated_at: "2027-01-01T00:02:00Z",
        },
        { broadcast: false },
      );
    });
    expect(personaInput.value).toBe("本地未保存性格");
    const banner = container.querySelector('[data-testid="pa-conflict-banner"]')!;
    expect(banner.textContent).toContain("性格与协作风格");
    await act(async () => {
      banner.querySelector<HTMLButtonElement>("button")!.click();
    });
    expect(personaInput.value).toBe("远端性格");
  });

  it("warns on revoked primary model without blocking unrelated saves, and refreshes models on 403", async () => {
    const viewWithRevoked = makeView({ primary_model_id: "m-revoked-id", stt_model_id: null });
    const acctKey = personalAgentAccountKeyOf("https://pa-ui.example", me.id);
    setState({
      personalAgent: viewWithRevoked,
      personalAgentAccountKey: acctKey,
      personalAgentStatus: "ready",
    });
    const modelsSpy = vi.spyOn(personalAgentApi, "models").mockResolvedValue([llm1]);
    const updateSpy = vi
      .spyOn(personalAgentApi, "update")
      .mockResolvedValueOnce({ ...viewWithRevoked, display_name: "仅改名" })
      .mockRejectedValueOnce(new ApiError(403, "该模型未授权给当前账号", { code: "model_not_authorized" }));

    await act(async () => {
      root.render(<PersonalAgentSettings />);
    });

    expect(container.querySelector('[data-testid="pa-primary-revoked"]')).not.toBeNull();

    // 不动失效主模型、仅修改显示名可以正常保存且不提交 primary_model_id
    await act(async () => {
      setInputValue(container.querySelector<HTMLInputElement>("#pa-display-name")!, "仅改名");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-save-btn"]')!.click();
    });
    expect(updateSpy).toHaveBeenNthCalledWith(1, { display_name: "仅改名" });

    // 选择模型保存遇到服务端 403 撤权 -> 显示明确提示并刷新可用模型列表
    await act(async () => {
      setInputValue(container.querySelector<HTMLSelectElement>("#pa-primary-model")!, llm1.id);
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-testid="pa-save-btn"]')!.click();
    });
    expect(container.textContent).toContain("未授权或已被管理员撤销");
    expect(modelsSpy).toHaveBeenCalledTimes(2);
  });

  it("uploads and removes personal agent avatar via shared AvatarUploader and updates store avatars", async () => {
    const initial = makeView({ has_avatar: false, avatar_version: 0 });
    const uploadedView = makeView({ has_avatar: true, avatar_version: 1 });
    const removedView = makeView({ has_avatar: false, avatar_version: 2 });
    const acctKey = personalAgentAccountKeyOf("https://pa-ui.example", me.id);
    setState({
      personalAgent: initial,
      personalAgentAccountKey: acctKey,
      personalAgentStatus: "ready",
    });
    vi.spyOn(personalAgentApi, "models").mockResolvedValue([llm1]);
    vi.spyOn(avatarMod, "cropAvatarFile").mockResolvedValue(new Blob(["img"], { type: "image/webp" }));
    const uploadSpy = vi.spyOn(personalAgentApi, "uploadAvatar").mockResolvedValue(uploadedView);
    const removeSpy = vi.spyOn(personalAgentApi, "removeAvatar").mockResolvedValue(removedView);
    vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:pa-preview");
    vi.spyOn(URL, "revokeObjectURL").mockImplementation(() => {});

    await act(async () => {
      root.render(<PersonalAgentSettings />);
    });

    const fileInput = container.querySelector<HTMLInputElement>('input[type="file"]')!;
    const file = new File(["fake"], "a.png", { type: "image/png" });
    Object.defineProperty(fileInput, "files", { value: [file], configurable: true });
    await act(async () => {
      fileInput.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const confirmBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "使用这张",
    )!;
    expect(confirmBtn).toBeDefined();
    await act(async () => {
      confirmBtn.click();
    });
    expect(uploadSpy).toHaveBeenCalledTimes(1);
    expect(getState().avatars[initial.agent_user_id!]).toEqual({ version: 1, has: true });

    const removeBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "移除头像",
    )!;
    expect(removeBtn).toBeDefined();
    await act(async () => {
      removeBtn.click();
    });
    expect(removeSpy).toHaveBeenCalledTimes(1);
    expect(getState().avatars[initial.agent_user_id!]).toEqual({ version: 2, has: false });
  });
});
