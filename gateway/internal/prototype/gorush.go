package prototype

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"time"

	"firebase.google.com/go/v4/messaging"
	fcm "github.com/appleboy/go-fcm"
	"github.com/appleboy/gorush/config"
	"github.com/appleboy/gorush/core"
	"github.com/appleboy/gorush/logx"
	"github.com/appleboy/gorush/notify"
	"github.com/appleboy/gorush/status"
	"github.com/sideshow/apns2"
)

const appTopic = "org.matrixaxon.axon"

type gorushAdapter struct {
	config   config.ConfYaml
	deadline time.Duration
	slots    chan struct{}
}

// Construct once per prototype process, before dispatch. Gorush v1.23.0 owns
// process-global clients, counters and loggers. Test transports supply both
// clients, and the outer slot gate prevents blocking on Gorush's APNs pool.
func newGorushAdapter(apple *apns2.Client, google *fcm.Client, deadline time.Duration, concurrency int) (*gorushAdapter, error) {
	logx.LogAccess.SetOutput(io.Discard)
	logx.LogError.SetOutput(io.Discard)

	adapter := &gorushAdapter{deadline: deadline, slots: make(chan struct{}, concurrency)}
	adapter.config.Stat.Engine = "memory"
	adapter.config.Log.HideToken = true
	adapter.config.Log.HideMessages = true
	// Gorush checks this field before returning its already initialized client.
	adapter.config.Android.Credential = "{}"
	if err := status.InitAppStatus(&adapter.config); err != nil {
		return nil, err
	}
	notify.ApnsClient = apple
	notify.FCMClient = google
	notify.MaxConcurrentIOSPushes = make(chan struct{}, concurrency)
	return adapter, nil
}

func (a *gorushAdapter) deliver(ctx context.Context, device target, r sendRequest) verdict {
	if !device.valid() {
		return verdict{Outcome: configurationFailure}
	}
	n := notificationFor(device)
	if device.provider != fcmAndroid && r.Badge != nil {
		badge := int(*r.Badge)
		n.Badge = &badge
	}

	switch r.Operation {
	case activityAlert:
		n.Data = notify.D{"account_id": r.AccountID, "room_id": r.RoomID, "event_id": r.EventID}
		if r.ThreadRootID != "" {
			n.Data["thread_root_id"] = r.ThreadRootID
		}
		n.Title, n.Message = "Axon", "New activity"
		tag := roomTag(r.RoomID)
		if device.provider == fcmAndroid {
			// Badges are optional for activity alerts and apply only to APNs.
			n.Android = &messaging.AndroidConfig{
				Priority:     "high",
				Notification: &messaging.AndroidNotification{ChannelID: "messages-v2", Tag: tag},
			}
		} else {
			n.PushType, n.Priority, n.CollapseID = "alert", "high", tag
		}
	case badgeUpdate:
		if device.provider == fcmAndroid {
			return verdict{Outcome: configurationFailure}
		}
		n.PushType, n.Priority = "alert", "normal"
	case roomRead:
		if device.provider != fcmAndroid {
			return verdict{Outcome: configurationFailure}
		}
		n.Android = &messaging.AndroidConfig{Priority: "normal"}
		n.Data = notify.D{"axon_kind": "room_read", "account_id": r.AccountID, "room_id": r.RoomID, "tag": roomTag(r.RoomID)}
	default:
		return verdict{Outcome: configurationFailure}
	}
	return a.send(ctx, device, &n)
}

func roomTag(roomID string) string {
	digest := sha256.Sum256([]byte(roomID))
	return hex.EncodeToString(digest[:16])
}

func notificationFor(device target) notify.PushNotification {
	if device.provider == fcmAndroid {
		return notify.PushNotification{Platform: core.PlatFormAndroid, Tokens: []string{device.token}}
	}
	return notify.PushNotification{
		Platform:    core.PlatFormIos,
		Tokens:      []string{device.token},
		Topic:       appTopic,
		Production:  device.provider == apnsProduction,
		Development: device.provider == apnsSandbox,
	}
}

// The challenge is generated inside the gateway. It has no send API operation.
func (a *gorushAdapter) challenge(ctx context.Context, device target, attempt, proof string) verdict {
	if !device.valid() || !validField(attempt, 128) || !validField(proof, 128) {
		return verdict{Outcome: configurationFailure}
	}
	n := notificationFor(device)
	n.Data = notify.D{"axon_kind": "enrollment_challenge", "attempt_id": attempt, "challenge": proof}
	if device.provider == fcmAndroid {
		n.Android = &messaging.AndroidConfig{Priority: "normal"}
	} else {
		n.ContentAvailable, n.PushType, n.Priority = true, "background", "normal"
	}
	return a.send(ctx, device, &n)
}

func (a *gorushAdapter) send(ctx context.Context, device target, n *notify.PushNotification) verdict {
	ctx, cancel := context.WithTimeout(ctx, a.deadline)
	defer cancel()
	select {
	case a.slots <- struct{}{}:
		defer func() { <-a.slots }()
	case <-ctx.Done():
		return verdict{Outcome: temporaryFailure}
	}
	if ctx.Err() != nil {
		return verdict{Outcome: temporaryFailure}
	}
	if device.recheck != nil {
		if err := device.recheck(); err != nil {
			return verdict{Outcome: outcomeFor(err)}
		}
	}

	response, err := a.push(ctx, n)
	if err == nil && response != nil && len(response.Logs) == 0 {
		return verdict{Outcome: accepted}
	}
	if ctx.Err() != nil {
		return verdict{Outcome: temporaryFailure}
	}
	// Gorush exposes diagnostic strings, which can be provider-controlled,
	// after discarding the structured status and APNs invalidation timestamp.
	// Ambiguous failures must leave the registration in place.
	return verdict{Outcome: providerFailure}
}

func (a *gorushAdapter) push(ctx context.Context, n *notify.PushNotification) (*notify.ResponsePush, error) {
	if n.Platform == core.PlatFormAndroid {
		return notify.PushToAndroid(ctx, n, &a.config)
	}
	return notify.PushToIOS(ctx, n, &a.config)
}
