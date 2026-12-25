package prototype

import (
	"crypto/aes"
	"crypto/cipher"
	"crypto/hkdf"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"fmt"
	"strings"
)

const masterKeyBytes = 32

// keyring holds the purpose-specific keys derived from the gateway's master
// key. The master key lives outside the binding store, so a copy of the store
// yields neither device tokens nor working capabilities.
type keyring struct {
	tokens     cipher.AEAD
	devices    []byte
	bindings   []byte
	storeCheck []byte
}

func newKeyring(master []byte) (*keyring, error) {
	if len(master) != masterKeyBytes {
		return nil, fmt.Errorf("the gateway master key must be %d bytes", masterKeyBytes)
	}
	derive := func(purpose string) ([]byte, error) {
		return hkdf.Key(sha256.New, master, nil, "axon push gateway v1 "+purpose, masterKeyBytes)
	}
	k := &keyring{}
	sealing, err := derive("device token sealing")
	if err != nil {
		return nil, err
	}
	block, err := aes.NewCipher(sealing)
	if err != nil {
		return nil, err
	}
	if k.tokens, err = cipher.NewGCMWithRandomNonce(block); err != nil {
		return nil, err
	}
	if k.devices, err = derive("device lookup"); err != nil {
		return nil, err
	}
	if k.bindings, err = derive("binding capability"); err != nil {
		return nil, err
	}
	k.storeCheck, err = derive("store check")
	return k, err
}

// sealToken ties the ciphertext to its binding, so a sealed token copied onto
// another binding's record does not open.
func (k *keyring) sealToken(bindingID, token string) []byte {
	return k.tokens.Seal(nil, nil, []byte(token), []byte(bindingID))
}

func (k *keyring) openToken(bindingID string, sealed []byte) (string, error) {
	token, err := k.tokens.Open(nil, nil, sealed, []byte(bindingID))
	if err != nil {
		return "", errors.New("a stored device token could not be opened")
	}
	return string(token), nil
}

// deviceKey identifies a provider, environment and token without storing the
// token itself.
func (k *keyring) deviceKey(device target) []byte {
	return mac(k.devices, string([]byte{byte(device.provider)}), device.token)
}

// capability is derived, so a retried completion recovers the one issued
// before without the store ever holding it.
func (k *keyring) capability(installationID, bindingID string) string {
	return base64.RawURLEncoding.EncodeToString(mac(k.bindings, installationID, bindingID))
}

// authorizes reports whether an Authorization header carries the capability
// for this installation and binding. It says nothing about revocation or
// expiry, which only the store knows.
func (k *keyring) authorizes(authorization, installationID, bindingID string) bool {
	scheme, presented, found := strings.Cut(authorization, " ")
	return found && strings.EqualFold(scheme, "Bearer") &&
		hmac.Equal([]byte(presented), []byte(k.capability(installationID, bindingID)))
}

// mac separates its fields with NUL. No validated request field contains one.
func mac(key []byte, first, second string) []byte {
	h := hmac.New(sha256.New, key)
	h.Write([]byte(first + "\x00" + second))
	return h.Sum(nil)
}

func proofHash(proof string) []byte {
	digest := sha256.Sum256([]byte(proof))
	return digest[:]
}

func randomID(size int) string {
	raw := make([]byte, size)
	_, _ = rand.Read(raw) // crypto/rand.Read never returns an error
	return base64.RawURLEncoding.EncodeToString(raw)
}
