package config

import (
	"encoding/json"
	"fmt"
	"net/textproto"
	"strings"
)

// forbiddenCustomHeaderNames are request-framing / hop-by-hop headers that a
// user must never override.
var forbiddenCustomHeaderNames = map[string]bool{
	"host":              true,
	"content-length":    true,
	"transfer-encoding": true,
	"connection":        true,
}

// IsForbiddenCustomHeader reports whether name is a header users may not set.
func IsForbiddenCustomHeader(name string) bool {
	return forbiddenCustomHeaderNames[strings.ToLower(strings.TrimSpace(name))]
}

// validHeaderName implements RFC 7230 token validation.
func validHeaderName(name string) bool {
	if name == "" {
		return false
	}
	for i := 0; i < len(name); i++ {
		c := name[i]
		switch {
		case c >= 'a' && c <= 'z', c >= 'A' && c <= 'Z', c >= '0' && c <= '9':
		case strings.ContainsRune("!#$%&'*+-.^_`|~", rune(c)):
		default:
			return false
		}
	}
	return true
}

// validHeaderValue rejects CR/LF and other control characters (header
// injection) while allowing tab and visible text.
func validHeaderValue(value string) bool {
	for i := 0; i < len(value); i++ {
		c := value[i]
		if c == '\t' {
			continue
		}
		if c < 0x20 || c == 0x7f {
			return false
		}
	}
	return true
}

// ValidateCustomHeader returns an error for one header entry. The message
// never includes the header value because it may be a secret.
func ValidateCustomHeader(name, value string) error {
	trimmed := strings.TrimSpace(name)
	if trimmed == "" {
		return fmt.Errorf("custom header name is empty")
	}
	if !validHeaderName(trimmed) {
		return fmt.Errorf("invalid custom header name %q", trimmed)
	}
	if IsForbiddenCustomHeader(trimmed) {
		return fmt.Errorf("custom header %q is not allowed", trimmed)
	}
	if !validHeaderValue(value) {
		return fmt.Errorf("invalid value for custom header %q", trimmed)
	}
	return nil
}

// ValidateCustomHeaders validates every entry, returning the first error.
func ValidateCustomHeaders(headers map[string]string) error {
	for name, value := range headers {
		if err := ValidateCustomHeader(name, value); err != nil {
			return err
		}
	}
	return nil
}

// ValidateCustomBody validates every body override entry.
func ValidateCustomBody(body map[string]json.RawMessage) error {
	for key, raw := range body {
		if strings.TrimSpace(key) == "" {
			return fmt.Errorf("custom body field name is empty")
		}
		if !json.Valid(raw) {
			return fmt.Errorf("invalid JSON value for custom body field %q", key)
		}
	}
	return nil
}

// ParseCustomHeadersText parses "Header-Name: value" lines. Blank lines and
// lines starting with # are ignored. Errors identify the line and header name
// only, never the value.
func ParseCustomHeadersText(text string) (map[string]string, []string) {
	out := make(map[string]string)
	var errs []string
	for i, rawLine := range strings.Split(text, "\n") {
		line := strings.TrimSpace(strings.TrimSuffix(rawLine, "\r"))
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		idx := strings.Index(line, ":")
		if idx <= 0 {
			errs = append(errs, fmt.Sprintf("line %d: expected \"Header-Name: value\"", i+1))
			continue
		}
		name := strings.TrimSpace(line[:idx])
		value := strings.TrimSpace(line[idx+1:])
		if err := ValidateCustomHeader(name, value); err != nil {
			errs = append(errs, fmt.Sprintf("line %d: %v", i+1, err))
			continue
		}
		out[textproto.CanonicalMIMEHeaderKey(name)] = value
	}
	if len(out) == 0 {
		return nil, errs
	}
	return out, errs
}

// ParseCustomBodyText parses either a single JSON object or one
// `key: <JSON value>` entry per line. Values are kept as raw JSON. Errors
// identify the line and field name only.
func ParseCustomBodyText(text string) (map[string]json.RawMessage, []string) {
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return nil, nil
	}
	if strings.HasPrefix(trimmed, "{") {
		var obj map[string]json.RawMessage
		if err := json.Unmarshal([]byte(trimmed), &obj); err != nil {
			return nil, []string{"invalid JSON object"}
		}
		if err := ValidateCustomBody(obj); err != nil {
			return nil, []string{err.Error()}
		}
		if len(obj) == 0 {
			return nil, nil
		}
		return obj, nil
	}

	out := make(map[string]json.RawMessage)
	var errs []string
	for i, rawLine := range strings.Split(text, "\n") {
		line := strings.TrimSpace(strings.TrimSuffix(rawLine, "\r"))
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		idx := strings.Index(line, ":")
		if idx <= 0 {
			errs = append(errs, fmt.Sprintf("line %d: expected \"key: <JSON value>\"", i+1))
			continue
		}
		key := strings.TrimSpace(line[:idx])
		value := strings.TrimSpace(line[idx+1:])
		if key == "" {
			errs = append(errs, fmt.Sprintf("line %d: field name is empty", i+1))
			continue
		}
		if !json.Valid([]byte(value)) {
			errs = append(errs, fmt.Sprintf("line %d: invalid JSON value for %q", i+1, key))
			continue
		}
		out[key] = json.RawMessage(value)
	}
	if len(out) == 0 {
		return nil, errs
	}
	return out, errs
}
