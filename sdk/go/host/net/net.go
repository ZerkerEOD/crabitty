// Package net makes host-mediated HTTPS requests (WIT interface `net`,
// spec 6.9). Off unless the manifest declares `net:<pattern>` and the user
// granted it; the host resolves the name, checks the pattern, refuses
// private and loopback addresses unless the pattern names them, and uses
// TLS with the system roots. Components never get sockets.
package net

import (
	"github.com/ZerkerEOD/crabitty/sdk/go/host/types"
	wn "github.com/ZerkerEOD/crabitty/sdk/go/internal/bindings/imports/crabitty_plugin_net"
	"github.com/ZerkerEOD/crabitty/sdk/go/internal/conv"
)

// KeyValue is a header (name and value).
type KeyValue = types.KeyValue

// Request is one request. URL must be https:// (or http:// for a declared
// loopback pattern).
type Request struct {
	Method  string
	URL     string
	Headers []types.KeyValue
	// Body: at most 8 MiB.
	Body []byte
	// TimeoutMs: at most 60000; 0 = the host's default (15000).
	TimeoutMs uint32
}

// Response is the answer. Bodies over 8 MiB fail with Invalid.
type Response struct {
	Status  uint16
	Headers []types.KeyValue
	Body    []byte
}

// Header returns the first header named name (ASCII case-insensitive).
func (r Response) Header(name string) (string, bool) {
	for _, h := range r.Headers {
		if equalFold(h.Key, name) {
			return h.Value, true
		}
	}
	return "", false
}

func equalFold(a, b string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := 0; i < len(a); i++ {
		x, y := a[i], b[i]
		if 'A' <= x && x <= 'Z' {
			x += 'a' - 'A'
		}
		if 'A' <= y && y <= 'Z' {
			y += 'a' - 'A'
		}
		if x != y {
			return false
		}
	}
	return true
}

// Fetch performs one request; the plugin blocks, the UI never does.
// Redirects are followed only to URLs that also match.
// Capability: net:<pattern> matching the URL.
func Fetch(r Request) (Response, error) {
	body := r.Body
	if body == nil {
		body = []byte{}
	}
	var timeout *uint32
	if r.TimeoutMs != 0 {
		timeout = &r.TimeoutMs
	}
	method := r.Method
	if method == "" {
		method = "GET"
	}
	resp, err := conv.Result(wn.Fetch(wn.Request{Method: method, Url: r.URL, Headers: conv.KVs(r.Headers), Body: body, TimeoutMs: conv.Opt(timeout)}))
	if err != nil {
		return Response{}, err
	}
	return Response{Status: resp.Status, Headers: conv.FromKVs(resp.Headers), Body: resp.Body}, nil
}

// Get fetches a URL with GET.
func Get(url string) (Response, error) { return Fetch(Request{Method: "GET", URL: url}) }
