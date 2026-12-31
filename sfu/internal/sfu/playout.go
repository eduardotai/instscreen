package sfu

import (
	"encoding/binary"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
)

// PlayoutDelayURI is the RTP header extension that tells a browser how long it may hold video.
// Its maximum wins over both the page's jitterBufferTarget and the delay A/V sync adds, which
// otherwise keeps video waiting for the audio buffer.
const PlayoutDelayURI = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay"

const (
	// A clean path: with a minimum of 0 Chromium shows each frame as soon as it is decoded.
	playoutCalmMax = 20
	// After a loss: long enough for the resent packet to arrive.
	playoutRecoverMin  = 50
	playoutRecoverMax  = 400
	playoutRecoverRoom = 100
	// Past this round trip the page's own rule applies (waitForResends in web/index.html).
	playoutFarRTT = 100

	playoutHold     = 20 * time.Second // without loss before the buffer shrinks again
	playoutStep     = 10               // ms taken off per playoutStepTime
	playoutStepTime = 250 * time.Millisecond
	playoutRefresh  = 100 * time.Millisecond
	playoutRTTKeep  = 6
)

// recoveryDelay is the buffer, in ms, that lets a packet resent after rtt ms arrive in time.
func recoveryDelay(rtt int) int {
	d := max(playoutRecoverMin, rtt+20)
	if rtt > playoutFarRTT {
		d = rtt + 60
	}
	d = min(d, playoutRecoverMax)
	return (d + 9) / 10 * 10
}

// rttWindow keeps the lowest of the last readings: single ones can be far too high.
type rttWindow struct {
	v    [playoutRTTKeep]int
	n, i int
}

func (w *rttWindow) add(ms int) {
	w.v[w.i] = ms
	w.i = (w.i + 1) % playoutRTTKeep
	w.n = min(w.n+1, playoutRTTKeep)
}

func (w *rttWindow) low() int {
	if w.n == 0 {
		return 0
	}
	m := w.v[0]
	for _, x := range w.v[1:w.n] {
		m = min(m, x)
	}
	return m
}

func (w *rttWindow) median() int {
	if w.n == 0 {
		return 0
	}
	v := w.v
	slices.Sort(v[:w.n])
	return v[(w.n-1)/2]
}

// playoutControl decides one viewer's buffer. Not safe for concurrent use.
type playoutControl struct {
	rtt      rttWindow
	held     int // ms; 0 on a clean path
	lastLoss time.Time
	lastStep time.Time
}

func (c *playoutControl) loss(now time.Time, rtt int) {
	c.held = max(c.held, recoveryDelay(rtt))
	c.lastLoss = now
}

func (c *playoutControl) limits(now time.Time) (lo, hi int) {
	if c.held > 0 && now.Sub(c.lastLoss) >= playoutHold {
		from := c.lastLoss.Add(playoutHold)
		if c.lastStep.After(from) {
			from = c.lastStep
		}
		if steps := int(now.Sub(from) / playoutStepTime); steps > 0 {
			c.held = max(0, c.held-steps*playoutStep)
			c.lastStep = from.Add(time.Duration(steps) * playoutStepTime)
		}
	}
	if c.held == 0 {
		return 0, playoutCalmMax
	}
	return c.held, c.held + playoutRecoverRoom
}

// encodePlayout packs two delays in units of 10 ms, 12 bits each.
func encodePlayout(lo, hi int) [3]byte {
	a, b := lo/10, hi/10
	return [3]byte{byte(a >> 4), byte(a<<4) | byte(b>>8), byte(b)}
}

// upstreamLoss watches the sequence numbers coming from the publisher. A gap there reaches every
// viewer, and is repaired a round trip to the publisher later. How long that took stands in for
// the round trip, which the receiving side does not get from RTCP.
type upstreamLoss struct {
	events   atomic.Uint64
	repairMs atomic.Int32

	// Only the publisher's reader touches these.
	started bool
	next    uint16
	gaps    [32]struct {
		seq  uint16
		at   time.Time
		open bool
	}
	slot int
	rtt  rttWindow
}

const upstreamMaxGap = 512

