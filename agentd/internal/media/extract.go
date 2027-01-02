package media

import (
	"archive/zip"
	"bytes"
	"encoding/xml"
	"fmt"
	"io"
	"mime"
	"net/http"
	"path/filepath"
	"strings"
	"unicode/utf8"
)

const (
	// KindImage indicates a raster image supported for vision injection.
	KindImage ExtractKind = "image"
	// KindText indicates readable text extracted from the attachment.
	KindText ExtractKind = "text"
	// KindUnsupported indicates an attachment whose format lacks a built-in extractor.
	KindUnsupported ExtractKind = "unsupported"

	defaultExtractMaxChars = 8000
	hardExtractMaxChars    = 24000
	maxDocxXMLBytes        = 4 << 20 // 4 MiB decompressed cap to guard against zip bombs
)

var (
	textMIMEAllowlist = map[string]bool{
		"application/json":          true,
		"application/ld+json":       true,
		"application/xml":           true,
		"application/xhtml+xml":     true,
		"application/javascript":    true,
		"application/x-javascript":  true,
		"application/typescript":    true,
		"application/yaml":          true,
		"application/x-yaml":        true,
		"application/toml":          true,
		"application/sql":           true,
		"application/x-sh":          true,
		"application/x-shellscript": true,
		"application/x-ndjson":      true,
		"application/graphql":       true,
		"image/svg+xml":             true,
		"application/csv":           true,
		"text/csv":                  true,
		"text/markdown":             true,
		"text/plain":                true,
		"text/html":                 true,
		"text/xml":                  true,
		"text/yaml":                 true,
		"text/css":                  true,
		"text/javascript":           true,
		"text/tab-separated-values": true,
	}

	textExtAllowlist = map[string]bool{
		".txt": true, ".md": true, ".markdown": true, ".json": true, ".jsonl": true, ".ndjson": true,
		".yaml": true, ".yml": true, ".toml": true, ".xml": true, ".csv": true, ".tsv": true,
		".log": true, ".ini": true, ".cfg": true, ".conf": true, ".properties": true,
		".html": true, ".htm": true, ".css": true, ".svg": true, ".sql": true,
		".go": true, ".rs": true, ".ts": true, ".tsx": true, ".js": true, ".jsx": true, ".mjs": true, ".cjs": true,
		".py": true, ".java": true, ".kt": true, ".c": true, ".cc": true, ".cpp": true, ".h": true, ".hpp": true,
		".cs": true, ".rb": true, ".php": true, ".sh": true, ".bash": true, ".zsh": true, ".ps1": true,
		".diff": true, ".patch": true, ".dockerfile": true, ".makefile": true, ".graphql": true, ".proto": true,
	}

	docxMIMEType = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
)

// ExtractKind classifies how an attachment can be presented to the model.
type ExtractKind string

// ExtractionResult describes the extracted content or explicit format limitation.
type ExtractionResult struct {
	Kind        ExtractKind
	MIMEType    string
	FileName    string
	Text        string
	TotalRunes  int
	OffsetRunes int
	Returned    int
	Truncated   bool
	Notice      string
}

// NormalizeMIME extracts the lower-cased media type without parameters.
func NormalizeMIME(raw string) string {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return ""
	}
	mt, _, err := mime.ParseMediaType(raw)
	if err != nil {
		if base, _, ok := strings.Cut(raw, ";"); ok {
			return strings.ToLower(strings.TrimSpace(base))
		}
		return strings.ToLower(raw)
	}
	return strings.ToLower(strings.TrimSpace(mt))
}

// IsRasterImageMIME reports whether mime is a raster image format supported by vision models.
func IsRasterImageMIME(raw string) bool {
	switch NormalizeMIME(raw) {
	case "image/png", "image/jpeg", "image/jpg", "image/webp", "image/gif":
		return true
	default:
		return false
	}
}

