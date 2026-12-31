// instscreen-sfu is a self-hosted WebRTC SFU that implements Cloudflare's
// Realtime Connection API so worker/ can set
// REALTIME_API_BASE=https://rele.instscreen.com.br/v1
package main

import (
	"context"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/eduardotai/instscreen/sfu/internal/api"
	"github.com/eduardotai/instscreen/sfu/internal/config"
	"github.com/eduardotai/instscreen/sfu/internal/sfu"
)

var version = "dev"

func main() {
	log := slog.New(slog.NewJSONHandler(os.Stdout, &slog.HandlerOptions{Level: slog.LevelInfo}))
	slog.SetDefault(log)

	cfg, err := config.FromEnv()
	if err != nil {
		log.Error("config", "err", err)
		os.Exit(1)
	}

	engine, err := sfu.New(cfg, log)
	if err != nil {
		log.Error("sfu init", "err", err)
		os.Exit(1)
	}
	defer engine.Close()

	srv := &http.Server{
		Addr:              cfg.ListenAddr,
		Handler:           api.New(cfg, engine, log).Handler(),
		ReadHeaderTimeout: 8 * time.Second,
		ReadTimeout:       20 * time.Second,
		WriteTimeout:      20 * time.Second,
		IdleTimeout:       60 * time.Second,
	}

	log.Info("listen",
		"addr", cfg.ListenAddr,
		"app", cfg.AppID,
		"public_ip", cfg.PublicIP,
		"ice_lite", cfg.ICELite,
		"playout_delay", cfg.PlayoutDelay,
		"version", version,
	)

	go func() {
		if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			log.Error("http", "err", err)
			os.Exit(1)
		}
	}()

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()
	<-ctx.Done()

	shut, cancel := context.WithTimeout(context.Background(), cfg.ShutdownTimeout)
	defer cancel()
	_ = srv.Shutdown(shut)
	engine.Close()
	log.Info("stopped")
}
