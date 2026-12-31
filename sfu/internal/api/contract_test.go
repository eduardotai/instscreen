package api_test

import (
	"bytes"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/eduardotai/instscreen/sfu/internal/api"
	"github.com/eduardotai/instscreen/sfu/internal/config"
	"github.com/eduardotai/instscreen/sfu/internal/sfu"
)

const (
	testApp    = "4be4ce8951365cfd93664dfa969ec8e3"
	testSecret = "test-app-secret"
)

func testEngine(t *testing.T) (*sfu.Engine, *httptest.Server) {
	t.Helper()
	return testEngineWith(t, true)
}

func testEngineWith(t *testing.T, playoutDelay bool) (*sfu.Engine, *httptest.Server) {
	t.Helper()
	cfg := config.Config{
		AppID:           testApp,
		AppSecret:       testSecret,
		ListenAddr:      "127.0.0.1:0",
		ICELite:         true,
		IncludeLoopback: true,
		PlayoutDelay:    playoutDelay,
		IdleTimeout:     3 * time.Second,
		SessionTTL:      time.Minute,
		GatherTimeout:   3 * time.Second,
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	eng, err := sfu.New(cfg, log)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(eng.Close)
	srv := httptest.NewServer(api.New(cfg, eng, log).Handler())
	t.Cleanup(srv.Close)
	return eng, srv
}

func TestNeverConnectedSessionIsClosed(t *testing.T) {
	cfg := config.Config{
		AppID: testApp, AppSecret: testSecret, ICELite: true, IncludeLoopback: true,
		IdleTimeout: time.Second, SessionTTL: time.Minute, GatherTimeout: time.Second,
		ConnectTimeout: 150 * time.Millisecond,
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	eng, err := sfu.New(cfg, log)
	if err != nil {
		t.Fatal(err)
	}
	defer eng.Close()
	s, err := eng.NewSession()
	if err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for {
		if st, ok := eng.ClosedState(s.ID); ok {
			if st.ConnectionState != "closed" {
				t.Fatalf("state %+v", st)
			}
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("a session that never connected was kept")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if n, _ := eng.Stats(); n != 0 {
		t.Fatalf("sessions %d", n)
	}
}

func cfFetch(t *testing.T, base, method, path string, body any, secret string) (int, map[string]any) {
	t.Helper()
	var rdr io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			t.Fatal(err)
		}
		rdr = bytes.NewReader(b)
	}
	url := base + "/v1/apps/" + testApp + path
	req, err := http.NewRequest(method, url, rdr)
	if err != nil {
		t.Fatal(err)
	}
	if secret != "" {
		req.Header.Set("Authorization", "Bearer "+secret)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	res, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	raw, _ := io.ReadAll(res.Body)
	out := map[string]any{}
	if len(raw) > 0 {
		if err := json.Unmarshal(raw, &out); err != nil {
			t.Fatalf("json %s: %s", err, raw)
		}
	}
	return res.StatusCode, out
}

func TestHealthNoAuth(t *testing.T) {
	_, srv := testEngine(t)
	res, err := http.Get(srv.URL + "/health")
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	if res.StatusCode != 200 {
		t.Fatalf("status %d", res.StatusCode)
	}
	var body struct {
		OK       bool `json:"ok"`
		Sessions int  `json:"sessions"`
		Tracks   int  `json:"tracks"`
	}
	if err := json.NewDecoder(res.Body).Decode(&body); err != nil {
		t.Fatal(err)
	}
	if !body.OK {
		t.Fatal("ok")
	}
	if body.Sessions != 0 || body.Tracks != 0 {
		t.Fatalf("empty sfu: %+v", body)
	}
}

func TestAuthAndAppID(t *testing.T) {
	_, srv := testEngine(t)

	st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, "")
	if st != http.StatusUnauthorized {
		t.Fatalf("no bearer: %d %+v", st, body)
	}
	if body["errorDescription"] == nil && body["error"] == nil {
		t.Fatalf("error format: %+v", body)
	}

	st, body = cfFetch(t, srv.URL, "POST", "/sessions/new", nil, "wrong")
	if st != http.StatusUnauthorized {
		t.Fatalf("bad bearer: %d %+v", st, body)
	}

	req, _ := http.NewRequest("POST", srv.URL+"/v1/apps/not-the-app/sessions/new", nil)
	req.Header.Set("Authorization", "Bearer "+testSecret)
	res, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	res.Body.Close()
	if res.StatusCode != http.StatusNotFound {
		t.Fatalf("wrong app %d", res.StatusCode)
	}
}

func TestSessionsNewAndMissingSession(t *testing.T) {
	eng, srv := testEngine(t)
	st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, testSecret)
	if st != http.StatusCreated {
		t.Fatalf("new: %d %+v", st, body)
	}
	id, _ := body["sessionId"].(string)
	if id == "" {
		t.Fatalf("sessionId: %+v", body)
	}
	sess, tracks := eng.Stats()
	if sess != 1 || tracks != 0 {
		t.Fatalf("stats %d %d", sess, tracks)
	}

	st, body = cfFetch(t, srv.URL, "GET", "/sessions/does-not-exist", nil, testSecret)
	if st != http.StatusNotFound {
		t.Fatalf("missing: %d %+v", st, body)
	}

	st, body = cfFetch(t, srv.URL, "POST", "/sessions/"+id+"/tracks/new", map[string]any{
		"tracks": []any{},
	}, testSecret)
	if st != http.StatusBadRequest {
		t.Fatalf("empty tracks: %d %+v", st, body)
	}
}

func TestRemoteTrackNotFound(t *testing.T) {
	_, srv := testEngine(t)
	st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, testSecret)
	if st != 201 {
		t.Fatal(body)
	}
	id := body["sessionId"].(string)
	st, body = cfFetch(t, srv.URL, "POST", "/sessions/"+id+"/tracks/new", map[string]any{
		"tracks": []map[string]any{
			{"location": "remote", "sessionId": "missing", "trackName": "video"},
		},
	}, testSecret)
	if st != 200 {
		t.Fatalf("cloudflare-style 200 with per-track error, got %d %+v", st, body)
	}
	if body["sessionDescription"] != nil {
		t.Fatalf("no offer when nothing added: %+v", body)
	}
	tracks, _ := body["tracks"].([]any)
	if len(tracks) != 1 {
		t.Fatalf("tracks %+v", body["tracks"])
	}
	item := tracks[0].(map[string]any)
	if item["errorCode"] != "not_found_track_error" {
		t.Fatalf("errorCode %+v", item)
	}
}

func TestWorkerErrorFields(t *testing.T) {
	_, srv := testEngine(t)
	st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, "")
	if st != 401 {
		t.Fatal(st)
	}
	// worker/src/sfu.js: body.errorDescription || body.error
	if body["errorDescription"] == nil {
		t.Fatalf("need errorDescription: %+v", body)
	}
	if body["error"] == nil {
		t.Fatalf("need error alias: %+v", body)
	}
}
