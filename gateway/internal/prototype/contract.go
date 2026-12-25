// Package prototype holds the private ADR 0151 delivery boundary and device
// authorization. Its handler is mounted only by the tests.
package prototype

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"math"
	"net/http"
	"strconv"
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

	// Enrollment and revocation only.
	enrolled              outcome = "enrolled"
	revoked               outcome = "revoked"
	enrollmentUnavailable outcome = "enrollment_unavailable"
	quotaExceeded         outcome = "quota_exceeded"
)

// rejectsChallenge reports whether the provider definitively refused a
// challenge. After any other failure the device may still receive it.
func (o outcome) rejectsChallenge() bool {
	return o == invalidTarget || o == apnsUnregistered || o == configurationFailure
}

// outcomeFor maps a gateway error to the wire. Only a confirmed answer from
// the store may cost a client its binding or its attempt.
func outcomeFor(err error) outcome {
	switch {
	case errors.Is(err, errBindingUnavailable):
		return bindingUnavailable
	case errors.Is(err, errEnrollmentUnavailable):
		return enrollmentUnavailable
	case errors.Is(err, errQuotaExceeded):
		return quotaExceeded
	default:
		return temporaryFailure
	}
}

type verdict struct {
	Outcome         outcome `json:"outcome"`
	InvalidatedAtMS *int64  `json:"invalidated_at_ms,omitempty"`
}

type sendResult struct {
	BindingID  string `json:"binding_id"`
	Generation string `json:"registration_generation"`
	verdict
}

// provider values are stored with each binding, so never renumber them.
type provider uint8

const (
	apnsProduction provider = iota + 1
	apnsSandbox
	fcmAndroid
)

type target struct {
	provider provider
	token    string
	// recheck repeats the binding lookup after a send has waited for a provider
	// slot. The resolver sets it. An enrollment challenge has no binding yet.
	recheck func() error
}

// The resolver owns authorization and binding lookup. The provider sees only
// the resolved target and rendering inputs. It returns errBindingUnavailable
// only for a confirmed answer, and any other error for a failed lookup.
type resolveBinding func(ctx context.Context, authorization, installationID, bindingID string) (target, error)
type deliverPush func(context.Context, target, sendRequest) verdict

func (t target) valid() bool {
	switch t.provider {
	case apnsProduction, apnsSandbox, fcmAndroid:
		return validField(t.token, 4096)
	default:
		return false
	}
}

func newSendHandler(resolve resolveBinding, deliver deliverPush, logger *slog.Logger) http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("POST "+sendPath, func(w http.ResponseWriter, r *http.Request) {
		var request sendRequest
		if !decodeRequest(w, r, maxRequestBytes, &request) || !request.valid() {
			http.Error(w, "invalid send request", http.StatusBadRequest)
			return
		}

		result := sendResult{BindingID: request.BindingID, Generation: request.Generation}
		device, err := resolve(r.Context(), r.Header.Get("Authorization"), request.InstallationID, request.BindingID)
		if err != nil {
			if refuseLimited(w, logger, "send", err) {
				return
			}
			result.verdict = failed(logger, "send", err)
		} else {
			result.verdict = deliver(r.Context(), device, request)
			timestamp := result.InvalidatedAtMS
			if result.Outcome != apnsUnregistered || timestamp == nil || *timestamp <= 0 {
				result.InvalidatedAtMS = nil
			}
		}
		respond(w, logger, "send", result.Outcome, result)
	})
	return mux
}

// decodeRequest accepts exactly one JSON object with only known fields.
func decodeRequest(w http.ResponseWriter, r *http.Request, maxBytes int64, request any) bool {
	w.Header().Set("Cache-Control", "no-store")
	dec := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxBytes))
	dec.DisallowUnknownFields()
	return dec.Decode(request) == nil && dec.Decode(new(json.RawMessage)) == io.EOF
}

// respond logs the operation and outcome alone. Identifiers, tokens, proofs
// and capabilities stay out of the logs.
func respond(w http.ResponseWriter, logger *slog.Logger, name string, result outcome, body any) {
	logger.Info("gateway request", "operation", name, "outcome", string(result))
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(body)
}

// failed logs a gateway fault. Store errors come from bbolt, the filesystem or
// a fixed message, and never quote a record.
func failed(logger *slog.Logger, name string, err error) verdict {
	result := outcomeFor(err)
	if result == temporaryFailure {
		logger.Error("gateway fault", "operation", name, "error", err.Error())
	}
	return verdict{Outcome: result}
}

// refuseLimited answers HTTP 429 if err is a gateway rate limit.
func refuseLimited(w http.ResponseWriter, logger *slog.Logger, name string, err error) bool {
	var limited rateLimited
	if !errors.As(err, &limited) {
		return false
	}
	logger.Info("gateway request", "operation", name, "outcome", "rate_limited")
	seconds := max(1, int(math.Ceil(limited.retryAfter.Seconds())))
	w.Header().Set("Cache-Control", "no-store")
	w.Header().Set("Retry-After", strconv.Itoa(seconds))
	http.Error(w, "rate limited", http.StatusTooManyRequests)
	return true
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
