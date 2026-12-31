// Package config loads process settings from the environment.
package config

import (
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	DefaultListenAddr = "127.0.0.1:8080"
	DefaultUDPMin     = uint16(50000)
	DefaultUDPMax     = uint16(50999)
	DefaultIdle       = 60 * time.Second
	// Safety net only: a session normally ends by ICE failure, idle, or its publisher leaving.
	DefaultTTL        = 12 * time.Hour
	DefaultConnect    = 60 * time.Second
	DefaultGather     = 5 * time.Second
)

// Config is the SFU process configuration.
type Config struct {
	AppID      string
	AppSecret  string
	ListenAddr string
	PublicIP   string

	UDPPortMin uint16
	UDPPortMax uint16
	UDPMuxPort int // 0 = use the ephemeral range instead of a single mux port

	ICELite         bool
	IncludeLoopback bool
	// PlayoutDelay lets the SFU set each browser viewer's video buffer.
	PlayoutDelay bool
	IdleTimeout     time.Duration
	SessionTTL      time.Duration
	// ConnectTimeout closes a session whose ICE never connected (0 = off).
	ConnectTimeout  time.Duration
	GatherTimeout   time.Duration
	ShutdownTimeout time.Duration
}

// FromEnv reads configuration from environment variables.
//
//	SFU_APP_ID / REALTIME_APP_ID
//	SFU_APP_SECRET / REALTIME_APP_SECRET
//	LISTEN_ADDR          default 127.0.0.1:8080
//	PUBLIC_IP            advertised ICE host address (NAT 1:1)
//	UDP_PORT_MIN/MAX     default 50000–50999
//	UDP_MUX_PORT         if set, multiplex all ICE on this UDP port
//	ICE_LITE             default true
//	PLAYOUT_DELAY        default true (adaptive video buffer per browser viewer)
//	IDLE_TIMEOUT         default 60s (ICE disconnected → close)
//	SESSION_TTL          default 12h (hard cap)
//	CONNECT_TIMEOUT      default 60s (ICE never connected → close)
func FromEnv() (Config, error) {
	c := Config{
		AppID:           firstEnv("SFU_APP_ID", "REALTIME_APP_ID"),
		AppSecret:       firstEnv("SFU_APP_SECRET", "REALTIME_APP_SECRET"),
		ListenAddr:      envOr("LISTEN_ADDR", DefaultListenAddr),
		PublicIP:        strings.TrimSpace(os.Getenv("PUBLIC_IP")),
		UDPPortMin:      DefaultUDPMin,
		UDPPortMax:      DefaultUDPMax,
		ICELite:         envBool("ICE_LITE", true),
		IncludeLoopback: envBool("INCLUDE_LOOPBACK", false),
		PlayoutDelay:    envBool("PLAYOUT_DELAY", true),
		IdleTimeout:     envDuration("IDLE_TIMEOUT", DefaultIdle),
		SessionTTL:      envDuration("SESSION_TTL", DefaultTTL),
		ConnectTimeout:  envDuration("CONNECT_TIMEOUT", DefaultConnect),
		GatherTimeout:   envDuration("GATHER_TIMEOUT", DefaultGather),
		ShutdownTimeout: envDuration("SHUTDOWN_TIMEOUT", 10*time.Second),
	}
	if v := os.Getenv("UDP_PORT_MIN"); v != "" {
		n, err := strconv.ParseUint(v, 10, 16)
		if err != nil {
			return c, fmt.Errorf("UDP_PORT_MIN: %w", err)
		}
		c.UDPPortMin = uint16(n)
	}
	if v := os.Getenv("UDP_PORT_MAX"); v != "" {
		n, err := strconv.ParseUint(v, 10, 16)
		if err != nil {
			return c, fmt.Errorf("UDP_PORT_MAX: %w", err)
		}
		c.UDPPortMax = uint16(n)
	}
	if v := os.Getenv("UDP_MUX_PORT"); v != "" {
		n, err := strconv.Atoi(v)
		if err != nil || n < 1 || n > 65535 {
			return c, fmt.Errorf("UDP_MUX_PORT must be 1–65535")
		}
		c.UDPMuxPort = n
	}
	if c.UDPMuxPort == 0 && c.UDPPortMin > c.UDPPortMax {
		return c, fmt.Errorf("UDP_PORT_MIN (%d) > UDP_PORT_MAX (%d)", c.UDPPortMin, c.UDPPortMax)
	}
	if c.AppID == "" {
		return c, fmt.Errorf("SFU_APP_ID (or REALTIME_APP_ID) is required")
	}
	if c.AppSecret == "" {
		return c, fmt.Errorf("SFU_APP_SECRET (or REALTIME_APP_SECRET) is required")
	}
	return c, nil
}

func firstEnv(keys ...string) string {
	for _, k := range keys {
		if v := strings.TrimSpace(os.Getenv(k)); v != "" {
			return v
		}
	}
	return ""
}

func envOr(key, fallback string) string {
	if v := strings.TrimSpace(os.Getenv(key)); v != "" {
		return v
	}
	return fallback
}

func envBool(key string, fallback bool) bool {
	v := strings.TrimSpace(os.Getenv(key))
	if v == "" {
		return fallback
	}
	switch strings.ToLower(v) {
	case "1", "true", "yes", "on":
		return true
	case "0", "false", "no", "off":
		return false
	default:
		return fallback
	}
}

func envDuration(key string, fallback time.Duration) time.Duration {
	v := strings.TrimSpace(os.Getenv(key))
	if v == "" {
		return fallback
	}
	if d, err := time.ParseDuration(v); err == nil {
		return d
	}
	if n, err := strconv.ParseFloat(v, 64); err == nil {
		return time.Duration(n * float64(time.Second))
	}
	return fallback
}