func (u *upstreamLoss) observe(pkt []byte, now func() time.Time) {
	if len(pkt) < 12 {
		return
	}
	seq := binary.BigEndian.Uint16(pkt[2:4])
	if !u.started {
		u.started, u.next = true, seq+1
		return
	}
	d := seq - u.next
	switch {
	case d == 0:
		u.next = seq + 1
	case d < upstreamMaxGap:
		t := now()
		for i := uint16(0); i < min(d, 8); i++ {
			g := &u.gaps[u.slot]
			g.seq, g.at, g.open = u.next+i, t, true
			u.slot = (u.slot + 1) % len(u.gaps)
		}
		u.next = seq + 1
		u.events.Add(1)
	case d < 0x10000-upstreamMaxGap:
		u.next = seq + 1 // a jump, not a loss
	default:
		for i := range u.gaps {
			g := &u.gaps[i]
			if g.open && g.seq == seq {
				g.open = false
				took := now().Sub(g.at)
				if took < 2*time.Second {
					u.rtt.add(int(took / time.Millisecond))
					u.repairMs.Store(int32(u.rtt.median()))
					u.events.Add(1) // now with the time it took
				}
				return
			}
		}
	}
}

// playoutHub links each outgoing video stream to the publication it forwards. pion builds the
// interceptors before the session exists, so they meet here by SSRC.
type playoutHub struct {
	mu  sync.Mutex
	ups map[uint32]*upstreamLoss
	now func() time.Time
}

func newPlayoutHub() *playoutHub {
	return &playoutHub{ups: map[uint32]*upstreamLoss{}, now: time.Now}
}

func (h *playoutHub) link(ssrc uint32, u *upstreamLoss) {
	h.mu.Lock()
	h.ups[ssrc] = u
	h.mu.Unlock()
}

func (h *playoutHub) unlink(ssrc uint32) {
	h.mu.Lock()
	delete(h.ups, ssrc)
	h.mu.Unlock()
}

func (h *playoutHub) upstream(ssrc uint32) *upstreamLoss {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.ups[ssrc]
}

func (h *playoutHub) NewInterceptor(string) (interceptor.Interceptor, error) {
	return &playoutInterceptor{hub: h, streams: map[uint32]*playoutStream{}}, nil
}

// playoutInterceptor is one per session.
type playoutInterceptor struct {
	interceptor.NoOp
	hub     *playoutHub
	mu      sync.RWMutex
	streams map[uint32]*playoutStream
}

type playoutStream struct {
	now   func() time.Time
	next  interceptor.RTPWriter
	ssrc  uint32
	extID uint8
	up    *upstreamLoss

	mu      sync.Mutex
	ctl     playoutControl
	seen    uint64
	checked time.Time
	dirty   bool
	value   [3]byte
	header  rtp.Header
	exts    []rtp.Extension
}

func (p *playoutInterceptor) BindLocalStream(info *interceptor.StreamInfo, w interceptor.RTPWriter) interceptor.RTPWriter {
	if !strings.HasPrefix(strings.ToLower(info.MimeType), "video/") {
		return w
	}
	var id uint8
	for _, e := range info.RTPHeaderExtensions {
		if e.URI == PlayoutDelayURI && e.ID >= 1 && e.ID <= 255 {
			id = uint8(e.ID)
		}
	}
	if id == 0 {
		return w // not negotiated (the desktop viewer, some browsers): forwarded as before
	}
	s := &playoutStream{now: p.hub.now, next: w, ssrc: info.SSRC, extID: id, dirty: true, exts: make([]rtp.Extension, 0, 1)}
	if s.up = p.hub.upstream(info.SSRC); s.up != nil {
		s.seen = s.up.events.Load()
	}
	p.mu.Lock()
	p.streams[info.SSRC] = s
	p.mu.Unlock()
	return s
}

func (p *playoutInterceptor) UnbindLocalStream(info *interceptor.StreamInfo) {
	p.mu.Lock()
	delete(p.streams, info.SSRC)
	p.mu.Unlock()
}

