package api_test

import (
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/pion/interceptor"
	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

// lossy loses every 10th video packet for good: only a resend on the RTX stream gets through, which
// is also the only way the desktop app (str0m) resends.
type lossy struct{ interceptor.NoOp }

func (l *lossy) NewInterceptor(string) (interceptor.Interceptor, error) { return l, nil }

func (l *lossy) BindLocalStream(info *interceptor.StreamInfo, w interceptor.RTPWriter) interceptor.RTPWriter {
	return interceptor.RTPWriterFunc(func(h *rtp.Header, p []byte, a interceptor.Attributes) (int, error) {
		if h.SSRC == info.SSRC && h.SequenceNumber%10 == 0 {
			return len(p), nil
		}
		return w.Write(h, p, a)
	})
}

func gathered(t *testing.T, pc *webrtc.PeerConnection, sd webrtc.SessionDescription) map[string]any {
	t.Helper()
	g := webrtc.GatheringCompletePromise(pc)
	if err := pc.SetLocalDescription(sd); err != nil {
		t.Fatal(err)
	}
	<-g
	return map[string]any{"type": pc.LocalDescription().Type.String(), "sdp": pc.LocalDescription().SDP}
}

func TestLostPublisherPacketsAreRecovered(t *testing.T) {
	_, srv := testEngine(t)
	call := func(method, path string, body map[string]any) map[string]any {
		st, res := cfFetch(t, srv.URL, method, path, body, testSecret)
		if st != http.StatusOK && st != http.StatusCreated {
			t.Fatalf("%s %s: %d %+v", method, path, st, res)
		}
		return res
	}

	me := &webrtc.MediaEngine{}
	if err := me.RegisterDefaultCodecs(); err != nil {
		t.Fatal(err)
	}
	reg := &interceptor.Registry{}
	reg.Add(&lossy{}) // first = closest to the network
	if err := webrtc.RegisterDefaultInterceptors(me, reg); err != nil {
		t.Fatal(err)
	}
	pub, err := webrtc.NewAPI(webrtc.WithMediaEngine(me), webrtc.WithInterceptorRegistry(reg)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer pub.Close()
	track, err := webrtc.NewTrackLocalStaticRTP(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeH264, ClockRate: 90000}, "video", "host")
	if err != nil {
		t.Fatal(err)
	}
	sender, err := pub.AddTrack(track)
	if err != nil {
		t.Fatal(err)
	}
	keyframe := make(chan struct{}, 64)
	go readRTCP(sender, keyframe)
	offer, err := pub.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	sd := gathered(t, pub, offer)
	pubID := call("POST", "/sessions/new", nil)["sessionId"].(string)
	res := call("POST", "/sessions/"+pubID+"/tracks/new", map[string]any{
		"sessionDescription": sd,
		"tracks":             []map[string]any{{"location": "local", "mid": pub.GetTransceivers()[0].Mid(), "trackName": "video"}},
	})
	if err := pub.SetRemoteDescription(asSDP(t, res["sessionDescription"])); err != nil {
		t.Fatal(err)
	}
	waitConnected(t, pub)
	var seq uint16
	send := func() {
		seq++
		_ = track.WriteRTP(&rtp.Packet{
			Header:  rtp.Header{Version: 2, SequenceNumber: seq, Timestamp: uint32(seq) * 900},
			Payload: []byte{0x41, byte(seq >> 8), byte(seq), 1, 2, 3},
		})
		time.Sleep(4 * time.Millisecond)
	}

	sub, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Close()
	var mu sync.Mutex
	got := map[uint16]bool{}
	sub.OnTrack(func(tr *webrtc.TrackRemote, _ *webrtc.RTPReceiver) {
		for {
			p, _, err := tr.ReadRTP()
			if err != nil {
				return
			}
			mu.Lock()
			got[p.SequenceNumber] = true
			mu.Unlock()
		}
	})
	subID := call("POST", "/sessions/new", nil)["sessionId"].(string)
	for range 50 {
		send()
	}
	res = call("POST", "/sessions/"+subID+"/tracks/new", map[string]any{
		"tracks": []map[string]any{{"location": "remote", "sessionId": pubID, "trackName": "video"}},
	})
	if err := sub.SetRemoteDescription(asSDP(t, res["sessionDescription"])); err != nil {
		t.Fatal(err)
	}
	answer, err := sub.CreateAnswer(nil)
	if err != nil {
		t.Fatal(err)
	}
	sd = gathered(t, sub, answer)
	// The keyframe asked for at subscription time goes to nobody: they are not connected yet.
	for range 20 {
		send()
	}
	for len(keyframe) > 0 {
		<-keyframe
	}
	call("PUT", "/sessions/"+subID+"/renegotiate", map[string]any{"sessionDescription": sd})
	waitConnected(t, sub)
	for range 25 {
		send()
	}
	select {
	case <-keyframe:
	case <-time.After(2 * time.Second):
		t.Fatal("no keyframe requested once the viewer connected")
	}

	first := seq + 1
	for range 400 {
		send()
	}
	last := seq - 20
	missing := 0
	for end := time.Now().Add(2 * time.Second); ; time.Sleep(20 * time.Millisecond) {
		mu.Lock()
		missing = 0
		for s := first; s <= last; s++ {
			if !got[s] {
				missing++
			}
		}
		mu.Unlock()
		if missing == 0 || time.Now().After(end) {
			break
		}
	}
	if missing > 0 {
		t.Fatalf("%d of %d packets never reached the viewer", missing, last-first+1)
	}
}

func TestPlayoutDelayGrowsForTheViewerThatLost(t *testing.T) {
	_, srv := testEngine(t)
	h := newPlayoutHost(t, srv.URL)
	lossy, clean := h.watch(true), h.watch(true)
	p := lossy.packet()
	if err := lossy.pc.WriteRTCP([]rtcp.Packet{&rtcp.TransportLayerNack{
		SenderSSRC: 1, MediaSSRC: p.SSRC, Nacks: rtcp.NackPairsFromSequenceNumbers([]uint16{p.SequenceNumber}),
	}}); err != nil {
		t.Fatal(err)
	}
	h.until("a longer buffer", func() bool { lo, _ := lossy.limits(); return lo >= 50 })
	if lo, hi := lossy.limits(); hi != lo+100 {
		t.Fatalf("recovering: %d-%d", lo, hi)
	}
	for range 5 {
		h.send()
	}
	if lo, hi := clean.limits(); lo != 0 || hi != 20 {
		t.Fatalf("the other viewer got %d-%d", lo, hi)
	}
}

func TestPlayoutDelayGrowsForAllWhenThePublisherLoses(t *testing.T) {
	_, srv := testEngine(t)
	h := newPlayoutHost(t, srv.URL)
	a, b := h.watch(true), h.watch(true)
	h.seq++ // never sent
	for _, v := range []*playoutViewer{a, b} {
		h.until("a longer buffer", func() bool { lo, hi := v.limits(); return lo == 50 && hi == 150 })
	}
}
