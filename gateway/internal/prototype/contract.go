// Package prototype exercises the private ADR 0151 delivery boundary.
// Its handler is mounted only by the prototype tests.
package prototype

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"strings"
	"unicode"
)

const (
	sendPath        = "/v1/send"
	maxRequestBytes = 4096
)

type operation string

const (
	activityAlert operation = "activity_alert"
	badgeUpdate   operation = "badge_update"
	roomRead      operation = "room_read"
)

type sendRequest struct {
	InstallationID string    `json:"installation_id"`
	BindingID      string    `json:"binding_id"`
	Generation     string    `json:"registration_generation"`
	Operation      operation `json:"operation"`
	AccountID      string    `json:"account_id,omitempty"`
	RoomID         string    `json:"room_id,omitempty"`
	EventID        string    `json:"event_id,omitempty"`
	ThreadRootID   string    `json:"thread_root_id,omitempty"`
	Badge          *int32    `json:"badge,omitempty"`
}

type outcome string

const (
	accepted             outcome = "accepted"
	invalidTarget        outcome = "invalid_target"
	apnsUnregistered     outcome = "apns_unregistered"
	bindingUnavailable   outcome = "binding_unavailable"
	temporaryFailure     outcome = "temporary_failure"
	configurationFailure outcome = "configuration_failure"
	providerFailure      outcome = "provider_failure"
)

type verdict struct {
	Outcome         outcome `json:"outcome"`
	InvalidatedAtMS *int64  `json:"invalidated_at_ms,omitempty"`
}

type sendResult struct {
	BindingID  string `json:"binding_id"`
	Generation string `json:"registration_generation"`
	verdict
}

type provider uint8

const (
	apnsProduction provider = iota + 1
	apnsSandbox
	fcmAndroid
)

type target struct {
	provider provider
	token    string
}

// The resolver owns authorization and binding lookup. The provider sees only
// the resolved target and rendering inputs. The prototype tests supply a fake.
type resolveBinding func(ctx context.Context, authorization, installationID, bindingID string) (target, bool)
type deliverPush func(context.Context, target, sendRequest) verdict

func (t target) valid() bool {
	switch t.provider {
	case apnsProduction, apnsSandbox, fcmAndroid:
		return validField(t.token, 4096)
	default:
		return false
	}
}

func newSendHandler(resolve resolveBinding, deliver deliverPush) http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("POST "+sendPath, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		var request sendRequest
		dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxRequestBytes))
		dec.DisallowUnknownFields()
		if dec.Decode(&request) != nil || dec.Decode(new(json.RawMessage)) != io.EOF || !request.valid() {
			http.Error(w, "invalid send request", http.StatusBadRequest)
			return
		}

		result := sendResult{
			BindingID:  request.BindingID,
			Generation: request.Generation,
			verdict:    verdict{Outcome: bindingUnavailable},
		}
		if device, ok := resolve(r.Context(), r.Header.Get("Authorization"), request.InstallationID, request.BindingID); ok {
			result.verdict = deliver(r.Context(), device, request)
			timestamp := result.InvalidatedAtMS
			if result.Outcome != apnsUnregistered || timestamp == nil || *timestamp <= 0 {
				result.InvalidatedAtMS = nil
			}
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(result)
	})
	return mux
}

func validField(value string, maxBytes int) bool {
	return value != "" && len(value) <= maxBytes && strings.IndexFunc(value, unicode.IsControl) < 0
}

func (r sendRequest) valid() bool {
	if !validField(r.InstallationID, 128) || !validField(r.BindingID, 128) || !validField(r.Generation, 128) {
		return false
	}
	if r.Badge != nil && *r.Badge < 0 {
		return false
	}
	switch r.Operation {
	case activityAlert:
		return validField(r.AccountID, 64) && validField(r.RoomID, 512) &&
			validField(r.EventID, 512) && (r.ThreadRootID == "" || validField(r.ThreadRootID, 512))
	case badgeUpdate:
		return r.Badge != nil && r.AccountID == "" && r.RoomID == "" && r.EventID == "" && r.ThreadRootID == ""
	case roomRead:
		return r.Badge == nil && validField(r.AccountID, 64) && validField(r.RoomID, 512) &&
			r.EventID == "" && r.ThreadRootID == ""
	default:
		return false
	}
}