// Write drops the publisher's header extensions: their IDs mean something else on this
// connection. The header is shared by every viewer of the track, so this one gets its own copy.
func (s *playoutStream) Write(h *rtp.Header, payload []byte, a interceptor.Attributes) (int, error) {
	if h.SSRC != s.ssrc {
		return s.next.Write(h, payload, a)
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.update()
	s.header = *h
	s.header.Extension, s.header.ExtensionProfile, s.header.Extensions = true, rtp.ExtensionProfileOneByte, s.exts[:0]
	if s.extID > 14 {
		s.header.ExtensionProfile = rtp.ExtensionProfileTwoByte
	}
	_ = s.header.SetExtension(s.extID, s.value[:])
	// The interceptors below copy the header before returning.
	return s.next.Write(&s.header, payload, a)
}

func (s *playoutStream) update() {
	if s.up != nil {
		if n := s.up.events.Load(); n != s.seen {
			s.seen = n
			s.ctl.loss(s.now(), max(int(s.up.repairMs.Load()), s.ctl.rtt.low()))
			s.dirty = true
		}
	}
	if !s.dirty && s.ctl.held == 0 {
		return
	}
	now := s.now()
	if !s.dirty && now.Sub(s.checked) < playoutRefresh {
		return
	}
	s.dirty, s.checked = false, now
	s.value = encodePlayout(s.ctl.limits(now))
}

func (p *playoutInterceptor) BindRTCPReader(r interceptor.RTCPReader) interceptor.RTCPReader {
	return interceptor.RTCPReaderFunc(func(b []byte, a interceptor.Attributes) (int, interceptor.Attributes, error) {
		n, attr, err := r.Read(b, a)
		if err != nil {
			return n, attr, err
		}
		p.mu.RLock()
		idle := len(p.streams) == 0
		p.mu.RUnlock()
		if idle {
			return n, attr, nil
		}
		if attr == nil {
			attr = make(interceptor.Attributes)
		}
		pkts, perr := attr.GetRTCPPackets(b[:n])
		if perr != nil {
			return n, attr, nil
		}
		now := p.hub.now()
		for _, pkt := range pkts {
			switch m := pkt.(type) {
			case *rtcp.TransportLayerNack:
				if s := p.stream(m.MediaSSRC); s != nil {
					s.mu.Lock()
					s.ctl.loss(now, s.ctl.rtt.low())
					s.dirty = true
					s.mu.Unlock()
				}
			case *rtcp.ReceiverReport:
				p.reports(m.Reports, now)
			case *rtcp.SenderReport:
				p.reports(m.Reports, now)
			}
		}
		return n, attr, nil
	})
}

func (p *playoutInterceptor) stream(ssrc uint32) *playoutStream {
	p.mu.RLock()
	defer p.mu.RUnlock()
	return p.streams[ssrc]
}

func (p *playoutInterceptor) reports(rs []rtcp.ReceptionReport, now time.Time) {
	for _, r := range rs {
		ms, ok := reportRTT(r, now)
		if !ok {
			continue
		}
		if s := p.stream(r.SSRC); s != nil {
			s.mu.Lock()
			s.ctl.rtt.add(ms)
			// A loss seen before the distance was known.
			if s.ctl.held > 0 && now.Sub(s.ctl.lastLoss) < playoutHold {
				if d := recoveryDelay(s.ctl.rtt.low()); d > s.ctl.held {
					s.ctl.held, s.dirty = d, true
				}
			}
			s.mu.Unlock()
		}
	}
}

// ntpMiddle is the middle 32 bits of the NTP time, as Receiver Reports echo it.
func ntpMiddle(t time.Time) uint32 {
	ns := t.UnixNano()
	sec := uint64(ns/1e9) + 2208988800
	frac := (uint64(ns%1e9) << 32) / 1e9
	return uint32((sec<<32 | frac) >> 16)
}

func reportRTT(r rtcp.ReceptionReport, now time.Time) (int, bool) {
	if r.LastSenderReport == 0 {
		return 0, false
	}
	d := int32(ntpMiddle(now) - r.LastSenderReport - r.Delay)
	ms := int(int64(d) * 1000 / 65536)
	if ms < -5 || ms > 5000 {
		return 0, false
	}
	return max(ms, 0), true
}
