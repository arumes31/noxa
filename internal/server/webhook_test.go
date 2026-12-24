package server

import (
	"net/http/httptest"
	"strings"
	"testing"
)

func TestWebhookHTTPRejectsMalformedRequests(t *testing.T) {
	handler := (&TCPServer{}).IncomingWebhookHandler()
	for _, tc := range []struct {
		method, path, token, body string
		status                    int
	}{
		{"GET", "/hooks/1", "", "", 405},
		{"POST", "/hooks/not-a-number", "Bearer bad", `{"content":"test"}`, 401},
		{"POST", "/hooks/1", "", "{}", 401},
		{"POST", "/hooks/1", "Bearer " + strings.Repeat("a", 43), `{"content":"test","channel_id":2}`, 400},
		{"POST", "/hooks/1", "Bearer " + strings.Repeat("a", 43), `{"content":"test"}{}`, 400},
		{"POST", "/hooks/1", "Bearer " + strings.Repeat("a", 43), `{"content":"` + strings.Repeat("x", 13000) + `"}`, 400},
	} {
		req := httptest.NewRequestWithContext(t.Context(), tc.method, tc.path, strings.NewReader(tc.body))
		req.Header.Set("Authorization", tc.token)
		req.Header.Set("Content-Type", "application/json")
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code != tc.status {
			t.Errorf("%s %s: status=%d want%d body=%s", tc.method, tc.path, rec.Code, tc.status, rec.Body.String())
		}
	}
}

func TestWebhookHTTPPerSourceRateLimit(t *testing.T) {
	handler := (&TCPServer{}).IncomingWebhookHandler()
	var got429 bool
	for range 15 {
		req := httptest.NewRequestWithContext(t.Context(), "POST", "/hooks/1", strings.NewReader(`{"content":"test"}`))
		req.RemoteAddr = "[2001:db8::1]:12345"
		req.Header.Set("Authorization", "Bearer "+strings.Repeat("a", 43))
		req.Header.Set("Content-Type", "application/json")
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, req)
		if rec.Code == 429 {
			got429 = true
			break
		}
	}
	if !got429 {
		t.Fatal("expected HTTP 429 after exceeding per-source webhook rate limit")
	}
}
