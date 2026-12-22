package prototype

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestSendRequestBoundary(t *testing.T) {
	const badge = `{"installation_id":"fixture-installation","binding_id":"fixture-binding","registration_generation":"fixture-generation","operation":"badge_update","badge":0}`
	for _, test := range []struct {
		name   string
		path   string
		body   string
		status int
	}{
		{"zero badge", sendPath, badge, http.StatusOK},
		{"unknown version", "/v2/send", badge, http.StatusNotFound},
		{"unknown field", sendPath, strings.TrimSuffix(badge, "}") + `,"device_token":"synthetic-secret"}`, http.StatusBadRequest},
		{"oversize", sendPath, badge + strings.Repeat(" ", maxRequestBytes), http.StatusBadRequest},
		{"second JSON value", sendPath, badge + " {}", http.StatusBadRequest},
		{"missing badge", sendPath, strings.Replace(badge, `,"badge":0`, "", 1), http.StatusBadRequest},
		{"negative badge", sendPath, strings.Replace(badge, `"badge":0`, `"badge":-1`, 1), http.StatusBadRequest},
		{"enrollment outside send contract", sendPath, strings.Replace(badge, "badge_update", "enrollment_challenge", 1), http.StatusBadRequest},
	} {
		t.Run(test.name, func(t *testing.T) {
			lookups := 0
			h := newSendHandler(func(_ context.Context, _, _, _ string) (target, bool) {
				lookups++
				return target{}, false
			}, func(context.Context, target, sendRequest) verdict {
				t.Fatal("sent without a resolved binding")
				return verdict{}
			})
			w := httptest.NewRecorder()
			h.ServeHTTP(w, httptest.NewRequest(http.MethodPost, test.path, strings.NewReader(test.body)))
			if w.Code != test.status {
				t.Fatalf("HTTP %d, want %d", w.Code, test.status)
			}
			if test.status == http.StatusOK {
				const want = `{"binding_id":"fixture-binding","registration_generation":"fixture-generation","outcome":"binding_unavailable"}`
				if lookups != 1 || strings.TrimSpace(w.Body.String()) != want {
					t.Fatalf("unexpected lookup result: %s", w.Body.String())
				}
			} else if lookups != 0 || strings.Contains(w.Body.String(), "synthetic-secret") {
				t.Fatal("invalid request reached the resolver or leaked input")
			}
		})
	}
}
