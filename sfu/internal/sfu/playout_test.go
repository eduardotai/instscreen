package sfu

import (
	"bytes"
	"encoding/binary"
	"testing"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

func TestResentPacketsCarryPlayoutDelay(t *testing.T) {
	ir := &interceptor.Registry{}
	if err := registerInterceptors(&webrtc.MediaEngine{}, ir, newPlayoutHub()); err != nil {
		t.Fatal(err)
	}
	chain, err := ir.Build("")
	if err != nil {
		t.Fatal(err)
	}
	defer chain.Close()
	sent := make(chan rtp.Header, 4)
	info := &interceptor.StreamInfo{SSRC: 1, MimeType: "video/H264", ClockRate: 90000,
		RTCPFeedback:        []interceptor.RTCPFeedback{{Type: "nack"}},
		RTPHeaderExtensions: []interceptor.RTPHeaderExtension{{ID: 5, URI: PlayoutDelayURI}}}
	w := chain.BindLocalStream(info, interceptor.RTPWriterFunc(func(h *rtp.Header, p []byte, _ interceptor.Attributes) (int, error) {
		sent <- h.Clone()
		return len(p), nil
	}))
	if _, err := w.Write(&rtp.Header{Version: 2, SSRC: 1, SequenceNumber: 7}, []byte{1}, nil); err != nil {
		t.Fatal(err)
	}
	<-sent
	b, _ := rtcp.Marshal([]rtcp.Packet{&rtcp.TransportLayerNack{MediaSSRC: 1, Nacks: rtcp.NackPairsFromSequenceNumbers([]uint16{7})}})
	r := chain.BindRTCPReader(interceptor.RTCPReaderFunc(func(buf []byte, a interceptor.Attributes) (int, interceptor.Attributes, error) {
		return copy(buf, b), a, nil
	}))
	if _, _, err := r.Read(make([]byte, 1500), nil); err != nil {
		t.Fatal(err)
	}
	select {
	case h := <-sent:
		if lo, hi := limitsOf(t, &h, 5); lo != 0 || hi != 20 {
			t.Fatalf("resent with %d-%d", lo, hi)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("not resent")
	}
	if _, err := w.Write(&rtp.Header{Version: 2, SSRC: 1, SequenceNumber: 8}, []byte{1}, nil); err != nil {
		t.Fatal(err)
	}
	h := <-sent
	if lo, hi := limitsOf(t, &h, 5); lo != 50 || hi != 150 {
		t.Fatalf("after the NACK: %d-%d", lo, hi)
	}
}

type fakeClock struct{ t time.Time }

func (c *fakeClock) now() time.Time      { return c.t }
func (c *fakeClock) add(d time.Duration) { c.t = c.t.Add(d) }
func newFakeClock() *fakeClock           { return &fakeClock{time.Date(2026, 12, 30, 12, 0, 0, 0, time.UTC)} }
func wantLimits(t *testing.T, c *playoutControl, at time.Time, lo, hi int) {
	t.Helper()
	if l, h := c.limits(at); l != lo || h != hi {
		t.Fatalf("limits %d-%d, want %d-%d", l, h, lo, hi)
	}
}

func TestRecoveryDelay(t *testing.T) {
	for rtt, want := range map[int]int{0: 50, 20: 50, 40: 60, 45: 70, 100: 120, 101: 170, 150: 210, 340: 400, 3000: 400} {
		if got := recoveryDelay(rtt); got != want {
			t.Errorf("recoveryDelay(%d) = %d, want %d", rtt, got, want)
		}
	}
}

func TestPlayoutControlRecoversAndComesBack(t *testing.T) {
	clk := newFakeClock()
	c := &playoutControl{}
	wantLimits(t, c, clk.now(), 0, 20)
	c.loss(clk.now(), 150)
	wantLimits(t, c, clk.now(), 210, 310)
	c.loss(clk.now(), 10)
	wantLimits(t, c, clk.now(), 210, 310) // never down while losing
	clk.add(playoutHold)
	wantLimits(t, c, clk.now(), 210, 310)
	clk.add(2 * playoutStepTime)
	wantLimits(t, c, clk.now(), 190, 290)
	wantLimits(t, c, clk.now(), 190, 290) // asking twice takes nothing more
	c.loss(clk.now(), 10)
	wantLimits(t, c, clk.now(), 190, 290)
	clk.add(playoutHold + playoutStepTime)
	wantLimits(t, c, clk.now(), 180, 280)
	clk.add(time.Minute)
	wantLimits(t, c, clk.now(), 0, 20)
	c.loss(clk.now(), 10)
	wantLimits(t, c, clk.now(), 50, 150)
}

func TestEncodePlayoutMatchesPion(t *testing.T) {
	for _, v := range [][2]int{{0, 0}, {0, 20}, {50, 150}, {400, 500}, {3000, 40950}} {
		want, err := rtp.PlayoutDelayExtension{MinDelay: uint16(v[0] / 10), MaxDelay: uint16(v[1] / 10)}.Marshal()
		if err != nil {
			t.Fatal(err)
		}
		if got := encodePlayout(v[0], v[1]); !bytes.Equal(got[:], want) {
			t.Errorf("%v: %x, want %x", v, got, want)
		}
	}
}

func seqPacket(seq uint16) []byte {
	b := make([]byte, 12)
	b[0] = 0x80
	binary.BigEndian.PutUint16(b[2:], seq)
	return b
}

func TestUpstreamLoss(t *testing.T) {
	clk := newFakeClock()
	u := &upstreamLoss{}
	for _, s := range []uint16{65533, 65534, 65535, 0, 1} {
		u.observe(seqPacket(s), clk.now)
	}
	u.observe(seqPacket(0), clk.now) // a duplicate
	u.observe([]byte{1, 2}, clk.now)
	if n := u.events.Load(); n != 0 {
		t.Fatalf("%d events on a clean stream", n)
	}
	u.observe(seqPacket(3), clk.now)
	if u.events.Load() != 1 {
		t.Fatal("gap not seen")
	}
	clk.add(150 * time.Millisecond)
	u.observe(seqPacket(2), clk.now)
	if got := u.repairMs.Load(); got != 150 {
		t.Fatalf("repair took %d ms, want 150", got)
	}
	n := u.events.Load()
	u.observe(seqPacket(2), clk.now)
	u.observe(seqPacket(30000), clk.now)
	u.observe(seqPacket(100), clk.now)
	u.observe(seqPacket(101), clk.now)
	if u.events.Load() != n {
		t.Fatal("a duplicate or a restart counted as loss")
	}
	u.observe(seqPacket(103), clk.now)
	if u.events.Load() != n+1 {
		t.Fatal("gap after a restart not seen")
	}
}

type playoutRig struct {
	clk  *fakeClock
	hub  *playoutHub
	in   interceptor.Interceptor
	feed chan []byte
	read interceptor.RTCPReader
}

func newPlayoutRig(t *testing.T) *playoutRig {
	r := &playoutRig{clk: newFakeClock(), hub: newPlayoutHub(), feed: make(chan []byte, 1)}
	r.hub.now = r.clk.now
	r.in, _ = r.hub.NewInterceptor("")
	r.read = r.in.BindRTCPReader(interceptor.RTCPReaderFunc(func(b []byte, a interceptor.Attributes) (int, interceptor.Attributes, error) {
		return copy(b, <-r.feed), a, nil
	}))
	return r
}

func (r *playoutRig) rtcp(t *testing.T, p rtcp.Packet) {
	t.Helper()
	b, err := rtcp.Marshal([]rtcp.Packet{p})
	if err != nil {
		t.Fatal(err)
	}
	r.feed <- b
	if _, _, err := r.read.Read(make([]byte, 1500), nil); err != nil {
		t.Fatal(err)
	}
}

func (r *playoutRig) bind(ssrc uint32, id int, mime string) (interceptor.RTPWriter, *rtp.Header) {
	out := &rtp.Header{}
	info := &interceptor.StreamInfo{SSRC: ssrc, MimeType: mime}
	if id > 0 {
		info.RTPHeaderExtensions = []interceptor.RTPHeaderExtension{{ID: id, URI: PlayoutDelayURI}}
	}
	w := r.in.BindLocalStream(info, interceptor.RTPWriterFunc(func(h *rtp.Header, p []byte, _ interceptor.Attributes) (int, error) {
		*out = h.Clone()
		return len(p), nil
	}))
	return w, out
}

func limitsOf(t *testing.T, h *rtp.Header, id uint8) (int, int) {
	t.Helper()
	var e rtp.PlayoutDelayExtension
	if err := e.Unmarshal(h.GetExtension(id)); err != nil {
		t.Fatalf("no playout delay: %v", err)
	}
	return int(e.MinDelay) * 10, int(e.MaxDelay) * 10
}

func report(ssrc uint32, now time.Time, rtt time.Duration) *rtcp.ReceiverReport {
	return &rtcp.ReceiverReport{Reports: []rtcp.ReceptionReport{{
		SSRC: ssrc, LastSenderReport: ntpMiddle(now.Add(-rtt - 100*time.Millisecond)), Delay: 65536 / 10,
	}}}
}

func TestPlayoutPerViewer(t *testing.T) {
	r := newPlayoutRig(t)
	up := &upstreamLoss{}
	r.hub.link(1, up)
	r.hub.link(2, up)
	up.observe(seqPacket(10), r.clk.now)
	up.observe(seqPacket(12), r.clk.now) // before these viewers came
	wa, a := r.bind(1, 5, "video/H264")
	wb, b := r.bind(2, 20, "video/H264")

	shared := &rtp.Header{Version: 2}
	_ = shared.SetExtension(5, []byte{9, 9}) // the publisher's extension under the same ID
	_ = shared.SetExtension(3, []byte{7})
	send := func() {
		shared.SSRC = 1
		_, _ = wa.Write(shared, []byte{1}, nil)
		shared.SSRC = 2
		_, _ = wb.Write(shared, []byte{1}, nil)
	}
	check := func(h *rtp.Header, id uint8, lo, hi int) {
		t.Helper()
		if l, hh := limitsOf(t, h, id); l != lo || hh != hi {
			t.Fatalf("viewer %d: %d-%d, want %d-%d", h.SSRC, l, hh, lo, hi)
		}
	}
	send()
	check(a, 5, 0, 20)
	check(b, 20, 0, 20)
	if ids := a.GetExtensionIDs(); len(ids) != 1 {
		t.Fatalf("publisher extensions forwarded: %v", ids)
	}
	if !bytes.Equal(shared.GetExtension(5), []byte{9, 9}) || len(shared.GetExtensionIDs()) != 2 {
		t.Fatal("the shared header was changed")
	}

	r.rtcp(t, &rtcp.TransportLayerNack{MediaSSRC: 1, Nacks: rtcp.NackPairsFromSequenceNumbers([]uint16{4})})
	send()
	check(a, 5, 50, 150)
	check(b, 20, 0, 20)

	r.rtcp(t, report(1, r.clk.now(), 150*time.Millisecond+500*time.Microsecond))
	send()
	check(a, 5, 210, 310)
	r.rtcp(t, report(1, r.clk.now(), 900*time.Millisecond)) // one odd reading
	send()
	check(a, 5, 210, 310)

	up.observe(seqPacket(14), r.clk.now)
	r.clk.add(60 * time.Millisecond)
	up.observe(seqPacket(13), r.clk.now)
	send()
	check(a, 5, 210, 310)
	check(b, 20, 80, 180)

	r.clk.add(time.Minute)
	send()
	check(a, 5, 0, 20)
	check(b, 20, 0, 20)

	r.in.UnbindLocalStream(&interceptor.StreamInfo{SSRC: 1})
	if r.in.(*playoutInterceptor).stream(1) != nil {
		t.Fatal("stream kept after unbind")
	}
}

func TestPlayoutLeavesOthersAlone(t *testing.T) {
	r := newPlayoutRig(t)
	for _, c := range []struct {
		id   int
		mime string
	}{{0, "video/H264"}, {5, "audio/opus"}} {
		w, out := r.bind(1, c.id, c.mime)
		h := &rtp.Header{Version: 2, SSRC: 1}
		_ = h.SetExtension(3, []byte{7})
		_, _ = w.Write(h, []byte{1}, nil)
		if ids := out.GetExtensionIDs(); len(ids) != 1 || ids[0] != 3 {
			t.Fatalf("%s: extensions %v", c.mime, ids)
		}
	}
	r.rtcp(t, &rtcp.TransportLayerNack{MediaSSRC: 1})
}

func TestReportRTT(t *testing.T) {
	now := newFakeClock().now()
	if ms, ok := reportRTT(report(1, now, 80*time.Millisecond).Reports[0], now); !ok || ms < 79 || ms > 81 {
		t.Fatalf("rtt %d %v", ms, ok)
	}
	if _, ok := reportRTT(rtcp.ReceptionReport{}, now); ok {
		t.Fatal("rtt without a sender report")
	}
	if _, ok := reportRTT(report(1, now, 20*time.Second).Reports[0], now); ok {
		t.Fatal("absurd rtt accepted")
	}
}

func TestPlayoutWriteDoesNotAllocate(t *testing.T) {
	r := newPlayoutRig(t)
	r.hub.link(1, &upstreamLoss{})
	w := r.in.BindLocalStream(&interceptor.StreamInfo{SSRC: 1, MimeType: "video/H264",
		RTPHeaderExtensions: []interceptor.RTPHeaderExtension{{ID: 5, URI: PlayoutDelayURI}}},
		interceptor.RTPWriterFunc(func(_ *rtp.Header, p []byte, _ interceptor.Attributes) (int, error) { return len(p), nil }))
	h := &rtp.Header{Version: 2, SSRC: 1}
	if n := testing.AllocsPerRun(100, func() { _, _ = w.Write(h, nil, nil) }); n != 0 {
		t.Fatalf("%v allocations per packet", n)
	}
}
