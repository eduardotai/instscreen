// Package sfu is a raw-RTP WebRTC Selective Forwarding Unit.
//
// Incoming packets are copied with TrackLocalStaticRTP.Write — they are never
// depacketized or decoded — so SFrame-encrypted H.264 NALUs and Opus frames
// pass through untouched. Payload type and SSRC are rewritten per subscriber
// binding (standard RTP forwarding); sequence numbers and timestamps are kept.
package sfu

import (
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	"github.com/eduardotai/instscreen/sfu/internal/config"
	"github.com/pion/ice/v4"
	"github.com/pion/interceptor"
	"github.com/pion/interceptor/pkg/nack"
	"github.com/pion/stun/v3"
	"github.com/pion/transport/v3/stdnet"
	"github.com/pion/webrtc/v4"
)

// Engine owns PeerConnections, published tracks, and the pion API.
type Engine struct {
	cfg config.Config
	log *slog.Logger
	mux ice.UDPMux
	// One API per session: the ICE settings hold state of that session.
	newAPI func() *webrtc.API
	// nil when PLAYOUT_DELAY is off.
	playout *playoutHub

	mu       sync.Mutex
	sessions map[string]*Session
	pubs     map[pubKey]*Publication
	// Final byte counts of closed sessions, so the Worker can settle the budget after the fact.
	final      map[string]uint64
	finalOrder []string

	closed atomic.Bool
}

type pubKey struct {
	sessionID string
	trackName string
}

// New builds a pion API (codecs, ICE-Lite, NAT 1:1 / UDP ports) and an empty session table.
func New(cfg config.Config, log *slog.Logger) (*Engine, error) {
	if log == nil {
		log = slog.Default()
	}
	media := &webrtc.MediaEngine{}
	if err := registerCodecs(media); err != nil {
		return nil, fmt.Errorf("codecs: %w", err)
	}
	ir := &interceptor.Registry{}
	var playout *playoutHub
	if cfg.PlayoutDelay {
		playout = newPlayoutHub()
	}
	if err := registerInterceptors(media, ir, playout); err != nil {
		return nil, fmt.Errorf("interceptors: %w", err)
	}

	se := webrtc.SettingEngine{}
	se.SetLite(cfg.ICELite)
	se.SetICEMulticastDNSMode(ice.MulticastDNSModeDisabled)
	se.SetNetworkTypes([]webrtc.NetworkType{
		webrtc.NetworkTypeUDP4,
		webrtc.NetworkTypeUDP6,
	})
	se.SetIncludeLoopbackCandidate(cfg.IncludeLoopback)
	if cfg.PublicIP != "" {
		se.SetNAT1To1IPs([]string{cfg.PublicIP}, webrtc.ICECandidateTypeHost)
	}
	se.SetICETimeouts(cfg.IdleTimeout, cfg.IdleTimeout+15*time.Second, 2*time.Second)

	e := &Engine{
		cfg:      cfg,
		log:      log,
		playout:  playout,
		sessions: make(map[string]*Session),
		pubs:     make(map[pubKey]*Publication),
		final:    make(map[string]uint64),
	}

	switch {
	case cfg.UDPMuxPort > 0:
		mux, err := ice.NewMultiUDPMuxFromPort(cfg.UDPMuxPort)
		if err != nil {
			return nil, fmt.Errorf("UDP mux on %d: %w", cfg.UDPMuxPort, err)
		}
		se.SetICEUDPMux(mux)
		e.mux = mux
		log.Info("ice udp mux", "port", cfg.UDPMuxPort)
	case cfg.UDPPortMin == 0 && cfg.UDPPortMax == 0:
		mux, err := ice.NewMultiUDPMuxFromPort(0)
		if err != nil {
			return nil, fmt.Errorf("UDP mux ephemeral: %w", err)
		}
		se.SetICEUDPMux(mux)
		e.mux = mux
		log.Info("ice udp mux", "port", "ephemeral")
	default:
		if err := se.SetEphemeralUDPPortRange(cfg.UDPPortMin, cfg.UDPPortMax); err != nil {
			return nil, fmt.Errorf("UDP port range: %w", err)
		}
		log.Info("ice udp port range", "min", cfg.UDPPortMin, "max", cfg.UDPPortMax)
	}

	e.newAPI = func() *webrtc.API {
		se := se
		if n, err := stdnet.NewNet(); err == nil {
			se.SetNet(goodbyeNet{n})
		}
		if cfg.ICELite {
			se.SetICEBindingRequestHandler(firstPath())
		}
		return webrtc.NewAPI(
			webrtc.WithMediaEngine(media),
			webrtc.WithInterceptorRegistry(ir),
			webrtc.WithSettingEngine(se),
		)
	}
	return e, nil
}

