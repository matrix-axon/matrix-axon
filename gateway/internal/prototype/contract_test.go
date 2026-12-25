package prototype

import (
	"context"
	"log/slog"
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
			h := newSendHandler(func(r *http.Request, installation, binding string) (target, error) {
				lookups++
				if r.Header.Get("Authorization") != capability || installation != "fixture-installation" || binding != "fixture-binding" {
					t.Fatal("resolver did not receive the binding credentials")
				}
				return target{}, errBindingUnavailable
			}, func(context.Context, target, sendRequest) verdict {
				t.Fatal("sent without a resolved binding")
				return verdict{}
			}, slog.New(slog.DiscardHandler))
			w := httptest.NewRecorder()
			r := httptest.NewRequest(http.MethodPost, test.path, strings.NewReader(test.body))
			r.Header.Set("Authorization", capability)
			h.ServeHTTP(w, r)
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

func TestSendResultInvalidationTimestamp(t *testing.T) {
	millis, zero, negative := int64(2456), int64(0), int64(-1)
	for _, test := range []struct {
		name          string
		outcome       outcome
		timestamp     *int64
		wantTimestamp bool
	}{
		{"exact subsecond APNs invalidation", apnsUnregistered, &millis, true},
		{"APNs timestamp is missing", apnsUnregistered, nil, false},
		{"APNs timestamp is zero", apnsUnregistered, &zero, false},
		{"APNs timestamp is negative", apnsUnregistered, &negative, false},
		{"accepted result omits the timestamp", accepted, &millis, false},
		{"FCM invalid token omits the timestamp", invalidTarget, &millis, false},
		{"provider failure omits the timestamp", providerFailure, &millis, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			badge := int32(0)
			request := sendRequest{
				InstallationID: "fixture-installation", BindingID: "fixture-binding", Generation: "fixture-generation",
				Operation: badgeUpdate, Badge: &badge,
			}
			result, wire := submit(t, func(context.Context, target, sendRequest) verdict {
				return verdict{Outcome: test.outcome, InvalidatedAtMS: test.timestamp}
			}, target{provider: apnsProduction, token: deviceToken}, request)
			if result.Outcome != test.outcome {
				t.Fatalf("outcome = %s, want %s", result.Outcome, test.outcome)
			}
			if test.wantTimestamp {
				if result.InvalidatedAtMS == nil || *result.InvalidatedAtMS != millis {
					t.Fatalf("result lost precision: %s", wire)
				}
			} else if strings.Contains(string(wire), "invalidated_at_ms") {
				t.Fatalf("result carried an unusable timestamp: %s", wire)
			}
		})
	}
}
