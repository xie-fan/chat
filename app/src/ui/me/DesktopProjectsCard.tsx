import { useMemo, useState } from "react";
import { bindStyles } from "../../styles/cx";
import type {
  DiscoveredProjectView,
  PersonalAgentDefaultHarness,
  PersonalAgentHarnessId,
  PersonalAgentProject,
} from "../../types";
import { EditIcon, PlusIcon, RefreshIcon, TrashIcon } from "../icons";
import {
  confirmDiscoveredCandidate,
  DEFAULT_HARNESS_OPTIONS,
  defaultHarnessLabel,
  HARNESS_META,
  HARNESS_ORDER,
  harnessShortLabel,
  parseAliasesInput,
  parseMultilineDirs,
  partitionProjectsForDisplay,
} from "./localHarnessMeta";
import styles from "./LocalHarnessSettings.module.css";

const cx = bindStyles(styles);

interface ProjectEditorState {
  editingId: string | null;
  name: string;
  directoriesText: string;
  aliasesText: string;
  nativeHarness: "" | PersonalAgentHarnessId;
  nativeProjectId: string;
  preferredHarness: "" | PersonalAgentDefaultHarness;
}

function emptyEditor(): ProjectEditorState {
  return {
    editingId: null,
    name: "",
    directoriesText: "",
    aliasesText: "",
    nativeHarness: "",
    nativeProjectId: "",
    preferredHarness: "",
  };
}

function editorFromProject(p: PersonalAgentProject): ProjectEditorState {
  const nh = HARNESS_ORDER.includes(p.native_harness as PersonalAgentHarnessId)
    ? (p.native_harness as PersonalAgentHarnessId)
    : "";
  const pref = DEFAULT_HARNESS_OPTIONS.some((x) => x.value === p.preferred_harness)
    ? (p.preferred_harness as PersonalAgentDefaultHarness)
    : "";
  return {
    editingId: p.id,
    name: p.name,
    directoriesText: p.directories.join("\n"),
    aliasesText: p.aliases.join(", "),
    nativeHarness: nh,
    nativeProjectId: p.native_project_id ?? "",
    preferredHarness: pref,
  };
}

export interface DesktopProjectsCardProps {
  projects: PersonalAgentProject[];
  discoveredProjects: DiscoveredProjectView[];
  discoveryActive: boolean;
  rediscoveredAt?: string;
  busy: boolean;
  onSaveProjects: (projects: PersonalAgentProject[]) => Promise<void>;
  onRediscover: () => void;
}