// firstPath lets one session start on the path of the client's first check. An ICE-lite peer otherwise
// waits for the client to nominate a path, and Chrome only does that with its second check, 2.5 s
// later: until then its DTLS hello goes unanswered.
//
// pion calls this for authenticated checks only, one at a time per session. The client keeps the last
// word: pion moves to every path it nominates, also when the first one turns out not to work.
func firstPath() func(*stun.Message, ice.Candidate, ice.Candidate, *ice.CandidatePair) bool {
	taken := false
	return func(*stun.Message, ice.Candidate, ice.Candidate, *ice.CandidatePair) bool {
		first := !taken
		taken = true
		return first
	}
}

// NewSession creates a PeerConnection and returns its Cloudflare-style sessionId.
func (e *Engine) NewSession() (*Session, error) {
	if e.closed.Load() {
		return nil, fmt.Errorf("sfu shutting down")
	}
	pc, err := e.newAPI().NewPeerConnection(webrtc.Configuration{
		BundlePolicy:  webrtc.BundlePolicyMaxBundle,
		RTCPMuxPolicy: webrtc.RTCPMuxPolicyRequire,
	})
	if err != nil {
		return nil, err
	}
	s := newSession(e, newID(), pc)
	e.mu.Lock()
	e.sessions[s.ID] = s
	e.mu.Unlock()
	e.log.Info("session created", "session", s.ID)
	return s, nil
}

// Session returns a live session or nil.
func (e *Engine) Session(id string) *Session {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.sessions[id]
}

// maxFinal bounds the closed-session records kept in memory.
const maxFinal = 4096

func (e *Engine) recordFinal(id string, egress uint64) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if _, ok := e.final[id]; !ok {
		e.finalOrder = append(e.finalOrder, id)
	}
	e.final[id] = egress
	for len(e.finalOrder) > maxFinal {
		delete(e.final, e.finalOrder[0])
		e.finalOrder[0] = ""
		e.finalOrder = e.finalOrder[1:]
	}
	// Reclaim front slack so long-running relays do not retain stale backing arrays.
	if cap(e.finalOrder) >= 2*maxFinal && len(e.finalOrder) <= maxFinal {
		compacted := make([]string, len(e.finalOrder), maxFinal)
		copy(compacted, e.finalOrder)
		e.finalOrder = compacted
	}
}

// ClosedState reports a session that already ended (false if unknown or too old).
func (e *Engine) ClosedState(id string) (SessionState, bool) {
	e.mu.Lock()
	defer e.mu.Unlock()
	n, ok := e.final[id]
	return SessionState{Tracks: []TrackObject{}, ConnectionState: "closed", EgressBytes: n}, ok
}

// Stats is the unauthenticated /health payload.
func (e *Engine) Stats() (sessions, tracks int) {
	e.mu.Lock()
	defer e.mu.Unlock()
	return len(e.sessions), len(e.pubs)
}

// BytesForwarded sums RTP bytes written to subscribers.
func (e *Engine) BytesForwarded() uint64 {
	e.mu.Lock()
	defer e.mu.Unlock()
	var n uint64
	for _, p := range e.pubs {
		n += p.bytesOut.Load()
	}
	return n
}

func (e *Engine) dropSession(id string) {
	e.mu.Lock()
	s := e.sessions[id]
	e.mu.Unlock()
	if s == nil {
		return
	}
	// Teardown records ClosedState before removing from e.sessions so GET /sessions/{id} never
	// observes a transient 404 window and loses final egressBytes during settlement.
	s.teardown()
	e.mu.Lock()
	if e.sessions[id] == s {
		delete(e.sessions, id)
	}
	// Its viewers would stay "connected" to a frozen picture: close them so they reconnect.
	var orphans []string
	for sid, sub := range e.sessions {
		if sub.subscribedTo(id) {
			orphans = append(orphans, sid)
		}
	}
	e.mu.Unlock()
	for _, sid := range orphans {
		e.log.Info("publisher gone", "session", sid, "publisher", id)
		e.dropSession(sid)
	}
}

func (e *Engine) registerPub(p *Publication) {
	e.mu.Lock()
	e.pubs[pubKey{p.sessionID, p.trackName}] = p
	e.mu.Unlock()
}

func (e *Engine) unregisterPub(sessionID, trackName string) {
	e.mu.Lock()
	p := e.pubs[pubKey{sessionID, trackName}]
	delete(e.pubs, pubKey{sessionID, trackName})
	e.mu.Unlock()
	if p != nil {
		p.close()
	}
}

