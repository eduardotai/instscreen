package sfu

import (
	"errors"
	"io"
	"sync"
	"sync/atomic"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/webrtc/v4"
)

// pliMinInterval coalesces subscriber PLI/FIR bursts so one lossy or malicious viewer cannot
// force continuous IDR keyframes on a browser publisher.
const pliMinInterval = 250 * time.Millisecond

// Publication is one named local track on a publisher session.
// All subscribers share a single TrackLocalStaticRTP; Write copies RTP
// payload bytes without depacketizing.
type Publication struct {
	sessionID string
	trackName string
	kind      webrtc.RTPCodecType

	mu         sync.Mutex
	forward    atomic.Pointer[webrtc.TrackLocalStaticRTP]
	remote     *webrtc.TrackRemote
	pubPC      *webrtc.PeerConnection
	ssrc       webrtc.SSRC
	closed     atomic.Bool
	pendingPLI atomic.Bool
	lastPLI    atomic.Int64
	pliCount   atomic.Uint64
	bytesIn    atomic.Uint64
	bytesOut   atomic.Uint64
	loss       upstreamLoss
}

func newPublication(sessionID, trackName string, kind webrtc.RTPCodecType) *Publication {
	return &Publication{
		sessionID: sessionID,
		trackName: trackName,
		kind:      kind,
	}
}

func (p *Publication) localTrack() (*webrtc.TrackLocalStaticRTP, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.closed.Load() {
		return nil, errors.New("publication closed")
	}
	if f := p.forward.Load(); f != nil {
		return f, nil
	}
	capab := webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeH264, ClockRate: 90000}
	if p.kind == webrtc.RTPCodecTypeAudio {
		capab = webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2}
	}
	// StreamID is the publisher session so audio+video share MSID / RTCP CNAME
	// (browser lip-sync). RTP timestamps in forwarded packets are left as-is.
	t, err := webrtc.NewTrackLocalStaticRTP(capab, p.trackName, p.sessionID)
	if err != nil {
		return nil, err
	}
	p.forward.Store(t)
	return t, nil
}

func (p *Publication) attachRemote(pc *webrtc.PeerConnection, remote *webrtc.TrackRemote) error {
	p.mu.Lock()
	p.pubPC = pc
	p.remote = remote
	p.ssrc = remote.SSRC()
	if p.forward.Load() == nil {
		capab := remote.Codec().RTPCodecCapability
		t, err := webrtc.NewTrackLocalStaticRTP(capab, p.trackName, p.sessionID)
		if err != nil {
			p.mu.Unlock()
			return err
		}
		p.forward.Store(t)
	}
	p.mu.Unlock()
	if p.pendingPLI.Load() {
		p.requestKeyframe()
	}
	return nil
}

// requestKeyframe sends an immediate PLI+FIR for SFU lifecycle events (new subscriber connected,
// track attached) so initial playback starts without delay.
func (p *Publication) requestKeyframe() {
	p.sendKeyframe(false)
}

// requestKeyframeThrottled coalesces external subscriber RTCP PLI/FIR bursts so one lossy or
// malicious viewer cannot force continuous IDR keyframes on a browser publisher.
func (p *Publication) requestKeyframeThrottled() {
	p.sendKeyframe(true)
}

func (p *Publication) sendKeyframe(throttle bool) {
	if p.kind == webrtc.RTPCodecTypeAudio {
		return
	}
	p.mu.Lock()
	pc := p.pubPC
	ssrc := p.ssrc
	p.mu.Unlock()
	if pc == nil || ssrc == 0 {
		p.pendingPLI.Store(true)
		return
	}
	now := time.Now().UnixNano()
	last := p.lastPLI.Load()
	if throttle {
		if last != 0 && now-last < int64(pliMinInterval) {
			return
		}
		if !p.lastPLI.CompareAndSwap(last, now) {
			return
		}
	} else {
		p.lastPLI.Store(now)
	}
	seq := uint8(p.pliCount.Add(1))
	err := pc.WriteRTCP([]rtcp.Packet{
		&rtcp.PictureLossIndication{SenderSSRC: uint32(ssrc), MediaSSRC: uint32(ssrc)},
		&rtcp.FullIntraRequest{
			SenderSSRC: uint32(ssrc),
			MediaSSRC:  uint32(ssrc),
			FIR:        []rtcp.FIREntry{{SSRC: uint32(ssrc), SequenceNumber: seq}},
		},
	})
	if err == nil {
		p.pendingPLI.Store(false)
	} else {
		if throttle {
			p.lastPLI.CompareAndSwap(now, last)
		}
		p.pendingPLI.Store(true)
	}
}

func (p *Publication) forwardRTP(pkt []byte) error {
	if p.closed.Load() {
		return io.ErrClosedPipe
	}
	p.bytesIn.Add(uint64(len(pkt)))
	fwd := p.forward.Load()
	if fwd == nil {
		return nil
	}
	n, err := fwd.Write(pkt)
	if n > 0 {
		p.bytesOut.Add(uint64(n))
	}
	if err != nil && p.closed.Load() {
		return io.ErrClosedPipe
	}
	// Never let a transient write error on one subscriber halt forwarding for the entire room.
	return nil
}

func (p *Publication) isLive() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.remote != nil && !p.closed.Load()
}

func (p *Publication) close() {
	if p.closed.CompareAndSwap(false, true) {
		p.mu.Lock()
		p.forward.Store(nil)
		p.remote = nil
		p.pubPC = nil
		p.mu.Unlock()
	}
}

func inferKind(trackName, kindHint string, midKind webrtc.RTPCodecType) webrtc.RTPCodecType {
	switch kindHint {
	case "audio":
		return webrtc.RTPCodecTypeAudio
	case "video":
		return webrtc.RTPCodecTypeVideo
	}
	switch trackName {
	case "audio":
		return webrtc.RTPCodecTypeAudio
	case "video":
		return webrtc.RTPCodecTypeVideo
	}
	if midKind != 0 {
		return midKind
	}
	return webrtc.RTPCodecTypeVideo
}
