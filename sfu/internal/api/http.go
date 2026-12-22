// Package api serves the Cloudflare Realtime Connection API that worker/sfu.js
// calls via REALTIME_API_BASE (POST /v1/apps/{appId}/sessions/new, tracks/new,
// PUT renegotiate). Drop-in compatible with rtc.live.cloudflare.com/v1.
package api

import (
	"crypto/subtle"
	"encoding/json"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/eduardotai/instscreen/sfu/internal/config"
	"github.com/eduardotai/instscreen/sfu/internal/sfu"
)

const maxBody = 1 << 20 // 1 MiB — SDP + tracks JSON

// Server is the HTTP front-end.
type Server struct {
	cfg    config.Config
	engine *sfu.Engine
	log    *slog.Logger
}

func New(cfg config.Config, engine *sfu.Engine, log *slog.Logger) *Server {
	if log == nil {
		log = slog.Default()
	}
	return &Server{cfg: cfg, engine: engine, log: log}
}

func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /health", s.health)
	mux.HandleFunc("POST /v1/apps/{appId}/sessions/new", s.wrap(s.newSession))
	mux.HandleFunc("POST /v1/apps/{appId}/sessions/{sessionId}/tracks/new", s.wrap(s.tracksNew))
	mux.HandleFunc("PUT /v1/apps/{appId}/sessions/{sessionId}/renegotiate", s.wrap(s.renegotiate))
	mux.HandleFunc("GET /v1/apps/{appId}/sessions/{sessionId}", s.wrap(s.getSession))
	mux.HandleFunc("PUT /v1/apps/{appId}/sessions/{sessionId}/tracks/close", s.wrap(s.tracksClose))
	mux.HandleFunc("PUT /v1/apps/{appId}/sessions/{sessionId}/tracks/update", s.wrap(s.tracksUpdate))
	return withRecover(s.log, mux)
}

func (s *Server) health(w http.ResponseWriter, _ *http.Request) {
	sessions, tracks := s.engine.Stats()
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":       true,
		"sessions": sessions,
		"tracks":   tracks,
	})
}

func (s *Server) newSession(w http.ResponseWriter, _ *http.Request) {
	sess, err := s.engine.NewSession()
	if err != nil {
		writeErr(w, http.StatusInternalServerError, "internal_error", err.Error())
		return
	}
	writeJSON(w, http.StatusCreated, map[string]any{"sessionId": sess.ID})
}

func (s *Server) tracksNew(w http.ResponseWriter, r *http.Request) {
	sess := s.lookup(w, r)
	if sess == nil {
		return
	}
	var req sfu.TracksRequest
	if err := decodeBody(r, &req); err != nil {
		writeErr(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	resp, err := sess.AddTracks(req)
	if err != nil {
		writeErr(w, http.StatusInternalServerError, "internal_error", err.Error())
		return
	}
	status := http.StatusOK
	if resp.ErrorCode != "" && resp.SessionDescription == nil {
		switch resp.ErrorCode {
		case "invalid_request":
			status = http.StatusBadRequest
		case "not_found_track_error":
			status = http.StatusOK // Cloudflare returns 200 with per-track errors
		default:
			status = http.StatusBadRequest
		}
	}
	writeJSON(w, status, resp)
}

func (s *Server) renegotiate(w http.ResponseWriter, r *http.Request) {
	sess := s.lookup(w, r)
	if sess == nil {
		return
	}
	var req sfu.RenegotiateRequest
	if err := decodeBody(r, &req); err != nil {
		writeErr(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	if req.SessionDescription == nil {
		writeErr(w, http.StatusBadRequest, "invalid_request", "sessionDescription required")
		return
	}
	resp, err := sess.Renegotiate(*req.SessionDescription)
	if err != nil {
		writeErr(w, http.StatusInternalServerError, "internal_error", err.Error())
		return
	}
	if resp.ErrorCode != "" {
		writeJSON(w, http.StatusBadRequest, resp)
		return
	}
	writeJSON(w, http.StatusOK, resp)
}

func (s *Server) getSession(w http.ResponseWriter, r *http.Request) {
	if st, ok := s.engine.ClosedState(r.PathValue("sessionId")); ok {
		writeJSON(w, http.StatusOK, st)
		return
	}
	sess := s.lookup(w, r)
	if sess == nil {
		return
	}
	writeJSON(w, http.StatusOK, sess.State())
}

func (s *Server) tracksClose(w http.ResponseWriter, r *http.Request) {
	sess := s.lookup(w, r)
	if sess == nil {
		return
	}
	var req sfu.CloseTracksRequest
	if err := decodeBody(r, &req); err != nil {
		writeErr(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	resp, err := sess.CloseTracks(req)
	if err != nil {
		writeErr(w, http.StatusInternalServerError, "internal_error", err.Error())
		return
	}
	writeJSON(w, http.StatusOK, resp)
}

func (s *Server) tracksUpdate(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, sfu.TracksResponse{
		ErrorCode:        "update_track_error",
		ErrorDescription: "tracks/update is not used by instscreen; republish via tracks/new",
		Error:            "tracks/update is not used by instscreen",
	})
}

func (s *Server) wrap(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		appID := r.PathValue("appId")
		if appID != s.cfg.AppID {
			writeErr(w, http.StatusNotFound, "not_found", "unknown app")
			return
		}
		if !s.checkAuth(r) {
			writeErr(w, http.StatusUnauthorized, "unauthorized", "unauthorized")
			return
		}
		next(w, r)
	}
}

func (s *Server) checkAuth(r *http.Request) bool {
	h := r.Header.Get("Authorization")
	const prefix = "Bearer "
	if !strings.HasPrefix(h, prefix) {
		return false
	}
	got := []byte(strings.TrimSpace(h[len(prefix):]))
	want := []byte(s.cfg.AppSecret)
	if len(want) == 0 {
		return false
	}
	return subtle.ConstantTimeCompare(got, want) == 1
}

func (s *Server) lookup(w http.ResponseWriter, r *http.Request) *sfu.Session {
	id := r.PathValue("sessionId")
	sess := s.engine.Session(id)
	if sess == nil {
		writeErr(w, http.StatusNotFound, "not_found", "session not found")
		return nil
	}
	return sess
}

func decodeBody(r *http.Request, dst any) error {
	defer r.Body.Close()
	dec := json.NewDecoder(http.MaxBytesReader(nil, r.Body, maxBody))
	if err := dec.Decode(dst); err != nil {
		return err
	}
	return nil
}

func writeErr(w http.ResponseWriter, status int, code, desc string) {
	writeJSON(w, status, map[string]string{
		"errorCode":        code,
		"errorDescription": desc,
		"error":            desc,
	})
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func withRecover(log *slog.Logger, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		start := time.Now()
		defer func() {
			if rec := recover(); rec != nil {
				log.Error("panic", "err", rec, "path", r.URL.Path)
				writeErr(w, http.StatusInternalServerError, "internal_error", "internal error")
			}
		}()
		next.ServeHTTP(w, r)
		if r.URL.Path != "/health" {
			log.Info("http", "method", r.Method, "path", r.URL.Path, "dur", time.Since(start))
		}
	})
}