// ResolveAttachmentMIME prefers declared MIME, falling back to content sniffing for generic octet-stream.
func ResolveAttachmentMIME(declared string, data []byte) string {
	mt := NormalizeMIME(declared)
	if mt != "" && mt != "application/octet-stream" {
		if mt == "image/jpg" {
			return "image/jpeg"
		}
		return mt
	}
	if len(data) > 0 {
		sniffed := NormalizeMIME(http.DetectContentType(data))
		if sniffed != "" && sniffed != "application/octet-stream" {
			return sniffed
		}
	}
	if mt != "" {
		return mt
	}
	return "application/octet-stream"
}

// ExtractAttachment inspects attachment bytes using an explicit, bounded allowlist:
//   - raster images (png/jpeg/webp/gif) -> KindImage
//   - .docx -> XML text extraction from word/document.xml
//   - UTF-8 plain text / markup / config / source code -> KindText
//   - all other binary/archive/PDF/audio/video formats -> KindUnsupported with explicit scope message
func ExtractAttachment(fileName, declaredMIME string, data []byte, downloadTruncated bool, offsetRunes, maxRunes int) ExtractionResult {
	return ExtractAttachmentWithinBytes(fileName, declaredMIME, data, downloadTruncated, offsetRunes, maxRunes, 0)
}

// ExtractAttachmentWithinBytes behaves like ExtractAttachment, and when maxOutputBytes > 0
// bounds the returned UTF-8 Text slice to at most maxOutputBytes bytes on whole-rune boundaries
// so Returned and OffsetRunes+Returned remain exact.
func ExtractAttachmentWithinBytes(fileName, declaredMIME string, data []byte, downloadTruncated bool, offsetRunes, maxRunes, maxOutputBytes int) ExtractionResult {
	mt := ResolveAttachmentMIME(declaredMIME, data)
	ext := strings.ToLower(filepath.Ext(strings.TrimSpace(fileName)))
	if offsetRunes < 0 {
		offsetRunes = 0
	}
	if maxRunes <= 0 {
		maxRunes = defaultExtractMaxChars
	}
	maxRunes = min(maxRunes, hardExtractMaxChars)

	if IsRasterImageMIME(mt) {
		return ExtractionResult{
			Kind:     KindImage,
			MIMEType: mt,
			FileName: fileName,
		}
	}

	if mt == docxMIMEType || ext == ".docx" {
		if downloadTruncated {
			return ExtractionResult{
				Kind:     KindUnsupported,
				MIMEType: mt,
				FileName: fileName,
				Notice:   "DOCX 文件体积超过单次读取上限，无法完整解压提取文本。",
			}
		}
		text, err := extractDocxText(data)
		if err != nil {
			return ExtractionResult{
				Kind:     KindUnsupported,
				MIMEType: mt,
				FileName: fileName,
				Notice:   fmt.Sprintf("无法解析该 DOCX 文档：%v", err),
			}
		}
		return sliceExtractedText(mt, fileName, text, false, offsetRunes, maxRunes, maxOutputBytes)
	}

	if isAllowedTextType(mt, ext) {
		if downloadTruncated {
			data = TrimTrailingIncompleteUTF8(data)
		}
		if bytes.IndexByte(data, 0) >= 0 || !utf8.Valid(data) {
			return ExtractionResult{
				Kind:     KindUnsupported,
				MIMEType: mt,
				FileName: fileName,
				Notice:   "该附件包含非 UTF-8 或二进制字节，无法按纯文本安全提取。",
			}
		}
		return sliceExtractedText(mt, fileName, string(data), downloadTruncated, offsetRunes, maxRunes, maxOutputBytes)
	}

	return ExtractionResult{
		Kind:     KindUnsupported,
		MIMEType: mt,
		FileName: fileName,
		Notice: fmt.Sprintf(
			"当前不支持直接提取 %s（%s）的正文内容。当前支持：纯文本/Markdown/JSON/YAML/TOML/XML/CSV/日志/常见源码、DOCX 文档，以及在主模型支持视觉时查看 PNG/JPEG/WebP/GIF 图片；PDF、旧版 Office(.doc/.xls)、压缩包和音视频暂不内置文本解析。",
			mt, extLabel(ext),
		),
	}
}

