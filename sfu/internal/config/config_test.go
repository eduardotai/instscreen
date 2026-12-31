package config

import (
	"testing"
	"time"
)

func TestFromEnvRequired(t *testing.T) {
	t.Setenv("SFU_APP_ID", "")
	t.Setenv("SFU_APP_SECRET", "")
	t.Setenv("REALTIME_APP_ID", "")
	t.Setenv("REALTIME_APP_SECRET", "")
	if _, err := FromEnv(); err == nil {
		t.Fatal("expected error when app id/secret missing")
	}
}

func TestFromEnvDefaultsAndAliases(t *testing.T) {
	t.Setenv("REALTIME_APP_ID", "app-1")
	t.Setenv("REALTIME_APP_SECRET", "sec-1")
	t.Setenv("LISTEN_ADDR", "")
	t.Setenv("PUBLIC_IP", "189.24.45.48")
	t.Setenv("UDP_PORT_MIN", "50000")
	t.Setenv("UDP_PORT_MAX", "50999")
	t.Setenv("ICE_LITE", "true")
	t.Setenv("IDLE_TIMEOUT", "45s")
	cfg, err := FromEnv()
	if err != nil {
		t.Fatal(err)
	}
	if cfg.AppID != "app-1" || cfg.AppSecret != "sec-1" {
		t.Fatalf("aliases: %+v", cfg)
	}
	if cfg.ListenAddr != DefaultListenAddr {
		t.Fatalf("listen %q", cfg.ListenAddr)
	}
	if cfg.PublicIP != "189.24.45.48" || !cfg.ICELite {
		t.Fatalf("net: %+v", cfg)
	}
	if cfg.UDPPortMin != 50000 || cfg.UDPPortMax != 50999 {
		t.Fatalf("udp: %+v", cfg)
	}
	if cfg.SessionTTL != 12*time.Hour || cfg.ConnectTimeout != time.Minute {
		t.Fatalf("ttl %s connect %s", cfg.SessionTTL, cfg.ConnectTimeout)
	}
	if cfg.IdleTimeout != 45*time.Second {
		t.Fatalf("idle %s", cfg.IdleTimeout)
	}
}

func TestPlayoutDelaySwitch(t *testing.T) {
	t.Setenv("SFU_APP_ID", "a")
	t.Setenv("SFU_APP_SECRET", "s")
	for v, want := range map[string]bool{"": true, "true": true, "false": false, "0": false} {
		t.Setenv("PLAYOUT_DELAY", v)
		cfg, err := FromEnv()
		if err != nil {
			t.Fatal(err)
		}
		if cfg.PlayoutDelay != want {
			t.Fatalf("PLAYOUT_DELAY=%q: %v, want %v", v, cfg.PlayoutDelay, want)
		}
	}
}

func TestUDPMuxAndPortOrder(t *testing.T) {
	t.Setenv("SFU_APP_ID", "a")
	t.Setenv("SFU_APP_SECRET", "s")
	t.Setenv("UDP_MUX_PORT", "3478")
	cfg, err := FromEnv()
	if err != nil {
		t.Fatal(err)
	}
	if cfg.UDPMuxPort != 3478 {
		t.Fatalf("mux %d", cfg.UDPMuxPort)
	}

	t.Setenv("UDP_MUX_PORT", "")
	t.Setenv("UDP_PORT_MIN", "60000")
	t.Setenv("UDP_PORT_MAX", "50000")
	if _, err := FromEnv(); err == nil {
		t.Fatal("expected min>max error")
	}
}
