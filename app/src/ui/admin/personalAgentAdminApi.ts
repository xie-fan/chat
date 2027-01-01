import { apiRequest } from "../../api";
import type {
  AdminModelView,
  AdminProviderView,
  AdminUserGrantsView,
  CreateModelReq,
  CreateProviderReq,
  UpdateModelReq,
  UpdateProviderReq,
} from "../../types";

const jsonInit = (method: string, body?: unknown): RequestInit => ({
  method,
  ...(body === undefined ? {} : { body: JSON.stringify(body) }),
});

/** 管理员个人 Agent 供应商、模型与用户授权 API（随管理后台按需分包加载）。 */
export const adminPersonalAgentApi = {
  listProviders: () => apiRequest<AdminProviderView[]>("/admin/personal-agent/providers"),
  createProvider: (body: CreateProviderReq) =>
    apiRequest<AdminProviderView>("/admin/personal-agent/providers", jsonInit("POST", body)),
  updateProvider: (id: string, body: UpdateProviderReq) =>
    apiRequest<AdminProviderView>(
      `/admin/personal-agent/providers/${encodeURIComponent(id)}`,
      jsonInit("PATCH", body),
    ),
  deleteProvider: (id: string) =>
    apiRequest<void>(`/admin/personal-agent/providers/${encodeURIComponent(id)}`, {
      method: "DELETE",
    }),

  listModels: (filter?: { provider_id?: string; model_kind?: string }) => {
    const params = new URLSearchParams();
    if (filter?.provider_id) params.set("provider_id", filter.provider_id);
    if (filter?.model_kind) params.set("model_kind", filter.model_kind);
    const qs = params.toString();
    return apiRequest<AdminModelView[]>(`/admin/personal-agent/models${qs ? `?${qs}` : ""}`);
  },
  createModel: (body: CreateModelReq) =>
    apiRequest<AdminModelView>("/admin/personal-agent/models", jsonInit("POST", body)),
  updateModel: (id: string, body: UpdateModelReq) =>
    apiRequest<AdminModelView>(
      `/admin/personal-agent/models/${encodeURIComponent(id)}`,
      jsonInit("PATCH", body),
    ),
  deleteModel: (id: string) =>
    apiRequest<void>(`/admin/personal-agent/models/${encodeURIComponent(id)}`, {
      method: "DELETE",
    }),

  getUserGrants: (userId: string) =>
    apiRequest<AdminUserGrantsView>(
      `/admin/personal-agent/users/${encodeURIComponent(userId)}/models`,
    ),
  replaceUserGrants: (userId: string, model_ids: string[]) =>
    apiRequest<AdminUserGrantsView>(
      `/admin/personal-agent/users/${encodeURIComponent(userId)}/models`,
      jsonInit("PUT", { model_ids }),
    ),
};