// TrimTrailingIncompleteUTF8 removes 1–3 trailing bytes only when they form an
// incomplete UTF-8 prefix split at a byte-limit cut boundary, preserving any
// mid-stream invalid UTF-8 so validation still rejects binary/corrupt files.
func TrimTrailingIncompleteUTF8(data []byte) []byte {
	n := len(data)
	if n == 0 || data[n-1] < utf8.RuneSelf {
		return data
	}
	start := n - 1
	for range 3 {
		if start == 0 || (data[start]&0xC0) != 0x80 {
			break
		}
		start--
	}
	if (data[start] & 0xC0) == 0x80 {
		return data
	}
	if !utf8.FullRune(data[start:]) {
		return data[:start]
	}
	return data
}

func isAllowedTextType(mt, ext string) bool {
	if strings.HasPrefix(mt, "text/") || textMIMEAllowlist[mt] {
		return true
	}
	if (mt == "" || mt == "application/octet-stream") && textExtAllowlist[ext] {
		return true
	}
	return false
}

func extLabel(ext string) string {
	if ext == "" {
		return "无扩展名"
	}
	return ext
}

func sliceExtractedText(mt, fileName, full string, downloadTruncated bool, offsetRunes, maxRunes, maxOutputBytes int) ExtractionResult {
	runes := []rune(full)
	total := len(runes)
	if offsetRunes >= total {
		return ExtractionResult{
			Kind:        KindText,
			MIMEType:    mt,
			FileName:    fileName,
			Text:        "",
			TotalRunes:  total,
			OffsetRunes: offsetRunes,
			Returned:    0,
			Truncated:   downloadTruncated,
		}
	}
	limit := min(offsetRunes+maxRunes, total)
	end := limit
	if maxOutputBytes > 0 {
		end = offsetRunes
		byteLen := 0
		for end < limit {
			rl := utf8.RuneLen(runes[end])
			if rl < 0 {
				rl = 1
			}
			if byteLen+rl > maxOutputBytes {
				break
			}
			byteLen += rl
			end++
		}
	}
	return ExtractionResult{
		Kind:        KindText,
		MIMEType:    mt,
		FileName:    fileName,
		Text:        string(runes[offsetRunes:end]),
		TotalRunes:  total,
		OffsetRunes: offsetRunes,
		Returned:    end - offsetRunes,
		Truncated:   end < total || downloadTruncated,
	}
}

func extractDocxText(data []byte) (string, error) {
	zr, err := zip.NewReader(bytes.NewReader(data), int64(len(data)))
	if err != nil {
		return "", fmt.Errorf("invalid zip container")
	}
	var docFile *zip.File
	for _, f := range zr.File {
		if f.Name == "word/document.xml" {
			docFile = f
			break
		}
	}
	if docFile == nil {
		return "", fmt.Errorf("missing word/document.xml")
	}
	rc, err := docFile.Open()
	if err != nil {
		return "", err
	}
	defer rc.Close()

	rawXML, err := io.ReadAll(io.LimitReader(rc, maxDocxXMLBytes+1))
	if err != nil {
		return "", err
	}
	if len(rawXML) > maxDocxXMLBytes {
		return "", fmt.Errorf("document XML exceeds %d bytes safety cap", maxDocxXMLBytes)
	}

	dec := xml.NewDecoder(bytes.NewReader(rawXML))
	var out strings.Builder
	skipDepth := 0
	for {
		tok, err := dec.Token()
		if err != nil {
			if err == io.EOF {
				break
			}
			return "", err
		}
		switch t := tok.(type) {
		case xml.StartElement:
			if skipDepth > 0 {
				skipDepth++
				continue
			}
			switch t.Name.Local {
			case "del", "delText", "instrText", "moveFrom":
				skipDepth = 1
			case "tab":
				out.WriteByte('\t')
			case "br", "cr":
				out.WriteByte('\n')
			}
		case xml.EndElement:
			if skipDepth > 0 {
				skipDepth--
				continue
			}
			if t.Name.Local == "p" || t.Name.Local == "tr" {
				out.WriteByte('\n')
			}
		case xml.CharData:
			if skipDepth > 0 {
				continue
			}
			out.Write(t)
		}
	}
	return strings.TrimSpace(out.String()), nil
}