func (e *Engine) unregisterPubs(sessionID string) {
	e.mu.Lock()
	var gone []*Publication
	for k, p := range e.pubs {
		if k.sessionID == sessionID {
			gone = append(gone, p)
			delete(e.pubs, k)
		}
	}
	e.mu.Unlock()
	for _, p := range gone {
		p.close()
	}
}

func (e *Engine) publication(sessionID, trackName string) *Publication {
	e.mu.Lock()
	defer e.mu.Unlock()
	return e.pubs[pubKey{sessionID, trackName}]
}

// Close tears down every session and the UDP mux.
func (e *Engine) Close() {
	if !e.closed.CompareAndSwap(false, true) {
		return
	}
	e.mu.Lock()
	ids := make([]string, 0, len(e.sessions))
	for id := range e.sessions {
		ids = append(ids, id)
	}
	e.mu.Unlock()
	for _, id := range ids {
		e.dropSession(id)
	}
	if e.mux != nil {
		_ = e.mux.Close()
	}
}

func newID() string {
	var b [16]byte
	if _, err := rand.Read(b[:]); err != nil {
		panic(err)
	}
	return hex.EncodeToString(b[:])
}

// registerInterceptors is webrtc.RegisterDefaultInterceptors with a fast 10 ms NACK tick (vs
// pion's 100 ms default) and 2048-packet history buffers so single-packet losses on the host->SFU
// leg recover inside the viewer's jitter buffer instead of stalling into a PLI freeze.
func registerInterceptors(m *webrtc.MediaEngine, ir *interceptor.Registry, playout *playoutHub) error {
	generator, err := nack.NewGeneratorInterceptor(
		nack.GeneratorInterval(10*time.Millisecond),
		nack.GeneratorMaxNacksPerPacket(30),
		nack.GeneratorSize(2048),
	)
	if err != nil {
		return err
	}
	responder, err := nack.NewResponderInterceptor(
		nack.ResponderSize(2048),
	)
	if err != nil {
		return err
	}
	ir.Add(responder)
	ir.Add(generator)
	if err := webrtc.ConfigureRTCPReports(ir); err != nil {
		return err
	}
	if err := webrtc.ConfigureSimulcastExtensionHeaders(m); err != nil {
		return err
	}
	if err := webrtc.ConfigureTWCCSender(m, ir); err != nil {
		return err
	}
	if playout == nil {
		return nil
	}
	ir.Add(playout) // after the NACK responder, so resent packets carry it too
	// Only towards viewers: the SFU writes the value itself.
	return m.RegisterHeaderExtension(webrtc.RTPHeaderExtensionCapability{URI: PlayoutDelayURI},
		webrtc.RTPCodecTypeVideo, webrtc.RTPTransceiverDirectionSendonly)
}

func registerCodecs(m *webrtc.MediaEngine) error {
	if err := m.RegisterCodec(webrtc.RTPCodecParameters{
		RTPCodecCapability: webrtc.RTPCodecCapability{
			MimeType:    webrtc.MimeTypeOpus,
			ClockRate:   48000,
			Channels:    2,
			SDPFmtpLine: "minptime=10;useinbandfec=1",
		},
		PayloadType: 111,
	}, webrtc.RTPCodecTypeAudio); err != nil {
		return err
	}
	feedback := []webrtc.RTCPFeedback{
		{Type: "goog-remb"},
		{Type: "ccm", Parameter: "fir"},
		{Type: "nack"},
		{Type: "nack", Parameter: "pli"},
		{Type: "transport-cc"},
	}
	profiles := []struct {
		pt   webrtc.PayloadType
		fmtp string
	}{
		{102, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"},
		{103, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"},
		{104, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"},
		{105, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f"},
	}
	for _, p := range profiles {
		if err := m.RegisterCodec(webrtc.RTPCodecParameters{
			RTPCodecCapability: webrtc.RTPCodecCapability{
				MimeType:     webrtc.MimeTypeH264,
				ClockRate:    90000,
				SDPFmtpLine:  p.fmtp,
				RTCPFeedback: feedback,
			},
			PayloadType: p.pt,
		}, webrtc.RTPCodecTypeVideo); err != nil {
			return err
		}
		// The desktop app (str0m) only resends lost packets over RTX: without it every loss on the
		// way here broke the picture until the next keyframe.
		if err := m.RegisterCodec(webrtc.RTPCodecParameters{
			RTPCodecCapability: webrtc.RTPCodecCapability{
				MimeType:    webrtc.MimeTypeRTX,
				ClockRate:   90000,
				SDPFmtpLine: fmt.Sprintf("apt=%d", p.pt),
			},
			PayloadType: p.pt + 10,
		}, webrtc.RTPCodecTypeVideo); err != nil {
			return err
		}
	}
	return nil
}