export default function DesktopProjectsCard({
  projects,
  discoveredProjects,
  discoveryActive,
  rediscoveredAt,
  busy,
  onSaveProjects,
  onRediscover,
}: DesktopProjectsCardProps) {
  const [editor, setEditor] = useState<ProjectEditorState | null>(null);
  const [formErr, setFormErr] = useState("");

  const { confirmedEntries, unconfirmedProjects } = useMemo(
    () => partitionProjectsForDisplay(projects),
    [projects],
  );
  const projectById = useMemo(
    () => new Map(projects.map((p) => [p.id, p])),
    [projects],
  );

  const openNew = () => {
    setFormErr("");
    setEditor(emptyEditor());
  };

  const openEdit = (p: PersonalAgentProject) => {
    setFormErr("");
    setEditor(editorFromProject(p));
  };

  const handleSubmitEditor = async () => {
    if (!editor || busy) return;
    const directories = parseMultilineDirs(editor.directoriesText);
    const nativeProjectId = editor.nativeProjectId.trim() || null;
    if (directories.length === 0 && !nativeProjectId) {
      setFormErr("请至少填写一个目录路径或原生项目 ID");
      return;
    }
    const nextItem: PersonalAgentProject = {
      id: editor.editingId ?? "",
      name: editor.name.trim(),
      aliases: parseAliasesInput(editor.aliasesText),
      directories,
      native_harness: nativeProjectId ? editor.nativeHarness || null : null,
      native_project_id: nativeProjectId,
      preferred_harness: editor.preferredHarness || null,
      source: "manual",
    };
    setFormErr("");
    const nextList = editor.editingId
      ? projects.map((p) => (p.id === editor.editingId ? nextItem : p))
      : [...projects, nextItem];
    try {
      await onSaveProjects(nextList);
      setEditor(null);
    } catch {
      // 错误已由父级横幅展示，保留表单便于修改重试
    }
  };

  const handleRemoveProject = async (targetId: string) => {
    if (busy) return;
    try {
      await onSaveProjects(projects.filter((p) => p.id !== targetId));
    } catch {
      // 错误已由父级横幅展示
    }
  };

  const handlePromoteUnconfirmed = async (target: PersonalAgentProject) => {
    if (busy) return;
    try {
      await onSaveProjects(
        projects.map((p) => (p.id === target.id ? { ...p, source: "manual" } : p)),
      );
    } catch {
      // 错误已由父级横幅展示
    }
  };

  const handleConfirmCandidate = async (candidate: DiscoveredProjectView) => {
    if (busy) return;
    const nextList = confirmDiscoveredCandidate(projects, candidate);
    try {
      await onSaveProjects(nextList);
    } catch {
      // 错误已由父级横幅展示
    }
  };

  const renderProjectCard = (p: PersonalAgentProject, compactDir = false) => (
    <div key={p.id || `${p.name}-${p.native_project_id ?? ""}`} className={cx("lh-proj-card")}>
      <div className={cx("lh-proj-head")}>
        <div className={cx("lh-proj-name")}>{p.name}</div>
        <div className={cx("lh-row-ctrl")}>
          {p.native_project_id && (
            <span className={cx("lh-pill lh-pill-accent lh-tag-mono")}>
              {p.native_harness ? `${harnessShortLabel(p.native_harness)}:` : "#"}
              {p.native_project_id}
            </span>
          )}
          <button
            type="button"
            className={cx("lh-btn-sm")}
            aria-label={`编辑项目 ${p.name}`}
            disabled={busy}
            onClick={() => openEdit(p)}
          >
            <EditIcon />
            <span>编辑</span>
          </button>
          <button
            type="button"
            className={cx("lh-btn-sm lh-btn-danger")}
            aria-label={`移除项目 ${p.name}`}
            disabled={busy}
            onClick={() => void handleRemoveProject(p.id)}
          >
            <TrashIcon size={14} />
          </button>
        </div>
      </div>

      <div className={cx("lh-tags")}>
        <span className={cx("lh-pill lh-pill-ok")}>已授权</span>
        {p.preferred_harness && (
          <span className={cx("lh-tag")}>
            偏好 {defaultHarnessLabel(p.preferred_harness)}
          </span>
        )}
        {p.aliases.length > 0 && (
          <span className={cx("lh-tag")}>别名：{p.aliases.join("、")}</span>
        )}
      </div>

      {!compactDir &&
        p.directories.map((dir) => (
          <div key={dir} className={cx("lh-mono")}>
            {dir}
          </div>
        ))}
    </div>
  );

  return (
    <section className={cx("lh-card")} data-testid="desktop-projects-card">
      <div className={cx("lh-card-head")}>
        <div className={cx("lh-card-head-main")}>
          <h3 className={cx("lh-card-title")}>本机项目与目录</h3>
          <p className={cx("lh-card-sub")}>
            支持多目录、别名、项目入口偏好以及同一目录区分多个原生项目 ID。自动发现的候选与已授权目录严格分离，需在本机确认后才会生效。
          </p>
        </div>
        <div className={cx("lh-card-actions")}>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={busy}
            onClick={onRediscover}
          >
            <RefreshIcon size={14} />
            <span>重新发现</span>
          </button>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={busy}
            onClick={openNew}
          >
            <PlusIcon size={14} />
            <span>新增项目</span>
          </button>
        </div>
      </div>

      {/* 项目新增/编辑表单 */}
      {editor && (
        <div className={cx("lh-subbox")} data-testid="project-editor-form">
          <div className={cx("lh-proj-head")}>
            <strong className={cx("lh-label")}>
              {editor.editingId ? "编辑已授权项目" : "新增已授权项目"}
            </strong>
          </div>
          {formErr && (
            <div className={cx("lh-banner lh-banner-err")} role="alert">
              <span className={cx("lh-banner-text")}>{formErr}</span>
            </div>
          )}
          <div className={cx("lh-field-grid")}>
            <div className={cx("lh-field")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-name">
                项目名称
              </label>
              <input
                id="lh-proj-name"
                className={cx("lh-input")}
                value={editor.name}
                maxLength={120}
                placeholder="留空则默认取首目录名"
                onChange={(e) => setEditor({ ...editor, name: e.target.value })}
              />
            </div>
            <div className={cx("lh-field")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-aliases">
                别名（逗号分隔）
              </label>
              <input
                id="lh-proj-aliases"
                className={cx("lh-input")}
                value={editor.aliasesText}
                placeholder="例如：主站, 登录页"
                onChange={(e) => setEditor({ ...editor, aliasesText: e.target.value })}
              />
            </div>
            <div className={cx("lh-field lh-field-full")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-dirs">
                项目目录（每行一个路径，支持多目录）
              </label>
              <textarea
                id="lh-proj-dirs"
                className={cx("lh-textarea")}
                rows={2}
                value={editor.directoriesText}
                placeholder="例如：D:\workspace\project-a"
                onChange={(e) => setEditor({ ...editor, directoriesText: e.target.value })}
              />
            </div>
            <div className={cx("lh-field")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-native-harness">
                原生项目归属入口（可选）
              </label>
              <select
                id="lh-proj-native-harness"
                className={cx("lh-select")}
                value={editor.nativeHarness}
                onChange={(e) =>
                  setEditor({
                    ...editor,
                    nativeHarness: e.target.value as "" | PersonalAgentHarnessId,
                  })
                }
              >
                <option value="">不限定原生入口</option>
                {HARNESS_ORDER.map((id) => (
                  <option key={id} value={id}>
                    {HARNESS_META[id].label}
                  </option>
                ))}
              </select>
            </div>
            <div className={cx("lh-field")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-native-id">
                原生项目 ID（同目录区分多项目时填写）
              </label>
              <input
                id="lh-proj-native-id"
                className={cx("lh-input")}
                value={editor.nativeProjectId}
                maxLength={256}
                placeholder="例如：proj-aurora"
                onChange={(e) => setEditor({ ...editor, nativeProjectId: e.target.value })}
              />
            </div>
            <div className={cx("lh-field lh-field-full")}>
              <label className={cx("lh-label")} htmlFor="lh-proj-pref-harness">
                项目偏好 Harness（可选）
              </label>
              <select
                id="lh-proj-pref-harness"
                className={cx("lh-select")}
                value={editor.preferredHarness}
                onChange={(e) =>
                  setEditor({
                    ...editor,
                    preferredHarness: e.target.value as "" | PersonalAgentDefaultHarness,
                  })
                }
              >
                <option value="">跟随机器默认</option>
                {DEFAULT_HARNESS_OPTIONS.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
            </div>
          </div>
          <div className={cx("lh-card-actions")}>
            <button
              type="button"
              className="primary"
              disabled={busy}
              onClick={() => void handleSubmitEditor()}
            >
              保存项目
            </button>
            <button
              type="button"
              className={cx("lh-btn-sm")}
              disabled={busy}
              onClick={() => {
                setEditor(null);
                setFormErr("");
              }}
            >
              取消
            </button>
          </div>
        </div>
      )}

      {/* 已确认授权项目列表 */}
      {confirmedEntries.length === 0 ? (
        <div className={cx("lh-muted")}>
          暂无已授权项目。可点击「新增项目」手动配置，或从下方自动发现的候选中确认。
        </div>
      ) : (
        confirmedEntries.map((entry) =>
          entry.kind === "shared" ? (
            <div key={entry.dirKey} className={cx("lh-shared-group")}>
              <div className={cx("lh-shared-head")}>
                <span className={cx("lh-mono")}>{entry.dirDisplay}</span>
                <span className={cx("lh-tag")}>共享目录</span>
              </div>
              <div className={cx("lh-shared-grid")}>
                {entry.projects.map((p) => renderProjectCard(p, true))}
              </div>
            </div>
          ) : (
            renderProjectCard(entry.project, false)
          ),
        )
      )}

      {/* 旧记录中的未确认（非 manual）项目：明确标注未授权，可确认或移除 */}
      {unconfirmedProjects.length > 0 && (
        <div className={cx("lh-subbox")}>
          <div className={cx("lh-label")}>待确认项目记录（尚未获得执行授权）</div>
          {unconfirmedProjects.map((p) => (
            <div key={p.id || p.name} className={cx("lh-proj-card")}>
              <div className={cx("lh-proj-head")}>
                <div className={cx("lh-proj-name")}>{p.name}</div>
                <div className={cx("lh-row-ctrl")}>
                  <span className={cx("lh-tag")}>来源：{p.source}</span>
                  <button
                    type="button"
                    className={cx("lh-btn-sm")}
                    disabled={busy}
                    onClick={() => void handlePromoteUnconfirmed(p)}
                  >
                    确认授权
                  </button>
                  <button
                    type="button"
                    className={cx("lh-btn-sm lh-btn-danger")}
                    disabled={busy}
                    onClick={() => void handleRemoveProject(p.id)}
                  >
                    移除
                  </button>
                </div>
              </div>
              {p.directories.map((dir) => (
                <div key={dir} className={cx("lh-mono")}>
                  {dir}
                </div>
              ))}
            </div>
          ))}
        </div>
      )}

      {/* 自动发现的项目候选（与已授权目录严格分开） */}
      <div className={cx("lh-subbox")} data-testid="discovered-projects-section">
        <div className={cx("lh-proj-head")}>
          <div className={cx("lh-tags")}>
            <strong className={cx("lh-label")}>自动发现的项目候选</strong>
            <span className={cx("lh-pill lh-pill-warn")}>未授权 · 仅本机可见</span>
          </div>
          {rediscoveredAt && (
            <span className={cx("lh-muted lh-num")}>已刷新候选</span>
          )}
        </div>

        {!discoveryActive ? (
          <div className={cx("lh-muted")}>
            完成本机通知身份绑定并启用至少一个 Harness 后，将按当前账号与宿主自动收集有效会话目录作为候选（不扫描整盘，不读取凭据或对话正文）。
          </div>
        ) : discoveredProjects.length === 0 ? (
          <div className={cx("lh-muted")}>
            暂无新的未授权项目候选。在已启用的 Harness 中触发会话或 Hook 后会自动出现，也可点击上方「重新发现」。
          </div>
        ) : (
          discoveredProjects.map((cand) => {
            const matched = cand.matched_project_id
              ? projectById.get(cand.matched_project_id) ?? null
              : null;
            const harnessNames = (cand.harnesses?.length ? cand.harnesses : [cand.harness]).map(
              harnessShortLabel,
            );
            return (
              <div
                key={cand.id}
                className={cx("lh-proj-card")}
                data-testid={`discovered-candidate-${cand.id}`}
              >
                <div className={cx("lh-proj-head")}>
                  <div className={cx("lh-proj-name")}>{cand.name}</div>
                  <div className={cx("lh-row-ctrl")}>
                    <button
                      type="button"
                      className="primary"
                      disabled={busy}
                      onClick={() => void handleConfirmCandidate(cand)}
                    >
                      {matched ? "合并目录授权" : "确认授权"}
                    </button>
                  </div>
                </div>
                <div className={cx("lh-tags")}>
                  <span className={cx("lh-tag")}>来源：{cand.source}</span>
                  <span className={cx("lh-tag")}>{harnessNames.join(" / ")}</span>
                  {cand.native_project_id && (
                    <span className={cx("lh-tag lh-tag-mono")}>#{cand.native_project_id}</span>
                  )}
                  {matched && (
                    <span className={cx("lh-pill lh-pill-accent")}>
                      可合并到「{matched.name}」
                    </span>
                  )}
                </div>
                {cand.directories.map((dir) => (
                  <div key={dir} className={cx("lh-mono")}>
                    {dir}
                  </div>
                ))}
              </div>
            );
          })
        )}
      </div>
    </section>
  );
}
