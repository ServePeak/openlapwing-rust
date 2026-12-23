package adapter

import (
	"encoding/json"
	"fmt"
	"net/http"

	"github.com/openlapwing/openlapwing/internal/config"
)

// ApplyCustomHeaders sets the provider's user-configured headers on req after
// the adapter's default headers, so custom values win. Invalid or forbidden
// entries are skipped (they are rejected when the provider is saved). Header
// values are never included in errors or logs.
func ApplyCustomHeaders(req *http.Request, prov config.ProviderConfig) {
	if req == nil || len(prov.CustomHeaders) == 0 {
		return
	}
	for name, value := range prov.CustomHeaders {
		if err := config.ValidateCustomHeader(name, value); err != nil {
			continue
		}
		req.Header.Set(name, value)
	}
}

// ApplyCustomBody merges the provider's custom request-body fields into an
// already-marshaled JSON object body (custom values win). It returns the
// original body unchanged when no customization is configured.
func ApplyCustomBody(body []byte, custom map[string]json.RawMessage) ([]byte, error) {
	if len(custom) == 0 {
		return body, nil
	}
	if err := config.ValidateCustomBody(custom); err != nil {
		return nil, err
	}
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(body, &obj); err != nil {
		return nil, fmt.Errorf("custom request body requires a JSON object payload")
	}
	for key, value := range custom {
		obj[key] = value
	}
	merged, err := json.Marshal(obj)
	if err != nil {
		return nil, fmt.Errorf("failed to merge custom request body")
	}
	return merged, nil
}
