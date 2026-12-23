package router

import (
	"bytes"
	"encoding/json"
	"log"
	"strings"
	"testing"

	"github.com/openlapwing/openlapwing/internal/config"
)

func TestLogOutboundProviderRequestNamesOnly(t *testing.T) {
	prov := config.ProviderConfig{
		Name:          "kado",
		CustomHeaders: map[string]string{"X-Kado-Secret": "header-secret-value"},
		CustomBody:    map[string]json.RawMessage{"safety_identifier": json.RawMessage(`"usr_private_value"`)},
	}

	var buf bytes.Buffer
	orig := log.Writer()
	log.SetOutput(&buf)
	defer log.SetOutput(orig)

	logOutboundProviderRequest(false, prov, "kado")
	if buf.Len() != 0 {
		t.Fatalf("non-verbose logging must stay silent, got %q", buf.String())
	}

	logOutboundProviderRequest(true, prov, "kado")
	out := buf.String()
	if !strings.Contains(out, "provider=kado") || !strings.Contains(out, "model=kado") {
		t.Fatalf("expected provider and model in verbose log, got %q", out)
	}
	if !strings.Contains(out, "X-Kado-Secret") || !strings.Contains(out, "safety_identifier") {
		t.Fatalf("expected custom header/body NAMES in verbose log, got %q", out)
	}
	for _, secret := range []string{"header-secret-value", "usr_private_value"} {
		if strings.Contains(out, secret) {
			t.Fatalf("verbose log leaked custom request value %q: %q", secret, out)
		}
	}
}
