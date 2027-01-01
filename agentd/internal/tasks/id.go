package tasks

import (
	"crypto/sha256"
	"fmt"
	"strings"
)

const (
	idNamespaceCreateTask     = "chat:pa:v1:create_task"
	idNamespaceCreateOp       = "chat:pa:v1:create_op"
	idNamespaceAppendOp       = "chat:pa:v1:append_op"
	idNamespaceCancelOp       = "chat:pa:v1:cancel_op"
	idNamespaceArtifactUpload = "chat:pa:v1:artifact_upload"
)

// DeriveCreateIDs deterministically derives stable task_id and op_id from the current
// input_id and logical path target so retries across different tool_call_ids or process
// restarts replay idempotently on identical params and conflict on mutated params.
func DeriveCreateIDs(inputID, taskKind, hostID, executor, targetKey string) (taskID, opID string) {
	return deriveCreateIDsWithNormalizedTarget(
		inputID, taskKind, hostID, executor, normalizeTargetKey(targetKey),
	)
}

// DeriveCreateProjectIDs deterministically derives stable task_id and op_id for an explicit
// project_id / native_project_id without ever treating the project identifier as a filesystem path.
func DeriveCreateProjectIDs(inputID, taskKind, hostID, executor, projectID string) (taskID, opID string) {
	return deriveCreateIDsWithNormalizedTarget(
		inputID, taskKind, hostID, executor, "project:"+strings.TrimSpace(projectID),
	)
}

func deriveCreateIDsWithNormalizedTarget(inputID, taskKind, hostID, executor, normTarget string) (taskID, opID string) {
	base := strings.Join([]string{
		strings.TrimSpace(inputID),
		strings.TrimSpace(taskKind),
		strings.ToLower(strings.TrimSpace(hostID)),
		strings.ToLower(strings.TrimSpace(executor)),
		normTarget,
	}, "\x00")
	return deriveDeterministicUUID(idNamespaceCreateTask, base),
		deriveDeterministicUUID(idNamespaceCreateOp, base)
}

// DeriveAppendOpID deterministically derives a stable op_id for appending to taskID within inputID.
func DeriveAppendOpID(inputID, taskID string) string {
	base := strings.Join([]string{
		strings.TrimSpace(inputID),
		strings.ToLower(strings.TrimSpace(taskID)),
	}, "\x00")
	return deriveDeterministicUUID(idNamespaceAppendOp, base)
}

// DeriveCancelOpID deterministically derives a stable op_id for canceling taskID (or targetOpID) within inputID.
func DeriveCancelOpID(inputID, taskID, targetOpID string) string {
	base := strings.Join([]string{
		strings.TrimSpace(inputID),
		strings.ToLower(strings.TrimSpace(taskID)),
		strings.ToLower(strings.TrimSpace(targetOpID)),
	}, "\x00")
	return deriveDeterministicUUID(idNamespaceCancelOp, base)
}

// DeriveArtifactUploadID deterministically derives a stable client_upload_id for fetching a specific
// task artifact path within inputID so retries never create duplicate Chat attachments or messages.
func DeriveArtifactUploadID(inputID, taskID, artifactPath string) string {
	base := strings.Join([]string{
		strings.TrimSpace(inputID),
		strings.ToLower(strings.TrimSpace(taskID)),
		normalizeTargetKey(artifactPath),
	}, "\x00")
	return deriveDeterministicUUID(idNamespaceArtifactUpload, base)
}

// normalizeTargetKey mirrors Rust's normalize_host_path_key:
//   - Windows drive paths (e.g. `C:\Repo\Chat\`, `\\?\c:/repo/./chat`) normalize slashes, collapse `.`
//     and empty segments, preserve `c:/`, and ASCII-lowercase.
//   - Unix absolute paths (e.g. `/srv/App/`, `/srv/./App`) normalize slashes and `.` segments while
//     preserving case so `/srv/App` and `/srv/app` never collide.
//   - Non-path identifiers are returned trimmed verbatim (case-sensitive, no slash rewriting).
func normalizeTargetKey(raw string) string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return ""
	}
	s := strings.ReplaceAll(trimmed, "\\", "/")
	s = strings.TrimPrefix(s, "//?/")

	isWinDrive := len(s) >= 2 && isASCIIAlpha(s[0]) && s[1] == ':' && (len(s) == 2 || s[2] == '/')
	isUnixAbs := strings.HasPrefix(s, "/") && !strings.HasPrefix(s, "//")
	if !isWinDrive && !isUnixAbs {
		return trimmed
	}

	var prefix, rest string
	if isWinDrive {
		prefix = s[:2] + "/"
		if len(s) > 3 {
			rest = s[3:]
		}
	} else {
		prefix = "/"
		rest = s[1:]
	}

	var parts []string
	for seg := range strings.SplitSeq(rest, "/") {
		if seg == "" || seg == "." {
			continue
		}
		parts = append(parts, seg)
	}
	display := prefix
	if len(parts) > 0 {
		display += strings.Join(parts, "/")
	}
	if isWinDrive {
		return toASCIILower(display)
	}
	return display
}

func isASCIIAlpha(b byte) bool {
	return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z')
}

func toASCIILower(s string) string {
	var b strings.Builder
	b.Grow(len(s))
	for i := range len(s) {
		c := s[i]
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		b.WriteByte(c)
	}
	return b.String()
}

func deriveDeterministicUUID(namespace, material string) string {
	h := sha256.New()
	_, _ = h.Write([]byte(namespace))
	_, _ = h.Write([]byte{0})
	_, _ = h.Write([]byte(material))
	sum := h.Sum(nil)
	// Set RFC 4122 version 5 and variant bits so Rust Uuid::parse_str always accepts it cleanly.
	sum[6] = (sum[6] & 0x0f) | 0x50
	sum[8] = (sum[8] & 0x3f) | 0x80
	return fmt.Sprintf("%08x-%04x-%04x-%04x-%012x",
		sum[0:4], sum[4:6], sum[6:8], sum[8:10], sum[10:16])
}
